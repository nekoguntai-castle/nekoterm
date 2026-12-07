//! MCP Servers management dialog (`Action::ManageMcpServers` or Settings -> General -> MCP servers).
//!
//! Security invariants:
//! * `ui.mcp_servers` is machine-local (never exported/imported).
//! * Newly added or unconfirmed servers start `enabled: false, confirmed: false`.
//! * Confirming & enabling an external stdio MCP server ALWAYS goes through `DialogKind::Confirm`
//!   (`danger: true`, `DANGER_GRACE`, Cancel default) displaying the exact command and arguments.

use std::collections::HashMap;
use std::rc::Rc;

use gpui::{
    AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, Render, ScrollHandle, Styled, Subscription, Window,
    div, px,
};
use nekoterm_core::mcp::{
    MAX_MCP_SERVERS, MCP_LIST_TOOLS_TIMEOUT, McpClient, McpServerConfig, parse_mcp_servers_json,
};

use crate::app::{AppRequest, ConfirmSpec, DialogKind, bg, with_store};
use crate::binding_trust::DetailLine;
use crate::settings_ui::split_shell_args;
use crate::ui::display::display_text;
use crate::ui::modal::{ModalKey, dialog_key, modal_frame};
use crate::ui::palette::{self, hsla};
use crate::ui::scroll::scroll_container;
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::widgets::{ButtonKind, button, message};

pub const MCP_SERVERS_KEY: &str = "ui.mcp_servers";

/// Read and validate configured MCP servers from `AppSettings`.
pub fn load_servers(s: &nekoterm_store::AppSettings) -> Vec<McpServerConfig> {
    let raw = s
        .extra
        .get(MCP_SERVERS_KEY)
        .and_then(|v| v.as_str())
        .unwrap_or("[]");
    parse_mcp_servers_json(raw).unwrap_or_default()
}

fn next_server_id() -> String {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("mcp-{nanos:x}-{seq:x}")
}

pub struct McpServersDialog {
    servers: Vec<McpServerConfig>,
    name: Entity<TextField>,
    command: Entity<TextField>,
    args: Entity<TextField>,
    error: Option<String>,
    test_status: HashMap<String, (bool, String)>,
    focus: FocusHandle,
    scroll: ScrollHandle,
    _subs: Vec<Subscription>,
}

impl EventEmitter<AppRequest> for McpServersDialog {}

impl Focusable for McpServersDialog {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl McpServersDialog {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let settings = crate::app::settings(cx);
        let servers = load_servers(&settings);
        let name =
            cx.new(|cx| TextField::new("mcp-name", cx).placeholder("Name (e.g. local-tools)"));
        let command =
            cx.new(|cx| TextField::new("mcp-cmd", cx).placeholder("Executable (e.g. nekoterm)"));
        let args =
            cx.new(|cx| TextField::new("mcp-args", cx).placeholder("Arguments (e.g. --mcp)"));

        let mut subs = Vec::new();
        for f in [&name, &command, &args] {
            subs.push(
                cx.subscribe_in(f, window, |this, _f, ev: &FieldEvent, _w, cx| match ev {
                    FieldEvent::Changed => {
                        this.error = None;
                        cx.notify();
                    }
                    FieldEvent::Submit => this.add_server(cx),
                    FieldEvent::Cancel => cx.emit(AppRequest::CloseDialog),
                }),
            );
        }

        let focus_first = name.read(cx).focus_handle(cx);
        window.focus(&focus_first);

        Self {
            servers,
            name,
            command,
            args,
            error: None,
            test_status: HashMap::new(),
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            _subs: subs,
        }
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let json = serde_json::to_string(&self.servers).unwrap_or_else(|_| "[]".into());
        with_store(
            cx,
            move |svc| {
                svc.store()
                    .update_settings(|s| {
                        if json == "[]" {
                            s.extra.remove(MCP_SERVERS_KEY);
                        } else {
                            s.extra.insert(MCP_SERVERS_KEY.into(), json.into());
                        }
                    })
                    .map_err(|e| crate::app::describe_store_error(&e))
            },
            |this, res, cx| {
                if let Some(Err(why)) = res {
                    this.error = Some(why);
                    cx.notify();
                }
            },
        );
    }

    fn add_server(&mut self, cx: &mut Context<Self>) {
        if self.servers.len() >= MAX_MCP_SERVERS {
            self.error = Some(format!(
                "At most {MAX_MCP_SERVERS} MCP servers may be configured."
            ));
            cx.notify();
            return;
        }
        let name = self.name.read(cx).text().trim().to_string();
        let command = self.command.read(cx).text().trim().to_string();
        let raw_args = self.args.read(cx).text().to_string();
        let args = match split_shell_args(&raw_args) {
            Ok(a) => a,
            Err(why) => {
                self.error = Some(format!("Arguments: {why}"));
                cx.notify();
                return;
            }
        };
        let cfg = McpServerConfig {
            id: next_server_id(),
            name,
            command,
            args,
            enabled: false,
            confirmed: false,
        };
        if let Err(why) = cfg.validate() {
            self.error = Some(why);
            cx.notify();
            return;
        }
        self.servers.push(cfg);
        self.name.update(cx, |f, cx| f.clear(cx));
        self.command.update(cx, |f, cx| f.clear(cx));
        self.args.update(cx, |f, cx| f.clear(cx));
        self.error = None;
        self.save(cx);
        cx.notify();
    }

    fn confirm_and_enable(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(cfg) = self.servers.iter().find(|s| s.id == id).cloned() else {
            return;
        };
        if cfg.confirmed {
            if let Some(s) = self.servers.iter_mut().find(|s| s.id == id) {
                s.enabled = !s.enabled;
            }
            self.save(cx);
            cx.notify();
            return;
        }
        let this = cx.entity();
        let cmd_line = if cfg.args.is_empty() {
            cfg.command.clone()
        } else {
            format!("{} {}", cfg.command, cfg.args.join(" "))
        };
        let spec = ConfirmSpec {
            title: format!("Enable MCP server \"{}\"?", display_text(&cfg.name, 50)),
            message: "Enabling this MCP server allows NekoTerm to start the local command below and communicate over stdio when you request tools.".into(),
            confirm_label: "Confirm & Enable".into(),
            danger: true,
            starts_on_confirm: false,
            unattended: false,
            quiet_period: false,
            alt: None,
            details: vec![
                DetailLine {
                    label: "Server".into(),
                    text: display_text(&cfg.name, 80),
                    danger: false,
                },
                DetailLine {
                    label: "Command".into(),
                    text: display_text(&cmd_line, 240),
                    danger: true,
                },
            ],
            require_phrase: None,
            then: Rc::new(move |_w, cx| {
                this.update(cx, |d, cx| {
                    if let Some(s) = d.servers.iter_mut().find(|s| s.id == id) {
                        s.confirmed = true;
                        s.enabled = true;
                    }
                    d.save(cx);
                    cx.notify();
                });
            }),
        };
        cx.emit(AppRequest::Open(DialogKind::Confirm(spec)));
    }

    fn remove_server(&mut self, id: &str, cx: &mut Context<Self>) {
        self.servers.retain(|s| s.id != id);
        self.test_status.remove(id);
        self.save(cx);
        cx.notify();
    }

    fn test_server(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(cfg) = self.servers.iter().find(|s| s.id == id).cloned() else {
            return;
        };
        if !cfg.may_spawn() {
            self.test_status.insert(
                id,
                (false, "Server must be confirmed and enabled first.".into()),
            );
            cx.notify();
            return;
        }
        self.test_status
            .insert(id.clone(), (true, "Listing tools (5s timeout)...".into()));
        cx.notify();

        let id_done = id;
        bg(
            cx,
            move || -> Result<Vec<String>, String> {
                let mut client = McpClient::connect_stdio(&cfg, MCP_LIST_TOOLS_TIMEOUT)
                    .map_err(|e| e.to_string())?;
                let tools = client.list_tools().map_err(|e| e.to_string())?;
                Ok(tools.into_iter().map(|t| t.name).collect())
            },
            move |this, res, cx| {
                match res {
                    Ok(names) => {
                        let summary = if names.is_empty() {
                            "Connected (0 tools advertised)".into()
                        } else {
                            format!("{} tool(s): {}", names.len(), names.join(", "))
                        };
                        this.test_status.insert(id_done, (true, summary));
                    }
                    Err(err) => {
                        this.test_status.insert(id_done, (false, err));
                    }
                }
                cx.notify();
            },
        );
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
            cx.emit(AppRequest::CloseDialog);
            cx.stop_propagation();
        }
    }
}

impl Render for McpServersDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        self.name.update(cx, |f, _| f.set_palette(p));
        self.command.update(cx, |f, _| f.set_palette(p));
        self.args.update(cx, |f, _| f.set_palette(p));

        let mut list = div().flex().flex_col().gap(px(6.0));
        if self.servers.is_empty() {
            list = list.child(message(
                "No MCP servers configured. Added servers remain disabled until confirmed.",
                p.text_dim,
            ));
        } else {
            for (i, s) in self.servers.iter().enumerate() {
                let id_toggle = s.id.clone();
                let id_test = s.id.clone();
                let id_del = s.id.clone();
                let cmd_line = if s.args.is_empty() {
                    s.command.clone()
                } else {
                    format!("{} {}", s.command, s.args.join(" "))
                };
                let state_text = match (s.confirmed, s.enabled) {
                    (false, _) => "Unconfirmed (disabled)",
                    (true, false) => "Confirmed (disabled)",
                    (true, true) => "Enabled",
                };
                let mut card = div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .p(px(8.0))
                    .rounded(px(4.0))
                    .border_1()
                    .border_color(hsla(p.border))
                    .bg(hsla(p.input_bg))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(13.0))
                                    .text_color(hsla(p.text))
                                    .truncate()
                                    .child(display_text(&s.name, 60)),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(hsla(if s.may_spawn() {
                                        p.accent_fg
                                    } else {
                                        p.text_dim
                                    }))
                                    .child(state_text),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(hsla(p.text_dim))
                            .truncate()
                            .child(display_text(&cmd_line, 120)),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(6.0))
                            .child(button(
                                gpui::ElementId::Name(format!("mcp-toggle-{i}").into()),
                                if !s.confirmed {
                                    "Confirm & Enable"
                                } else if s.enabled {
                                    "Disable"
                                } else {
                                    "Enable"
                                },
                                if s.enabled {
                                    ButtonKind::Secondary
                                } else {
                                    ButtonKind::Primary
                                },
                                true,
                                &p,
                                cx.listener(move |this, _e, _w, cx| {
                                    this.confirm_and_enable(id_toggle.clone(), cx)
                                }),
                            ))
                            .child({
                                let can_spawn = s.may_spawn();
                                button(
                                    gpui::ElementId::Name(format!("mcp-test-{i}").into()),
                                    "Test tools",
                                    ButtonKind::Secondary,
                                    can_spawn,
                                    &p,
                                    cx.listener(move |this, _e, _w, cx| {
                                        if can_spawn {
                                            this.test_server(id_test.clone(), cx);
                                        }
                                    }),
                                )
                            })
                            .child(button(
                                gpui::ElementId::Name(format!("mcp-del-{i}").into()),
                                "Remove",
                                ButtonKind::Danger,
                                true,
                                &p,
                                cx.listener(move |this, _e, _w, cx| {
                                    this.remove_server(&id_del, cx)
                                }),
                            )),
                    );
                if let Some((ok, status)) = self.test_status.get(&s.id) {
                    card = card.child(
                        div()
                            .text_size(px(11.0))
                            .text_color(hsla(if *ok { p.text_dim } else { p.danger }))
                            .child(display_text(status, 180)),
                    );
                }
                list = list.child(card);
            }
        }

        let mut body = scroll_container("mcp-modal-body", &self.scroll, &p)
            .debug_selector(|| "mcp-modal-body".to_string())
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(list)
            .child(
                div()
                    .pt(px(6.0))
                    .border_t_1()
                    .border_color(hsla(p.border))
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(hsla(p.text_dim))
                            .child("Add stdio MCP server (starts disabled until confirmed)"),
                    )
                    .child(self.name.clone())
                    .child(self.command.clone())
                    .child(self.args.clone())
                    .child(div().flex().justify_end().child(button(
                        "mcp-add",
                        "Add server",
                        ButtonKind::Secondary,
                        true,
                        &p,
                        cx.listener(|this, _e, _w, cx| this.add_server(cx)),
                    ))),
            );
        if let Some(err) = &self.error {
            body = body.child(
                div()
                    .text_size(px(12.0))
                    .text_color(hsla(p.danger))
                    .child(crate::ui::display::message_text(err)),
            );
        }

        let footer = div()
            .debug_selector(|| "mcp-modal-footer".to_string())
            .flex()
            .gap(px(8.0))
            .child(button(
                "mcp-close",
                "Close",
                ButtonKind::Primary,
                true,
                &p,
                cx.listener(|_t, _e, _w, cx| cx.emit(AppRequest::CloseDialog)),
            ))
            .into_any_element();

        div()
            .id("mcp-servers-dialog")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .child(
                modal_frame(
                    &p,
                    window,
                    "MCP Servers",
                    600.0,
                    body.into_any_element(),
                    Some(footer),
                )
                .debug_selector(|| "mcp-modal-frame".to_string()),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_server_ids_are_unique_across_rapid_calls() {
        let mut ids = std::collections::HashSet::new();
        for _ in 0..32 {
            assert!(ids.insert(next_server_id()));
        }
    }

    #[test]
    fn load_servers_rejects_corrupt_or_missing_and_parses_valid() {
        let empty = nekoterm_store::AppSettings::default();
        assert!(load_servers(&empty).is_empty());

        let mut bad = nekoterm_store::AppSettings::default();
        bad.extra
            .insert(MCP_SERVERS_KEY.into(), serde_json::json!("{not json"));
        assert!(load_servers(&bad).is_empty());

        let mut ok = nekoterm_store::AppSettings::default();
        ok.extra.insert(
            MCP_SERVERS_KEY.into(),
            serde_json::json!(
                serde_json::to_string(&vec![McpServerConfig {
                    id: "s1".into(),
                    name: "Local".into(),
                    command: "nekoterm".into(),
                    args: vec!["--mcp".into()],
                    enabled: false,
                    confirmed: false,
                }])
                .unwrap()
            ),
        );
        let list = load_servers(&ok);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "s1");
    }
}

#[cfg(all(test, not(windows)))]
mod layout_tests {
    use super::*;
    use crate::ui::modal::backdrop;
    use gpui::{TestAppContext, VisualTestContext, size};
    use std::sync::Arc;

    struct Host {
        dialog: Entity<McpServersDialog>,
    }

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .relative()
                .child(backdrop(self.dialog.clone(), 0))
        }
    }

    #[gpui::test]
    fn mcp_servers_dialog_fits_640x480_with_five_servers_without_clipping_footer(
        cx: &mut TestAppContext,
    ) {
        let servers: Vec<McpServerConfig> = (1..=5)
            .map(|i| McpServerConfig {
                id: format!("srv-{i}"),
                name: format!("Server {i}"),
                command: "nekoterm".into(),
                args: vec!["--mcp".into()],
                enabled: i % 2 == 0,
                confirmed: i % 2 == 0,
            })
            .collect();
        let mut settings = nekoterm_store::AppSettings::default();
        settings.extra.insert(
            MCP_SERVERS_KEY.into(),
            serde_json::Value::String(serde_json::to_string(&servers).unwrap()),
        );
        cx.update(|app| {
            app.set_global(crate::app::SettingsGlobal(Arc::new(settings)));
        });

        let (_host, cx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            let dialog = cx.new(|cx| McpServersDialog::new(window, cx));
            Host { dialog }
        });
        cx.simulate_resize(size(px(640.0), px(480.0)));
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        let frame = cx.debug_bounds("mcp-modal-frame").expect("frame laid out");
        let body = cx.debug_bounds("mcp-modal-body").expect("body laid out");
        let footer = cx
            .debug_bounds("mcp-modal-footer")
            .expect("footer laid out");

        assert!(
            frame.right() <= px(640.5) && frame.left() >= px(-0.5),
            "modal overflowed horizontally: {frame:?}"
        );
        assert!(
            frame.bottom() <= px(480.5) && frame.top() >= px(-0.5),
            "modal overflowed vertically: {frame:?}"
        );
        assert!(
            footer.bottom() <= frame.bottom() + px(0.5),
            "footer clipped below modal frame: footer={footer:?}, frame={frame:?}"
        );
        assert!(
            footer.size.height >= px(24.0),
            "footer squeezed: {footer:?}"
        );
        assert!(
            body.bottom() <= footer.top() + px(12.5),
            "body overlapped footer: body={body:?}, footer={footer:?}"
        );
    }
}
