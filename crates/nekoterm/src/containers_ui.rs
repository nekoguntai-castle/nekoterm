//! Local Docker & Kubernetes container discovery dialog (`DialogKind::Containers`, `Action::Containers`).
//!
//! Lists containers/pods with refresh and live filter, and opens a local PTY tab running
//! `docker exec -it` or `kubectl exec -it` without shell interpolation. Each section names the
//! context its list was made under; every attach from a row carries that context (see
//! `nekoterm_core::containers::AttachTarget`). What a row offers is [`docker_row`] /
//! [`pod_row`]: one attach, a choice of containers, or the state and why there is none.

use crate::app::{AppRequest, bg};
use crate::ui::display::display_text;
use crate::ui::modal::{ModalKey, dialog_key, modal_frame};
use crate::ui::palette::{self, hsla};
use crate::ui::scroll::scroll_container;
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::widgets::{ButtonKind, button, message, section_title};
use gpui::{
    App, AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, Render, ScrollHandle, Styled, Subscription, Window,
    div, px,
};
use nekoterm_core::containers::{
    self, AttachTarget, DEFAULT_SHELL, DiscoveryResult, DockerContainer, KubePod, ToolStatus,
    docker_context_label,
};

/// What one listed container or pod offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowAttach {
    /// One button: a shell in this target.
    One(AttachTarget),
    /// A pod with several containers: one button per container, labelled with its name.
    Pick(Vec<(String, AttachTarget)>),
    /// No attach (a pod that is not running, a paused container, ...): why, shown in the row.
    Unavailable(String),
}

/// What a listed Docker container offers: attach only when it is running.
pub fn docker_row(c: &DockerContainer) -> RowAttach {
    match c.attach_target(DEFAULT_SHELL) {
        Ok(t) => RowAttach::One(t),
        Err(why) => RowAttach::Unavailable(why),
    }
}

/// What a listed pod offers: attach only when it is running; a choice when it has several
/// containers.
pub fn pod_row(pod: &KubePod) -> RowAttach {
    match pod.attach_choices(DEFAULT_SHELL) {
        Err(why) => RowAttach::Unavailable(why),
        Ok(mut targets) if targets.len() == 1 => match targets.pop() {
            Some(t) => RowAttach::One(t),
            None => RowAttach::Unavailable("no container".into()),
        },
        Ok(targets) => RowAttach::Pick(
            targets
                .into_iter()
                .map(|t| {
                    let label = match &t {
                        AttachTarget::Kubernetes {
                            container: Some(c), ..
                        } => c.clone(),
                        _ => String::new(),
                    };
                    (label, t)
                })
                .collect(),
        ),
    }
}

/// A section title that names the context its list was made under.
fn context_heading(tool: &str, context: Option<String>) -> String {
    match context.as_deref() {
        Some(c) => format!("{tool} \u{b7} context {}", display_text(c, 48)),
        None => format!("{tool} \u{b7} no current context set"),
    }
}

pub struct ContainersDialog {
    filter: Entity<TextField>,
    loading: bool,
    attached: crate::ui::in_flight::InFlight,
    result: Option<DiscoveryResult>,
    /// When `result` arrived: the footer says how old the listing is.
    listed_at: Option<std::time::Instant>,
    /// Redraws the footer's age line while a listing is shown.
    age_tick: Option<gpui::Task<()>>,
    scroll: ScrollHandle,
    focus: FocusHandle,
    _sub: Subscription,
}

impl EventEmitter<AppRequest> for ContainersDialog {}

impl Focusable for ContainersDialog {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// Filter Docker containers by case-insensitive substring against id, name, or image.
pub fn filter_docker<'a>(items: &'a [DockerContainer], query: &str) -> Vec<&'a DockerContainer> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return items.iter().collect();
    }
    items
        .iter()
        .filter(|c| {
            c.display_name.to_lowercase().contains(&q)
                || c.image.to_lowercase().contains(&q)
                || c.id.to_lowercase().contains(&q)
        })
        .collect()
}

/// Filter Kubernetes pods by case-insensitive substring against namespace, name, or containers.
pub fn filter_pods<'a>(items: &'a [KubePod], query: &str) -> Vec<&'a KubePod> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return items.iter().collect();
    }
    items
        .iter()
        .filter(|p| {
            p.namespace.to_lowercase().contains(&q)
                || p.name.to_lowercase().contains(&q)
                || p.containers.iter().any(|c| c.to_lowercase().contains(&q))
        })
        .collect()
}

impl ContainersDialog {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let filter = cx.new(|cx| {
            TextField::new("containers-filter", cx).placeholder("Filter containers and pods...")
        });
        let sub = cx.subscribe(&filter, |_this, _f, ev: &FieldEvent, cx| match ev {
            FieldEvent::Changed => cx.notify(),
            FieldEvent::Submit => {}
            FieldEvent::Cancel => cx.emit(AppRequest::CloseDialog),
        });
        filter.update(cx, |f, _| f.focus(window));
        let mut d = ContainersDialog {
            filter,
            loading: false,
            attached: Default::default(),
            result: None,
            listed_at: None,
            age_tick: None,
            scroll: ScrollHandle::new(),
            focus: cx.focus_handle(),
            _sub: sub,
        };
        d.refresh(cx);
        d
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        self.loading = true;
        cx.notify();
        bg(cx, containers::discover_all, |this, result, cx| {
            this.loading = false;
            this.result = Some(result);
            this.listed_at = Some(std::time::Instant::now());
            crate::host_discovery_ui::ensure_age_tick(&mut this.age_tick, cx);
            cx.notify();
        });
    }

    fn attach(&mut self, target: AttachTarget, cx: &mut Context<Self>) {
        if !self.attached.begin() {
            return;
        }
        cx.emit(AppRequest::AttachContainer(target));
        cx.emit(AppRequest::CloseDialog);
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
            cx.emit(AppRequest::CloseDialog);
            cx.stop_propagation();
        }
    }
}

impl ContainersDialog {
    /// One listed container or pod: its name and detail, and what it offers (`what`).
    fn row(
        &self,
        id: (&'static str, usize),
        name: String,
        detail: String,
        what: RowAttach,
        p: &crate::ui::palette::Palette,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let enabled = !self.attached.is_running();
        let key = format!("{}-{}", id.0, id.1);
        let mut info = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .child(div().truncate().child(name))
            .child(
                div()
                    .truncate()
                    .text_size(px(11.5))
                    .text_color(hsla(p.text_dim))
                    .child(detail),
            );
        let mut controls = div().flex().flex_row().flex_wrap().gap(px(6.0));
        match what {
            RowAttach::One(target) => {
                controls = controls.child(button(
                    gpui::ElementId::Name(format!("{key}-attach").into()),
                    "Attach shell",
                    ButtonKind::Secondary,
                    enabled,
                    p,
                    cx.listener(move |this, _e, _w, cx| this.attach(target.clone(), cx)),
                ));
            }
            RowAttach::Pick(choices) => {
                info = info.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(hsla(p.text_dim))
                        .child("Several containers: pick one for the shell."),
                );
                for (j, (label, target)) in choices.into_iter().enumerate() {
                    controls = controls.child(button(
                        gpui::ElementId::Name(format!("{key}-attach-{j}").into()),
                        format!("Shell in {}", display_text(&label, 32)),
                        ButtonKind::Secondary,
                        enabled,
                        p,
                        cx.listener(move |this, _e, _w, cx| this.attach(target.clone(), cx)),
                    ));
                }
            }
            RowAttach::Unavailable(why) => {
                info = info.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(hsla(p.warn))
                        .child(format!("No shell: {}", display_text(&why, 120))),
                );
            }
        }
        div()
            .id(id)
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .px(px(8.0))
            .py(px(6.0))
            .rounded(px(4.0))
            .border_1()
            .border_color(hsla(p.border))
            .child(info)
            .child(controls)
            .into_any_element()
    }
}

impl Render for ContainersDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        let locale = crate::i18n::from_settings(&crate::app::settings(cx));
        self.filter.update(cx, |f, _| f.set_palette(p));
        let query = self.filter.read(cx).text().to_string();

        let mut list = div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .pr(px(crate::ui::list::SCROLLBAR_GUTTER));

        match &self.result {
            None => {
                list = list.child(
                    div()
                        .text_color(hsla(p.text_dim))
                        .child("Discovering local containers..."),
                );
            }
            Some(res) => {
                list = list.child(section_title(
                    context_heading(
                        "Docker",
                        res.docker_context
                            .as_deref()
                            .map(|c| docker_context_label(Some(c), res.docker_host_set)),
                    ),
                    &p,
                ));
                match &res.docker_status {
                    ToolStatus::Unavailable => {
                        list = list.child(message("Docker CLI is not installed.", p.text_dim));
                    }
                    ToolStatus::Error(err) => {
                        list = list.child(message(format!("Docker: {err}"), p.warn));
                    }
                    ToolStatus::Ok => {
                        let shown = filter_docker(&res.docker, &query);
                        if let Some(n) = containers::cut_notice(res.docker_cut) {
                            list = list.child(message(n, p.warn));
                        }
                        if shown.is_empty() {
                            list = list.child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(hsla(p.text_dim))
                                    .child("No Docker containers match."),
                            );
                        }
                        for (i, c) in shown.into_iter().enumerate() {
                            let detail = format!(
                                "{} \u{b7} {} \u{b7} {}",
                                display_text(&c.id, 16),
                                display_text(&c.image, 48),
                                display_text(&c.status, 32),
                            );
                            list = list.child(self.row(
                                ("docker-row", i),
                                display_text(&c.display_name, 64),
                                detail,
                                docker_row(c),
                                &p,
                                cx,
                            ));
                        }
                    }
                }

                list = list.child(section_title(
                    context_heading("Kubernetes pods", res.kube_context.clone()),
                    &p,
                ));
                match &res.kube_status {
                    ToolStatus::Unavailable => {
                        list = list.child(message("kubectl CLI is not installed.", p.text_dim));
                    }
                    ToolStatus::Error(err) => {
                        list = list.child(message(format!("kubectl: {err}"), p.warn));
                    }
                    ToolStatus::Ok => {
                        let shown = filter_pods(&res.kube, &query);
                        if let Some(n) = containers::cut_notice(res.kube_cut) {
                            list = list.child(message(n, p.warn));
                        }
                        if shown.is_empty() {
                            list = list.child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(hsla(p.text_dim))
                                    .child("No Kubernetes pods match."),
                            );
                        }
                        for (i, pod) in shown.into_iter().enumerate() {
                            list = list.child(self.row(
                                ("k8s-row", i),
                                format!(
                                    "{}/{}",
                                    display_text(&pod.namespace, 32),
                                    display_text(&pod.name, 64)
                                ),
                                display_text(&pod.status, 32),
                                pod_row(pod),
                                &p,
                                cx,
                            ));
                        }
                    }
                }
            }
        }

        let body = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap(px(8.0))
            .child(self.filter.clone())
            .child(
                scroll_container("containers-list", &self.scroll, &p)
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(list),
            );

        let mut footer = div().flex().items_center().gap(px(8.0));
        if let Some(at) = self.listed_at {
            footer = footer.child(
                div()
                    .id("containers-age")
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(11.5))
                    .text_color(hsla(p.text_dim))
                    .child(crate::host_discovery_ui::listing_age_text(at.elapsed())),
            );
        }
        let footer = footer
            .child(button(
                "containers-refresh",
                if self.loading {
                    "Refreshing..."
                } else {
                    crate::i18n::t(locale, crate::i18n::Msg::BtnRefresh)
                },
                ButtonKind::Secondary,
                !self.loading,
                &p,
                cx.listener(|this, _e, _w, cx| this.refresh(cx)),
            ))
            .child(button(
                "containers-close",
                crate::i18n::t(locale, crate::i18n::Msg::BtnClose),
                ButtonKind::Primary,
                true,
                &p,
                cx.listener(|_this, _e, _w, cx| cx.emit(AppRequest::CloseDialog)),
            ));

        div()
            .id("containers-dialog")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .child(modal_frame(
                &p,
                window,
                crate::i18n::t(locale, crate::i18n::Msg::ContainersTitle),
                620.0,
                body.into_any_element(),
                Some(footer.into_any_element()),
            ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_docker_and_k8s_case_insensitively() {
        let docker = vec![
            DockerContainer {
                context: None,
                id: "111".into(),
                name: nekoterm_core::containers::DockerName::parse("web-frontend")
                    .expect("valid name"),

                display_name: "web-frontend".into(),
                image: "nginx:alpine".into(),
                status: "Up".into(),
                state: "running".into(),
            },
            DockerContainer {
                context: None,
                id: "222".into(),
                name: nekoterm_core::containers::DockerName::parse("postgres-db")
                    .expect("valid name"),

                display_name: "postgres-db".into(),
                image: "postgres:16".into(),
                status: "Up".into(),
                state: "running".into(),
            },
        ];
        assert_eq!(filter_docker(&docker, "").len(), 2);
        assert_eq!(filter_docker(&docker, "NGINX").len(), 1);
        assert_eq!(filter_docker(&docker, "222")[0].display_name, "postgres-db");

        let pods = vec![
            KubePod {
                context: None,
                namespace: "prod".into(),
                name: "api-server".into(),
                status: "Running".into(),
                containers: vec!["api".into()],
            },
            KubePod {
                context: None,
                namespace: "kube-system".into(),
                name: "coredns".into(),
                status: "Running".into(),
                containers: vec!["coredns".into()],
            },
        ];
        assert_eq!(filter_pods(&pods, "PROD").len(), 1);
        assert_eq!(filter_pods(&pods, "core")[0].name, "coredns");
    }

    fn pod(phase: &str, containers: &[&str]) -> KubePod {
        KubePod {
            context: Some("prod".into()),
            namespace: "shop".into(),
            name: "api-0".into(),
            status: phase.into(),
            containers: containers.iter().map(|c| c.to_string()).collect(),
        }
    }

    #[test]
    fn a_pod_with_several_containers_is_a_choice_and_only_running_rows_attach() {
        // One container: one attach, to that container, under the listed context.
        match pod_row(&pod("Running", &["app"])) {
            RowAttach::One(AttachTarget::Kubernetes {
                context, container, ..
            }) => {
                assert_eq!(context.as_deref(), Some("prod"));
                assert_eq!(container.as_deref(), Some("app"));
            }
            other => panic!("one attach expected, got {other:?}"),
        }
        // Several: a choice, each labelled and carrying its own container.
        let RowAttach::Pick(choices) = pod_row(&pod("Running", &["api", "sidecar"])) else {
            panic!("a choice expected");
        };
        let labels: Vec<&str> = choices.iter().map(|(l, _)| l.as_str()).collect();
        assert_eq!(labels, ["api", "sidecar"]);
        for (label, t) in &choices {
            assert!(matches!(t, AttachTarget::Kubernetes { container: Some(c), .. } if c == label));
        }
        // Not running: no attach, and the row says why.
        for phase in ["Pending", "Succeeded", "Failed"] {
            let RowAttach::Unavailable(why) = pod_row(&pod(phase, &["app", "b"])) else {
                panic!("{phase} must not be attachable");
            };
            assert!(why.contains(phase) && why.contains("running"), "{why}");
        }
        let c = |state: &str| DockerContainer {
            context: Some("desktop-linux".into()),
            id: "3f2a9c".into(),
            name: nekoterm_core::containers::DockerName::parse("web").expect("valid name"),

            display_name: "web".into(),
            image: "nginx".into(),
            status: "Up".into(),
            state: state.into(),
        };
        assert_eq!(
            docker_row(&c("running")),
            RowAttach::One(AttachTarget::Docker {
                context: Some("desktop-linux".into()),
                name: "web".into(),
                shell: DEFAULT_SHELL.into(),
            })
        );
        assert!(
            matches!(docker_row(&c("paused")), RowAttach::Unavailable(w) if w.contains("paused"))
        );
    }
}

#[cfg(all(test, not(windows)))]
mod ui_tests {
    use super::*;
    use crate::ui::modal::backdrop;
    use gpui::{Bounds, Pixels, TestAppContext, VisualTestContext, point, size};

    struct Host {
        dialog: Entity<ContainersDialog>,
    }

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .relative()
                .child(backdrop(self.dialog.clone(), 0))
        }
    }

    fn inside(inner: &Bounds<Pixels>, outer: &Bounds<Pixels>) -> bool {
        let s = px(0.6);
        inner.left() >= outer.left() - s
            && inner.right() <= outer.right() + s
            && inner.top() >= outer.top() - s
            && inner.bottom() <= outer.bottom() + s
    }

    #[gpui::test]
    fn attach_twice_emits_only_once(cx: &mut TestAppContext) {
        let (dialog, cx): (_, &mut VisualTestContext) = cx.add_window_view(ContainersDialog::new);
        let attaches = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let closes = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let a_c = attaches.clone();
        let c_c = closes.clone();
        cx.update(|_, app| {
            app.subscribe(&dialog, move |_d, req: &AppRequest, _cx| match req {
                AppRequest::AttachContainer(_) => a_c.set(a_c.get() + 1),
                AppRequest::CloseDialog => c_c.set(c_c.get() + 1),
                _ => {}
            })
            .detach();
        });

        let target = AttachTarget::Docker {
            context: None,
            name: "web".into(),
            shell: "/bin/sh".into(),
        };
        dialog.update(cx, |d, cx| {
            d.attach(target.clone(), cx);
            d.attach(target, cx);
        });
        cx.run_until_parked();
        assert_eq!(attaches.get(), 1);
        assert_eq!(closes.get(), 1);
    }

    #[gpui::test]
    fn containers_dialog_fits_640x480_with_15_items(cx: &mut TestAppContext) {
        let (host, cx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            let dialog = cx.new(|cx| {
                let mut d = ContainersDialog::new(window, cx);
                d.loading = false;
                d.result = Some(DiscoveryResult {
                    docker_status: ToolStatus::Ok,
                    docker_context: Some("desktop-linux".into()),
                    docker_host_set: false,
                    docker: (0..10)
                        .map(|i| DockerContainer {
                            context: Some("desktop-linux".into()),
                            id: format!("cid-{i:04}"),
                            name: nekoterm_core::containers::DockerName::parse(&format!(
                                "service-{i}"
                            ))
                            .expect("valid name"),

                            display_name: format!("service-{i}"),
                            image: "alpine:3.19".into(),
                            status: "Up 1 hour".into(),
                            state: "running".into(),
                        })
                        .collect(),
                    docker_cut: false,
                    kube_status: ToolStatus::Ok,
                    kube_context: Some("prod".into()),
                    kube: (0..5)
                        .map(|i| KubePod {
                            context: Some("prod".into()),
                            namespace: "prod".into(),
                            name: format!("pod-{i}"),
                            status: "Running".into(),
                            containers: vec!["app".into()],
                        })
                        .collect(),
                    kube_cut: false,
                });
                d
            });
            Host { dialog }
        });
        cx.simulate_resize(size(px(640.0), px(480.0)));
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        let _ = host;
        let window_bounds = Bounds::new(point(px(0.0), px(0.0)), size(px(640.0), px(480.0)));
        let frame = cx.debug_bounds("modal-frame").expect("modal-frame drawn");
        let body = cx.debug_bounds("modal-body").expect("modal-body drawn");
        let footer = cx.debug_bounds("modal-footer").expect("modal-footer drawn");
        assert!(
            inside(&frame, &window_bounds),
            "frame {frame:?} overflows 640x480"
        );
        assert!(
            inside(&body, &frame),
            "body {body:?} overflows frame {frame:?}"
        );
        assert!(
            inside(&footer, &frame),
            "footer {footer:?} overflows frame {frame:?}"
        );
        assert!(footer.size.height > px(20.0));
    }
}
