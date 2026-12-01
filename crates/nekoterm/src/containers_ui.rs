//! Local Docker & Kubernetes container discovery dialog (`DialogKind::Containers`, `Action::Containers`).
//!
//! Lists running containers/pods with refresh and live filter, and opens a local PTY tab running
//! `docker exec -it` or `kubectl exec -it` without shell interpolation.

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
    self, AttachTarget, DiscoveryResult, DockerContainer, KubePod, ToolStatus,
};

pub struct ContainersDialog {
    filter: Entity<TextField>,
    loading: bool,
    attached: crate::ui::in_flight::InFlight,
    result: Option<DiscoveryResult>,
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
            c.name.to_lowercase().contains(&q)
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
                list = list.child(section_title("Docker", &p));
                match &res.docker_status {
                    ToolStatus::Unavailable => {
                        list = list.child(message("Docker CLI is not installed.", p.text_dim));
                    }
                    ToolStatus::Error(err) => {
                        list = list.child(message(format!("Docker: {err}"), p.warn));
                    }
                    ToolStatus::Ok => {
                        let shown = filter_docker(&res.docker, &query);
                        if shown.is_empty() {
                            list = list.child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(hsla(p.text_dim))
                                    .child("No running Docker containers match."),
                            );
                        }
                        for (i, c) in shown.into_iter().enumerate() {
                            let target = AttachTarget::Docker {
                                id: c.id.clone(),
                                name: c.name.clone(),
                                shell: "/bin/sh".into(),
                            };
                            list = list.child(
                                div()
                                    .id(("docker-row", i))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .px(px(8.0))
                                    .py(px(6.0))
                                    .rounded(px(4.0))
                                    .border_1()
                                    .border_color(hsla(p.border))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .child(
                                                div().truncate().child(display_text(&c.name, 64)),
                                            )
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_size(px(11.5))
                                                    .text_color(hsla(p.text_dim))
                                                    .child(format!(
                                                        "{} \u{b7} {} \u{b7} {}",
                                                        display_text(&c.id, 16),
                                                        display_text(&c.image, 48),
                                                        display_text(&c.status, 32),
                                                    )),
                                            ),
                                    )
                                    .child(button(
                                        gpui::ElementId::Name(format!("docker-attach-{i}").into()),
                                        "Attach shell",
                                        ButtonKind::Secondary,
                                        !self.attached.is_running(),
                                        &p,
                                        cx.listener(move |this, _e, _w, cx| {
                                            this.attach(target.clone(), cx)
                                        }),
                                    )),
                            );
                        }
                    }
                }

                list = list.child(section_title("Kubernetes pods", &p));
                match &res.kube_status {
                    ToolStatus::Unavailable => {
                        list = list.child(message("kubectl CLI is not installed.", p.text_dim));
                    }
                    ToolStatus::Error(err) => {
                        list = list.child(message(format!("kubectl: {err}"), p.warn));
                    }
                    ToolStatus::Ok => {
                        let shown = filter_pods(&res.kube, &query);
                        if shown.is_empty() {
                            list = list.child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(hsla(p.text_dim))
                                    .child("No Kubernetes pods match."),
                            );
                        }
                        for (i, pod) in shown.into_iter().enumerate() {
                            let container = pod.containers.first().cloned();
                            let target = AttachTarget::Kubernetes {
                                namespace: pod.namespace.clone(),
                                pod: pod.name.clone(),
                                container,
                                shell: "/bin/sh".into(),
                            };
                            list = list.child(
                                div()
                                    .id(("k8s-row", i))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .px(px(8.0))
                                    .py(px(6.0))
                                    .rounded(px(4.0))
                                    .border_1()
                                    .border_color(hsla(p.border))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .child(div().truncate().child(format!(
                                                "{}/{}",
                                                display_text(&pod.namespace, 32),
                                                display_text(&pod.name, 64)
                                            )))
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_size(px(11.5))
                                                    .text_color(hsla(p.text_dim))
                                                    .child(display_text(&pod.status, 32)),
                                            ),
                                    )
                                    .child(button(
                                        gpui::ElementId::Name(format!("k8s-attach-{i}").into()),
                                        "Attach shell",
                                        ButtonKind::Secondary,
                                        !self.attached.is_running(),
                                        &p,
                                        cx.listener(move |this, _e, _w, cx| {
                                            this.attach(target.clone(), cx)
                                        }),
                                    )),
                            );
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

        let footer = div()
            .flex()
            .gap(px(8.0))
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
                id: "111".into(),
                name: "web-frontend".into(),
                image: "nginx:alpine".into(),
                status: "Up".into(),
            },
            DockerContainer {
                id: "222".into(),
                name: "postgres-db".into(),
                image: "postgres:16".into(),
                status: "Up".into(),
            },
        ];
        assert_eq!(filter_docker(&docker, "").len(), 2);
        assert_eq!(filter_docker(&docker, "NGINX").len(), 1);
        assert_eq!(filter_docker(&docker, "222")[0].name, "postgres-db");

        let pods = vec![
            KubePod {
                namespace: "prod".into(),
                name: "api-server".into(),
                status: "Running".into(),
                containers: vec!["api".into()],
            },
            KubePod {
                namespace: "kube-system".into(),
                name: "coredns".into(),
                status: "Running".into(),
                containers: vec!["coredns".into()],
            },
        ];
        assert_eq!(filter_pods(&pods, "PROD").len(), 1);
        assert_eq!(filter_pods(&pods, "core")[0].name, "coredns");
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
            id: "c1".into(),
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
                    docker: (0..10)
                        .map(|i| DockerContainer {
                            id: format!("cid-{i:04}"),
                            name: format!("service-{i}"),
                            image: "alpine:3.19".into(),
                            status: "Up 1 hour".into(),
                        })
                        .collect(),
                    kube_status: ToolStatus::Ok,
                    kube: (0..5)
                        .map(|i| KubePod {
                            namespace: "prod".into(),
                            name: format!("pod-{i}"),
                            status: "Running".into(),
                            containers: vec!["app".into()],
                        })
                        .collect(),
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
