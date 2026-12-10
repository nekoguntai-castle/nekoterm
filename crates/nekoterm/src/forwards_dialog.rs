//! Modal dialog for inspecting, adding, and stopping live SSH port forwards.
//!
//! Pure formatting, validation, and the `ForwardBackend` trait live in `forwards_ui`.
//! This dialog polls `backend.forwards()` every second only while it is open and the
//! session remains connected, and cancels its timer as soon as it closes or disconnects.

use crate::app::{AppRequest, ForwardChangeCb, PortForwardsSpec, SaveForwardCb};
use crate::forwards_ui::{
    self, AddForwardForm, DEFAULT_BIND_HOST, DisplayState, ForwardBackend, ForwardKind,
    ForwardSummary,
};
use crate::ui::display::display_text;
use crate::ui::modal::{ModalKey, dialog_key, modal_frame};
use crate::ui::palette::{self, Palette, hsla};
use crate::ui::scroll::scroll_container;
use crate::ui::text_buffer::Charset;
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::widgets::{ButtonKind, badge, button, message, segment, segmented_fit};
use gpui::{
    App, AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, Render, ScrollHandle, SharedString, Styled,
    Subscription, Task, Window, div, px,
};
use nekoterm_core::ssh::{ForwardId, ForwardInfo, ForwardSpec};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

/// How often the open dialog refreshes live connection and byte counters.
pub const POLL_INTERVAL: Duration = Duration::from_secs(1);

pub struct PortForwardsDialog {
    backend: Arc<dyn ForwardBackend>,
    on_change: Option<ForwardChangeCb>,
    focus: FocusHandle,
    scroll: ScrollHandle,
    kind: ForwardKind,
    bind_host: Entity<TextField>,
    bind_port: Entity<TextField>,
    dest_host: Entity<TextField>,
    dest_port: Entity<TextField>,
    forwards: Vec<ForwardInfo>,
    disconnected: bool,
    adding: bool,
    removing: HashSet<ForwardId>,
    form_error: Option<String>,
    remove_error: Option<String>,
    saved: Vec<ForwardSpec>,
    save: Option<SaveForwardCb>,
    save_error: Option<String>,
    poll_task: Option<Task<()>>,
    _subs: Vec<Subscription>,
}

impl EventEmitter<AppRequest> for PortForwardsDialog {}

impl Focusable for PortForwardsDialog {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl PortForwardsDialog {
    pub fn new(
        spec: PortForwardsSpec,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> PortForwardsDialog {
        let bind_host = cx.new(|cx| {
            TextField::new("fwd-bind-host", cx)
                .with_text(DEFAULT_BIND_HOST)
                .placeholder(DEFAULT_BIND_HOST)
        });
        let bind_port = cx.new(|cx| {
            TextField::new("fwd-bind-port", cx)
                .placeholder("8080")
                .with_charset(Charset::Digits)
                .with_max_chars(5)
        });
        let dest_host = cx.new(|cx| TextField::new("fwd-dest-host", cx).placeholder("127.0.0.1"));
        let dest_port = cx.new(|cx| {
            TextField::new("fwd-dest-port", cx)
                .placeholder("5432")
                .with_charset(Charset::Digits)
                .with_max_chars(5)
        });

        let mut subs = Vec::new();
        for field in [&bind_host, &bind_port, &dest_host, &dest_port] {
            subs.push(cx.subscribe_in(
                field,
                window,
                |this, _f, ev: &FieldEvent, _w, cx| match ev {
                    FieldEvent::Changed => {
                        this.form_error = None;
                        cx.notify();
                    }
                    FieldEvent::Submit => this.try_add(cx),
                    FieldEvent::Cancel => this.close(cx),
                },
            ));
        }

        let disconnected = !spec.backend.is_connected();
        let forwards = spec.backend.forwards();
        let focus = cx.focus_handle();
        if disconnected {
            window.focus(&focus);
        } else {
            bind_port.update(cx, |f, _| f.focus(window));
        }

        let mut dialog = PortForwardsDialog {
            backend: spec.backend,
            on_change: spec.on_change,
            focus,
            scroll: ScrollHandle::new(),
            kind: ForwardKind::Local,
            bind_host,
            bind_port,
            dest_host,
            dest_port,
            forwards,
            disconnected,
            adding: false,
            removing: HashSet::new(),
            form_error: None,
            remove_error: None,
            saved: spec.saved,
            save: spec.save,
            save_error: None,
            poll_task: None,
            _subs: subs,
        };
        dialog.sync_field_enabled(cx);
        if !disconnected {
            dialog.start_polling(cx);
        }
        dialog
    }

    fn start_polling(&mut self, cx: &mut Context<Self>) {
        self.poll_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(POLL_INTERVAL).await;
                let keep_going = this
                    .update(cx, |d, cx| d.refresh_from_backend(cx))
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        }));
    }

    fn refresh_from_backend(&mut self, cx: &mut Context<Self>) -> bool {
        let connected = self.backend.is_connected();
        let next = self.backend.forwards();
        let list_changed = !forwards_equal(&self.forwards, &next);
        if list_changed {
            self.forwards = next;
        }
        if !connected && !self.disconnected {
            self.disconnected = true;
            self.poll_task = None;
            self.sync_field_enabled(cx);
            self.notify_pane(cx);
            cx.notify();
            return false;
        }
        if list_changed {
            self.notify_pane(cx);
            cx.notify();
        }
        connected
    }

    fn notify_pane(&self, cx: &mut App) {
        if let Some(cb) = &self.on_change {
            cb(cx);
        }
    }

    fn sync_field_enabled(&self, cx: &mut Context<Self>) {
        let enabled = !self.disconnected && !self.adding;
        for f in [
            &self.bind_host,
            &self.bind_port,
            &self.dest_host,
            &self.dest_port,
        ] {
            f.update(cx, |f, cx| f.set_enabled(enabled, cx));
        }
    }

    fn set_kind(&mut self, kind: ForwardKind, cx: &mut Context<Self>) {
        if self.disconnected || self.adding || self.kind == kind {
            return;
        }
        self.kind = kind;
        self.form_error = None;
        let port_hint = if kind == ForwardKind::Dynamic {
            "1080"
        } else {
            "8080"
        };
        self.bind_port
            .update(cx, |f, cx| f.set_placeholder(port_hint, cx));
        cx.notify();
    }

    fn current_form(&self, cx: &App) -> AddForwardForm {
        AddForwardForm {
            kind: self.kind,
            bind_host: self.bind_host.read(cx).text().to_string(),
            bind_port: self.bind_port.read(cx).text().to_string(),
            dest_host: self.dest_host.read(cx).text().to_string(),
            dest_port: self.dest_port.read(cx).text().to_string(),
        }
    }

    fn try_add(&mut self, cx: &mut Context<Self>) {
        if self.disconnected || self.adding {
            return;
        }
        if !self.backend.is_connected() {
            self.disconnected = true;
            self.poll_task = None;
            self.sync_field_enabled(cx);
            self.notify_pane(cx);
            cx.notify();
            return;
        }
        let form = self.current_form(cx);
        let resolved = match forwards_ui::resolve_add_form(&form) {
            Ok(r) => r,
            Err(err) => {
                self.form_error = Some(err);
                cx.notify();
                return;
            }
        };
        let used_shorthand = resolved.used_shorthand;
        self.adding = true;
        self.form_error = None;
        self.sync_field_enabled(cx);
        cx.notify();

        let backend = self.backend.clone();
        let on_change = self.on_change.clone();
        let spec = resolved.validated.spec;
        cx.spawn(async move |this, cx| {
            let res = backend.add_forward(spec).await;
            if this
                .update(cx, |d, cx| {
                    d.adding = false;
                    if !d.backend.is_connected() {
                        d.disconnected = true;
                        d.poll_task = None;
                    }
                    d.sync_field_enabled(cx);
                    d.forwards = d.backend.forwards();
                    match res {
                        Ok(_) => {
                            if used_shorthand {
                                d.bind_host
                                    .update(cx, |f, cx| f.set_text(DEFAULT_BIND_HOST, cx));
                            }
                            d.bind_port.update(cx, |f, cx| f.clear(cx));
                            d.dest_host.update(cx, |f, cx| f.clear(cx));
                            d.dest_port.update(cx, |f, cx| f.clear(cx));
                            d.form_error = None;
                        }
                        Err(e) => {
                            d.form_error = Some(forwards_ui::sanitize_error(&e));
                        }
                    }
                    d.notify_pane(cx);
                    cx.notify();
                })
                .is_err()
            {
                let _ = cx.update(|cx| {
                    if let Some(cb) = &on_change {
                        cb(cx);
                    }
                });
            }
        })
        .detach();
    }

    fn remove_forward(&mut self, id: ForwardId, cx: &mut Context<Self>) {
        if self.disconnected || self.removing.contains(&id) {
            return;
        }
        if !self.backend.is_connected() {
            self.disconnected = true;
            self.poll_task = None;
            self.sync_field_enabled(cx);
            self.notify_pane(cx);
            cx.notify();
            return;
        }
        self.removing.insert(id);
        self.remove_error = None;
        cx.notify();

        let backend = self.backend.clone();
        let on_change = self.on_change.clone();
        cx.spawn(async move |this, cx| {
            let res = backend.remove_forward(id).await;
            if this
                .update(cx, |d, cx| {
                    d.removing.remove(&id);
                    if !d.backend.is_connected() {
                        d.disconnected = true;
                        d.poll_task = None;
                        d.sync_field_enabled(cx);
                    }
                    d.forwards = d.backend.forwards();
                    if let Err(e) = res {
                        d.remove_error = Some(forwards_ui::sanitize_error(&e));
                    }
                    d.notify_pane(cx);
                    cx.notify();
                })
                .is_err()
            {
                let _ = cx.update(|cx| {
                    if let Some(cb) = &on_change {
                        cb(cx);
                    }
                });
            }
        })
        .detach();
    }

    /// "Save to bookmark": write a live forward that is "this session only" into the bookmark.
    fn save_forward(&mut self, spec: ForwardSpec, cx: &mut Context<Self>) {
        let Some(save) = self.save.clone() else {
            return;
        };
        match save(&spec, cx) {
            Ok(()) => {
                self.save_error = None;
                if !self.saved.contains(&spec) {
                    self.saved.push(spec);
                }
            }
            Err(e) => self.save_error = Some(forwards_ui::sanitize_error(&e)),
        }
        cx.notify();
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        self.poll_task = None;
        cx.emit(AppRequest::CloseDialog);
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
            self.close(cx);
            cx.stop_propagation();
        }
    }

    fn render_row(
        &self,
        s: &ForwardSummary,
        spec: &ForwardSpec,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let id = s.id;
        let busy = self.removing.contains(&id);
        let can_remove = !self.disconnected && !busy;
        let state_bg = match s.state {
            DisplayState::Active => p.ok,
            DisplayState::Starting => p.badge_blue,
            DisplayState::Failed => p.danger,
            DisplayState::Stopped => p.disabled_bg,
        };
        let state_fg = match s.state {
            DisplayState::Stopped => p.text_dim,
            _ => palette::text_on(state_bg),
        };
        let mut row = div()
            .id(("fwd-row", id))
            .flex()
            .flex_col()
            .gap(px(4.0))
            .p(px(8.0))
            .rounded(px(4.0))
            .border_1()
            .border_color(hsla(p.border))
            .bg(hsla(p.panel))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(badge(s.kind_badge, p.badge_blue, p.badge_blue_text))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(hsla(p.text))
                            .child(s.endpoints.clone()),
                    )
                    .child(badge(s.state_label, state_bg, state_fg))
                    .child(button(
                        ("fwd-remove", id),
                        if busy { "Stopping..." } else { s.action_label },
                        ButtonKind::Secondary,
                        can_remove,
                        p,
                        cx.listener(move |this, _e, _w, cx| this.remove_forward(id, cx)),
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .justify_between()
                    .gap(px(12.0))
                    .text_size(px(11.0))
                    .text_color(hsla(p.text_dim))
                    .child(s.connections_text.clone())
                    .child(s.traffic_text.clone()),
            );
        let origin = forwards_ui::origin_of(spec, &self.saved);
        let mut origin_line = div()
            .id(("fwd-origin", id))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .text_size(px(11.0))
            .text_color(hsla(p.text_dim))
            .child(origin.label());
        if origin == forwards_ui::ForwardOrigin::SessionOnly && self.save.is_some() {
            let to_save = spec.clone();
            origin_line = origin_line.child(button(
                ("fwd-save", id),
                "Save to bookmark",
                ButtonKind::Secondary,
                !self.disconnected,
                p,
                cx.listener(move |this, _e, _w, cx| this.save_forward(to_save.clone(), cx)),
            ));
        }
        row = row.child(origin_line);
        if let Some(err) = &s.last_error {
            row = row.child(
                div()
                    .text_size(px(12.0))
                    .text_color(hsla(p.danger))
                    .child(err.clone()),
            );
        }
        row
    }
}

fn forwards_equal(a: &[ForwardInfo], b: &[ForwardInfo]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b.iter()).all(|(x, y)| {
        x.id == y.id
            && x.spec == y.spec
            && x.bound_port == y.bound_port
            && x.state == y.state
            && x.active_connections == y.active_connections
            && x.total_connections == y.total_connections
            && x.bytes_up == y.bytes_up
            && x.bytes_down == y.bytes_down
            && x.last_error == y.last_error
    })
}

impl Render for PortForwardsDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        for f in [
            &self.bind_host,
            &self.bind_port,
            &self.dest_host,
            &self.dest_port,
        ] {
            f.update(cx, |f, _| f.set_palette(p));
        }

        let session_label = display_text(&self.backend.label(), 64);
        let title: SharedString = if session_label.is_empty() {
            "Port forwards".into()
        } else {
            format!("Port forwards \u{2014} {session_label}").into()
        };

        let mut list = div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .pr(px(crate::ui::list::SCROLLBAR_GUTTER));
        if self.forwards.is_empty() && !self.adding {
            list = list.child(
                div()
                    .py(px(12.0))
                    .text_color(hsla(p.text_dim))
                    .child("No active port forwards on this session."),
            );
        } else {
            for info in &self.forwards {
                let summary = forwards_ui::summarize(info);
                list = list.child(self.render_row(&summary, &info.spec, &p, cx));
            }
            if self.adding {
                list = list.child(
                    div()
                        .id("fwd-row-starting")
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .p(px(8.0))
                        .rounded(px(4.0))
                        .border_1()
                        .border_color(hsla(p.border))
                        .bg(hsla(p.panel))
                        .child(
                            div()
                                .text_color(hsla(p.text_dim))
                                .child("Starting forward..."),
                        )
                        .child(badge(
                            DisplayState::Starting.label(),
                            p.badge_blue,
                            p.badge_blue_text,
                        )),
                );
            }
        }

        let form_disabled = self.disconnected || self.adding;
        let segs = ForwardKind::ALL
            .into_iter()
            .map(|k| {
                segment(
                    ("fwd-kind", k as usize),
                    k.label(),
                    k == self.kind,
                    &p,
                    cx.listener(move |this, _e, _w, cx| this.set_kind(k, cx)),
                )
                .disabled(form_disabled)
            })
            .collect();

        let form = self.current_form(cx);
        let non_loopback = forwards_ui::form_bind_warning(&form);

        let dim = |t: &'static str| {
            div()
                .text_size(px(11.0))
                .text_color(hsla(p.text_dim))
                .child(t)
        };
        let add_btn = button(
            "fwd-add",
            if self.adding { "Adding..." } else { "Add" },
            ButtonKind::Primary,
            !form_disabled,
            &p,
            cx.listener(|this, _e, _w, cx| this.try_add(cx)),
        )
        .debug_selector(|| "fwd-add".to_string());

        let bind_host_box = div()
            .debug_selector(|| "fwd-bind-host-wrap".to_string())
            .flex_1()
            .min_w(px(140.0))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .child(dim("Bind address"))
            .child(self.bind_host.clone());
        let bind_port_box = div()
            .debug_selector(|| "fwd-bind-port-wrap".to_string())
            .w(px(124.0))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .child(dim("Bind port"))
            .child(self.bind_port.clone());

        let mut add_box = div()
            .debug_selector(|| "fwd-add-box".to_string())
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .p(px(10.0))
            .rounded(px(4.0))
            .border_1()
            .border_color(hsla(p.border))
            .bg(hsla(p.panel))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child("Add forward"),
                    )
                    .child(segmented_fit("fwd-kind", &p, segs)),
            );

        if self.kind.uses_target() {
            let bind_row = div()
                .flex()
                .flex_row()
                .items_end()
                .gap(px(8.0))
                .child(bind_host_box)
                .child(bind_port_box);
            let target_row = div()
                .flex()
                .flex_row()
                .items_end()
                .gap(px(8.0))
                .child(
                    div()
                        .debug_selector(|| "fwd-dest-host-wrap".to_string())
                        .flex_1()
                        .min_w(px(140.0))
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(dim("Target host"))
                        .child(self.dest_host.clone()),
                )
                .child(
                    div()
                        .debug_selector(|| "fwd-dest-port-wrap".to_string())
                        .w(px(124.0))
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(dim("Target port"))
                        .child(self.dest_port.clone()),
                )
                .child(add_btn);
            add_box = add_box.child(bind_row).child(target_row);
        } else {
            let dynamic_row = div()
                .flex()
                .flex_row()
                .items_end()
                .gap(px(8.0))
                .child(bind_host_box)
                .child(bind_port_box)
                .child(
                    div()
                        .debug_selector(|| "fwd-dynamic-spacer".to_string())
                        .flex_1(),
                )
                .child(add_btn);
            add_box = add_box.child(dynamic_row);
        }

        if let Some(warn) = non_loopback {
            add_box = add_box.child(message(warn, p.warn).flex_none());
        }
        if let Some(err) = &self.form_error {
            add_box = add_box.child(message(err.clone(), p.danger).flex_none());
        }

        let mut body = div().flex().flex_col().flex_1().min_h_0().gap(px(10.0));
        if self.disconnected {
            body = body.child(
                message(
                    "This SSH session has disconnected. Close this dialog to reconnect.",
                    p.warn,
                )
                .flex_none(),
            );
        }
        if let Some(err) = &self.save_error {
            body = body.child(message(err.clone(), p.danger).flex_none());
        }
        if let Some(err) = &self.remove_error {
            body = body.child(message(err.clone(), p.danger).flex_none());
        }
        body = body
            .child(
                scroll_container("fwd-list", &self.scroll, &p)
                    .debug_selector(|| "fwd-list-scroll".to_string())
                    .flex_shrink()
                    .min_h_0()
                    .max_h(px(240.0))
                    .child(list),
            )
            .child(add_box);

        let footer = button(
            "fwd-close",
            "Close",
            ButtonKind::Secondary,
            true,
            &p,
            cx.listener(|this, _e, _w, cx| this.close(cx)),
        )
        .debug_selector(|| "fwd-close".to_string());

        div()
            .id("port-forwards-dialog")
            .debug_selector(|| "port-forwards-dialog".to_string())
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .child(modal_frame(
                &p,
                window,
                title,
                640.0,
                body.into_any_element(),
                Some(footer.into_any_element()),
            ))
    }
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;
    use futures::future::BoxFuture;
    use gpui::{TestAppContext, VisualTestContext, size};
    use nekoterm_core::ssh::{ForwardSpec, ForwardState};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct MockBackend {
        label: String,
        connected: AtomicBool,
        forwards: Mutex<Vec<ForwardInfo>>,
        next_id: AtomicUsize,
        poll_calls: AtomicUsize,
        add_calls: AtomicUsize,
        remove_calls: AtomicUsize,
        add_gate: Mutex<Option<futures::channel::oneshot::Sender<Result<ForwardId, String>>>>,
        hold_add: AtomicBool,
        remove_gate: Mutex<Option<futures::channel::oneshot::Sender<Result<(), String>>>>,
        hold_remove: AtomicBool,
        fail_add: Mutex<Option<String>>,
    }

    impl MockBackend {
        fn new(initial: Vec<ForwardInfo>) -> Arc<Self> {
            let next = initial.iter().map(|i| i.id as usize).max().unwrap_or(0) + 1;
            Arc::new(Self {
                label: "tester@db.internal".into(),
                connected: AtomicBool::new(true),
                forwards: Mutex::new(initial),
                next_id: AtomicUsize::new(next),
                poll_calls: AtomicUsize::new(0),
                add_calls: AtomicUsize::new(0),
                remove_calls: AtomicUsize::new(0),
                add_gate: Mutex::new(None),
                hold_add: AtomicBool::new(false),
                remove_gate: Mutex::new(None),
                hold_remove: AtomicBool::new(false),
                fail_add: Mutex::new(None),
            })
        }
    }

    impl ForwardBackend for MockBackend {
        fn label(&self) -> String {
            self.label.clone()
        }

        fn forwards(&self) -> Vec<ForwardInfo> {
            self.poll_calls.fetch_add(1, Ordering::SeqCst);
            self.forwards.lock().unwrap().clone()
        }

        fn is_connected(&self) -> bool {
            self.connected.load(Ordering::SeqCst)
        }

        fn add_forward(&self, spec: ForwardSpec) -> BoxFuture<'static, Result<ForwardId, String>> {
            self.add_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(err) = self.fail_add.lock().unwrap().clone() {
                return Box::pin(async move { Err(err) });
            }
            if self.hold_add.load(Ordering::SeqCst) {
                let (tx, rx) = futures::channel::oneshot::channel();
                *self.add_gate.lock().unwrap() = Some(tx);
                return Box::pin(
                    async move { rx.await.unwrap_or_else(|_| Err("cancelled".into())) },
                );
            }
            let id = self.next_id.fetch_add(1, Ordering::SeqCst) as ForwardId;
            let bound = match &spec {
                ForwardSpec::Local { bind_port, .. }
                | ForwardSpec::Remote { bind_port, .. }
                | ForwardSpec::Dynamic { bind_port, .. } => {
                    if *bind_port == 0 {
                        45123
                    } else {
                        *bind_port
                    }
                }
            };
            self.forwards.lock().unwrap().push(ForwardInfo {
                id,
                spec,
                bound_port: bound,
                state: ForwardState::Active,
                active_connections: 0,
                total_connections: 0,
                bytes_up: 0,
                bytes_down: 0,
                last_error: None,
            });
            Box::pin(async move { Ok(id) })
        }

        fn remove_forward(&self, id: ForwardId) -> BoxFuture<'static, Result<(), String>> {
            self.remove_calls.fetch_add(1, Ordering::SeqCst);
            if self.hold_remove.load(Ordering::SeqCst) {
                let (tx, rx) = futures::channel::oneshot::channel();
                *self.remove_gate.lock().unwrap() = Some(tx);
                return Box::pin(
                    async move { rx.await.unwrap_or_else(|_| Err("cancelled".into())) },
                );
            }
            self.forwards.lock().unwrap().retain(|f| f.id != id);
            Box::pin(async { Ok(()) })
        }
    }

    struct Host {
        dialog: Option<Entity<PortForwardsDialog>>,
    }

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            match &self.dialog {
                Some(d) => div().size_full().child(d.clone()).into_any_element(),
                None => div().size_full().into_any_element(),
            }
        }
    }

    fn open_dialog_host(
        cx: &mut TestAppContext,
        backend: Arc<MockBackend>,
    ) -> (
        Entity<Host>,
        Entity<PortForwardsDialog>,
        Arc<AtomicUsize>,
        Arc<AtomicUsize>,
        &mut VisualTestContext,
    ) {
        let closed = Arc::new(AtomicUsize::new(0));
        let changed = Arc::new(AtomicUsize::new(0));
        let closed_sub = closed.clone();
        let changed_cb = changed.clone();
        let spec = PortForwardsSpec {
            backend,
            on_change: Some(std::rc::Rc::new(move |_| {
                changed_cb.fetch_add(1, Ordering::SeqCst);
            })),
            saved: Vec::new(),
            save: None,
        };
        let (host, cx) = cx.add_window_view(|window, cx| {
            let d = cx.new(|cx| PortForwardsDialog::new(spec, window, cx));
            cx.subscribe(&d, move |host: &mut Host, _d, ev: &AppRequest, cx| {
                if matches!(ev, AppRequest::CloseDialog) {
                    closed_sub.fetch_add(1, Ordering::SeqCst);
                    host.dialog = None;
                    cx.notify();
                }
            })
            .detach();
            Host { dialog: Some(d) }
        });
        cx.simulate_resize(size(px(800.0), px(640.0)));
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        let dialog = host
            .read_with(cx, |h, _| h.dialog.clone())
            .expect("dialog opened");
        (host, dialog, closed, changed, cx)
    }

    fn open_dialog(
        cx: &mut TestAppContext,
        backend: Arc<MockBackend>,
    ) -> (
        Entity<PortForwardsDialog>,
        Arc<AtomicUsize>,
        Arc<AtomicUsize>,
        &mut VisualTestContext,
    ) {
        let (_host, dialog, closed, changed, cx) = open_dialog_host(cx, backend);
        (dialog, closed, changed, cx)
    }

    #[gpui::test]
    fn renders_live_forwards_and_removes_one(cx: &mut TestAppContext) {
        let initial = vec![
            ForwardInfo {
                id: 1,
                spec: ForwardSpec::Local {
                    bind_host: None,
                    bind_port: 8080,
                    dest_host: "db".into(),
                    dest_port: 5432,
                },
                bound_port: 8080,
                state: ForwardState::Active,
                active_connections: 1,
                total_connections: 4,
                bytes_up: 2048,
                bytes_down: 4096,
                last_error: None,
            },
            ForwardInfo {
                id: 2,
                spec: ForwardSpec::Dynamic {
                    bind_host: None,
                    bind_port: 1080,
                },
                bound_port: 0,
                state: ForwardState::Failed,
                active_connections: 0,
                total_connections: 0,
                bytes_up: 0,
                bytes_down: 0,
                last_error: Some("address in use".into()),
            },
        ];
        let backend = MockBackend::new(initial);
        let (dialog, _closed, changed, cx) = open_dialog(cx, backend.clone());

        dialog.read_with(cx, |d, _| {
            assert_eq!(d.forwards.len(), 2);
            assert!(!d.disconnected);
        });
        assert!(cx.debug_bounds("port-forwards-dialog").is_some());
        assert!(cx.debug_bounds("fwd-dest-host-wrap").is_some());

        dialog.update(cx, |d, cx| d.remove_forward(1, cx));
        cx.run_until_parked();

        assert_eq!(backend.remove_calls.load(Ordering::SeqCst), 1);
        assert!(changed.load(Ordering::SeqCst) >= 1);
        dialog.read_with(cx, |d, _| {
            assert_eq!(d.forwards.len(), 1);
            assert_eq!(d.forwards[0].id, 2);
        });
    }

    #[gpui::test]
    fn add_forward_has_inflight_guard_and_shows_bind_errors(cx: &mut TestAppContext) {
        let backend = MockBackend::new(Vec::new());
        backend.hold_add.store(true, Ordering::SeqCst);
        let (dialog, _closed, _changed, cx) = open_dialog(cx, backend.clone());

        dialog.update(cx, |d, cx| {
            d.bind_port.update(cx, |f, cx| f.set_text("9000", cx));
            d.dest_host.update(cx, |f, cx| f.set_text("db", cx));
            d.dest_port.update(cx, |f, cx| f.set_text("5432", cx));
            d.try_add(cx);
            // Second Enter / click while still in-flight must be ignored.
            d.try_add(cx);
        });
        cx.run_until_parked();

        assert_eq!(backend.add_calls.load(Ordering::SeqCst), 1);
        dialog.read_with(cx, |d, _| assert!(d.adding));

        // Finish the in-flight add with a simulated bind failure.
        let gate = backend.add_gate.lock().unwrap().take().expect("gate");
        let _ = gate.send(Err("cannot listen on 127.0.0.1:9000: address in use".into()));
        cx.run_until_parked();

        dialog.read_with(cx, |d, _| {
            assert!(!d.adding);
            assert!(
                d.form_error
                    .as_deref()
                    .is_some_and(|e| e.contains("address in use"))
            );
        });

        // Now resolve cleanly on retry.
        backend.hold_add.store(false, Ordering::SeqCst);
        dialog.update(cx, |d, cx| d.try_add(cx));
        cx.run_until_parked();

        assert_eq!(backend.add_calls.load(Ordering::SeqCst), 2);
        dialog.read_with(cx, |d, _| {
            assert_eq!(d.forwards.len(), 1);
            assert_eq!(d.form_error, None);
        });
    }

    #[gpui::test]
    fn session_disconnect_disables_controls_and_stops_polling(cx: &mut TestAppContext) {
        let backend = MockBackend::new(Vec::new());
        let (dialog, _closed, _changed, cx) = open_dialog(cx, backend.clone());

        backend.connected.store(false, Ordering::SeqCst);
        cx.executor()
            .advance_clock(POLL_INTERVAL + Duration::from_millis(50));
        cx.run_until_parked();

        dialog.read_with(cx, |d, cx| {
            assert!(d.disconnected);
            assert!(d.poll_task.is_none());
            // Submitting while disconnected must not call add_forward.
            assert_eq!(d.bind_host.read(cx).text(), DEFAULT_BIND_HOST);
        });
        dialog.update(cx, |d, cx| d.try_add(cx));
        cx.run_until_parked();
        assert_eq!(backend.add_calls.load(Ordering::SeqCst), 0);

        let polls_after_disconnect = backend.poll_calls.load(Ordering::SeqCst);
        cx.executor().advance_clock(Duration::from_secs(5));
        cx.run_until_parked();
        assert_eq!(
            backend.poll_calls.load(Ordering::SeqCst),
            polls_after_disconnect,
            "no polling after disconnect"
        );
    }

    #[gpui::test]
    fn escape_closes_cleanly_and_cancels_poll_timer(cx: &mut TestAppContext) {
        let backend = MockBackend::new(Vec::new());
        let (host, dialog, closed, _changed, cx) = open_dialog_host(cx, backend.clone());
        drop(dialog);

        // Advance one poll interval while open: poll runs.
        let before = backend.poll_calls.load(Ordering::SeqCst);
        cx.executor()
            .advance_clock(POLL_INTERVAL + Duration::from_millis(50));
        cx.run_until_parked();
        assert!(backend.poll_calls.load(Ordering::SeqCst) > before);

        // Press Escape: CloseDialog emitted, poll task cleared, and dialog dropped.
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(closed.load(Ordering::SeqCst), 1);
        host.read_with(cx, |h, _| assert!(h.dialog.is_none()));

        // Advance clock after close: ZERO timer leaks.
        let after_close = backend.poll_calls.load(Ordering::SeqCst);
        cx.executor().advance_clock(Duration::from_secs(10));
        cx.run_until_parked();
        assert_eq!(
            backend.poll_calls.load(Ordering::SeqCst),
            after_close,
            "poll timer must not leak after dialog closes"
        );
    }

    #[gpui::test]
    fn dynamic_mode_hides_target_and_tab_stays_inside_dialog(cx: &mut TestAppContext) {
        let backend = MockBackend::new(Vec::new());
        let (dialog, _closed, _changed, cx) = open_dialog(cx, backend.clone());

        assert!(cx.debug_bounds("fwd-dest-host-wrap").is_some());
        assert!(cx.debug_bounds("fwd-dynamic-spacer").is_none());

        // Publish the container as Root does so Tab cycles within the dialog only.
        let dialog_focus = dialog.read_with(cx, |d, cx| d.focus_handle(cx));
        cx.update(|window, cx| {
            crate::ui::focus::WindowGates::update(window, cx, |g| {
                g.container = Some(dialog_focus.clone());
            });
            window.refresh();
        });
        cx.run_until_parked();

        cx.simulate_keystrokes("tab tab");
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(
                dialog_focus.contains_focused(window, cx),
                "Tab must stay trapped inside the Port Forwards dialog"
            );
        });

        // Switch to Dynamic (-D): target host/port fields are replaced by spacer and SOCKS5 adds cleanly.
        dialog.update(cx, |d, cx| {
            d.set_kind(ForwardKind::Dynamic, cx);
            d.bind_host.update(cx, |f, cx| f.set_text("0.0.0.0", cx));
            d.bind_port.update(cx, |f, cx| f.set_text("1080", cx));
        });
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        dialog.read_with(cx, |d, _| assert!(!d.kind.uses_target()));
        assert!(cx.debug_bounds("fwd-dynamic-spacer").is_some());

        dialog.update(cx, |d, cx| d.try_add(cx));
        cx.run_until_parked();
        assert_eq!(backend.add_calls.load(Ordering::SeqCst), 1);
        dialog.read_with(cx, |d, _| {
            assert_eq!(d.forwards.len(), 1);
            assert_eq!(
                d.forwards[0].spec,
                ForwardSpec::Dynamic {
                    bind_host: Some("0.0.0.0".into()),
                    bind_port: 1080,
                }
            );
        });
    }

    #[gpui::test]
    fn closing_dialog_during_inflight_add_still_invokes_on_change(cx: &mut TestAppContext) {
        let backend = MockBackend::new(Vec::new());
        backend.hold_add.store(true, Ordering::SeqCst);
        let (host, dialog, _closed, changed, cx) = open_dialog_host(cx, backend.clone());

        dialog.update(cx, |d, cx| {
            d.bind_port.update(cx, |f, cx| f.set_text("9000", cx));
            d.dest_host.update(cx, |f, cx| f.set_text("db", cx));
            d.dest_port.update(cx, |f, cx| f.set_text("5432", cx));
            d.try_add(cx);
        });
        cx.run_until_parked();
        assert_eq!(backend.add_calls.load(Ordering::SeqCst), 1);
        assert_eq!(changed.load(Ordering::SeqCst), 0);

        // Close and drop the dialog while add_forward is still in flight.
        host.update(cx, |h, cx| {
            h.dialog = None;
            cx.notify();
        });
        drop(dialog);
        cx.run_until_parked();

        let gate = backend.add_gate.lock().unwrap().take().expect("add gate");
        let _ = gate.send(Ok(1));
        cx.run_until_parked();
        assert_eq!(
            changed.load(Ordering::SeqCst),
            1,
            "on_change must still update the SSH pane chip after dialog closed"
        );
    }

    #[gpui::test]
    fn closing_dialog_during_inflight_remove_still_invokes_on_change(cx: &mut TestAppContext) {
        let initial = vec![ForwardInfo {
            id: 1,
            spec: ForwardSpec::Dynamic {
                bind_host: None,
                bind_port: 1080,
            },
            bound_port: 1080,
            state: ForwardState::Active,
            active_connections: 0,
            total_connections: 0,
            bytes_up: 0,
            bytes_down: 0,
            last_error: None,
        }];
        let backend = MockBackend::new(initial);
        backend.hold_remove.store(true, Ordering::SeqCst);
        let (host, dialog, _closed, changed, cx) = open_dialog_host(cx, backend.clone());

        dialog.update(cx, |d, cx| d.remove_forward(1, cx));
        cx.run_until_parked();
        assert_eq!(backend.remove_calls.load(Ordering::SeqCst), 1);
        assert_eq!(changed.load(Ordering::SeqCst), 0);

        host.update(cx, |h, cx| {
            h.dialog = None;
            cx.notify();
        });
        drop(dialog);
        cx.run_until_parked();

        let gate = backend
            .remove_gate
            .lock()
            .unwrap()
            .take()
            .expect("remove gate");
        let _ = gate.send(Ok(()));
        cx.run_until_parked();
        assert_eq!(
            changed.load(Ordering::SeqCst),
            1,
            "on_change must still fire when remove completes after dialog closed"
        );
    }

    #[gpui::test]
    fn add_form_fields_meet_min_width_and_never_overlap_or_overflow_dialog(
        cx: &mut TestAppContext,
    ) {
        let backend = MockBackend::new(Vec::new());
        let (dialog, _closed, _changed, cx) = open_dialog(cx, backend);
        let min_w = px(crate::ui::text_field::MIN_FIELD_WIDTH);

        let dlg = cx.debug_bounds("port-forwards-dialog").expect("dialog");
        let bind_host = cx.debug_bounds("fwd-bind-host-wrap").expect("bind host");
        let bind_port = cx.debug_bounds("fwd-bind-port-wrap").expect("bind port");
        let dest_host = cx.debug_bounds("fwd-dest-host-wrap").expect("dest host");
        let dest_port = cx.debug_bounds("fwd-dest-port-wrap").expect("dest port");
        let add_btn = cx.debug_bounds("fwd-add").expect("add button");

        for (name, b) in [
            ("bind_host", bind_host),
            ("bind_port", bind_port),
            ("dest_host", dest_host),
            ("dest_port", dest_port),
        ] {
            assert!(
                b.size.width >= min_w,
                "{name} narrower than MIN_FIELD_WIDTH: {b:?}"
            );
        }
        assert!(
            bind_host.right() <= bind_port.left(),
            "row 1 overlap: {bind_host:?} vs {bind_port:?}"
        );
        assert!(
            dest_host.right() <= dest_port.left(),
            "row 2 host/port overlap: {dest_host:?} vs {dest_port:?}"
        );
        assert!(
            dest_port.right() <= add_btn.left(),
            "row 2 port/add overlap: {dest_port:?} vs {add_btn:?}"
        );
        for (name, b) in [
            ("bind_host", bind_host),
            ("bind_port", bind_port),
            ("dest_host", dest_host),
            ("dest_port", dest_port),
            ("add_btn", add_btn),
        ] {
            assert!(
                b.left() >= dlg.left()
                    && b.right() <= dlg.right()
                    && b.top() >= dlg.top()
                    && b.bottom() <= dlg.bottom(),
                "{name} escaped dialog: {b:?} outside {dlg:?}"
            );
        }

        // Dynamic mode row layout.
        dialog.update(cx, |d, cx| d.set_kind(ForwardKind::Dynamic, cx));
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        let dlg = cx.debug_bounds("port-forwards-dialog").expect("dialog");
        let bind_host = cx.debug_bounds("fwd-bind-host-wrap").expect("bind host");
        let bind_port = cx.debug_bounds("fwd-bind-port-wrap").expect("bind port");
        let spacer = cx.debug_bounds("fwd-dynamic-spacer").expect("spacer");
        let add_btn = cx.debug_bounds("fwd-add").expect("add button");

        assert!(bind_host.size.width >= min_w);
        assert!(bind_port.size.width >= min_w);
        assert!(bind_host.right() <= bind_port.left());
        assert!(bind_port.right() <= spacer.left());
        assert!(spacer.right() <= add_btn.left());
        assert!(add_btn.right() <= dlg.right());
    }

    #[gpui::test]
    fn short_window_shrinks_list_and_keeps_add_box_and_footer_inside_modal(
        cx: &mut TestAppContext,
    ) {
        let cap = crate::ui::modal::max_height_for(380.0);

        let initial: Vec<ForwardInfo> = (1..=8)
            .map(|i| ForwardInfo {
                id: i,
                spec: ForwardSpec::Local {
                    bind_host: None,
                    bind_port: 8000 + i as u16,
                    dest_host: "db.internal".into(),
                    dest_port: 5432,
                },
                bound_port: 8000 + i as u16,
                state: ForwardState::Active,
                active_connections: 0,
                total_connections: 0,
                bytes_up: 0,
                bytes_down: 0,
                last_error: None,
            })
            .collect();
        let backend = MockBackend::new(initial);
        let (_dialog, _closed, _changed, cx) = open_dialog(cx, backend);
        cx.simulate_resize(size(px(800.0), px(380.0)));
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        let dlg = cx.debug_bounds("port-forwards-dialog").expect("dialog");
        let list = cx.debug_bounds("fwd-list-scroll").expect("scroll list");
        let add_box = cx.debug_bounds("fwd-add-box").expect("add box");
        let close = cx.debug_bounds("fwd-close").expect("close button");

        assert!(
            dlg.size.height <= px(cap + 1.0),
            "dialog taller than cap: {dlg:?}"
        );
        assert!(
            list.size.height < px(240.0),
            "scroll list did not shrink for short window: {list:?}"
        );
        assert!(
            list.bottom() <= add_box.top() + px(0.5),
            "list overlapped add_box: {list:?} vs {add_box:?}"
        );
        assert!(
            add_box.size.height >= px(80.0),
            "add_box was squished: {add_box:?}"
        );
        assert!(
            add_box.bottom() <= close.top() + px(0.5),
            "add_box overlapped footer: {add_box:?} vs {close:?}"
        );
        assert!(
            close.size.height >= px(24.0),
            "footer close button was squished: {close:?}"
        );
        assert!(
            close.bottom() <= dlg.bottom() + px(0.5),
            "footer overflowed modal frame: {close:?} vs {dlg:?}"
        );
    }

    #[gpui::test]
    fn shorthand_non_loopback_surfaces_warning_and_mismatched_flag_errors(cx: &mut TestAppContext) {
        let backend = MockBackend::new(Vec::new());
        let (dialog, _closed, _changed, cx) = open_dialog(cx, backend.clone());

        dialog.update(cx, |d, cx| {
            d.bind_host
                .update(cx, |f, cx| f.set_text("-R *:8443:127.0.0.1:3000", cx));
            d.try_add(cx);
        });
        cx.run_until_parked();
        assert_eq!(backend.add_calls.load(Ordering::SeqCst), 0);
        dialog.read_with(cx, |d, _| {
            assert!(
                d.form_error
                    .as_deref()
                    .is_some_and(|e| e.contains("Remote (-R)"))
            );
        });

        dialog.update(cx, |d, cx| {
            d.set_kind(ForwardKind::Remote, cx);
            let form = d.current_form(cx);
            assert!(
                forwards_ui::form_bind_warning(&form)
                    .as_deref()
                    .is_some_and(|w| w.contains("not loopback"))
            );
            d.try_add(cx);
        });
        cx.run_until_parked();
        assert_eq!(backend.add_calls.load(Ordering::SeqCst), 1);
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn failed_remote_remove_retains_entry_and_surfaces_error(cx: &mut TestAppContext) {
        let initial = vec![ForwardInfo {
            id: 1,
            spec: ForwardSpec::Remote {
                bind_host: None,
                bind_port: 9000,
                dest_host: "127.0.0.1".into(),
                dest_port: 80,
            },
            bound_port: 9000,
            state: ForwardState::Active,
            active_connections: 0,
            total_connections: 0,
            bytes_up: 0,
            bytes_down: 0,
            last_error: None,
        }];
        let backend = MockBackend::new(initial);
        backend.hold_remove.store(true, Ordering::SeqCst);
        let (dialog, _closed, _changed, cx) = open_dialog(cx, backend.clone());

        dialog.update(cx, |d, cx| d.remove_forward(1, cx));
        cx.run_until_parked();
        dialog.read_with(cx, |d, _| {
            assert!(d.removing.contains(&1));
            assert_eq!(d.forwards.len(), 1);
        });

        let gate = backend
            .remove_gate
            .lock()
            .unwrap()
            .take()
            .expect("remove gate");
        let _ = gate.send(Err("cancel timed out".into()));
        cx.run_until_parked();

        dialog.read_with(cx, |d, _| {
            assert!(!d.removing.contains(&1));
            assert_eq!(d.forwards.len(), 1);
            assert_eq!(d.remove_error.as_deref(), Some("cancel timed out"));
        });
    }
}
