//! MCP Servers management dialog (`Action::ManageMcpServers` or Settings -> General -> MCP servers).
//!
//! Security invariants:
//! * `ui.mcp_servers` is machine-local (never exported/imported).
//! * Newly added or unconfirmed servers start `enabled: false, confirmed: false`.
//! * Confirming & enabling an external stdio MCP server ALWAYS goes through `DialogKind::Confirm`
//!   (`danger: true`, `DANGER_GRACE`, Cancel default) displaying the exact command and arguments.

use std::collections::{HashMap, HashSet};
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
    saving: bool,
    testing: HashSet<String>,
    test_gen: HashMap<String, u64>,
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
            saving: false,
            testing: HashSet::new(),
            test_gen: HashMap::new(),
            test_status: HashMap::new(),
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            _subs: subs,
        }
    }

    fn persist_servers(&mut self, next: Vec<McpServerConfig>, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let prev = std::mem::replace(&mut self.servers, next.clone());
        let json = serde_json::to_string(&next).unwrap_or_else(|_| "[]".into());
        self.saving = true;
        self.error = None;
        cx.notify();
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
                    .map(|_| ())
                    .map_err(|e| crate::app::describe_store_error(&e))
            },
            move |this, res, cx| this.finish_persist(prev, res, cx),
        );
    }

    fn finish_persist(
        &mut self,
        prev: Vec<McpServerConfig>,
        res: Option<Result<(), String>>,
        cx: &mut Context<Self>,
    ) {
        self.saving = false;
        match res {
            Some(Ok(())) => {}
            Some(Err(why)) => {
                self.servers = prev;
                self.error = Some(why);
            }
            None => {
                self.servers = prev;
            }
        }
        cx.notify();
    }

    fn add_server(&mut self, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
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
        let mut next = self.servers.clone();
        next.push(cfg);
        self.name.update(cx, |f, cx| f.clear(cx));
        self.command.update(cx, |f, cx| f.clear(cx));
        self.args.update(cx, |f, cx| f.clear(cx));
        self.persist_servers(next, cx);
    }

    fn invalidate_test(&mut self, id: &str) {
        self.testing.remove(id);
        self.test_status.remove(id);
        let generation = self.test_gen.entry(id.to_string()).or_insert(0);
        *generation = generation.wrapping_add(1);
    }

    fn confirm_and_enable(&mut self, id: String, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let Some(cfg) = self.servers.iter().find(|s| s.id == id).cloned() else {
            return;
        };
        if cfg.confirmed {
            let mut next = self.servers.clone();
            if let Some(s) = next.iter_mut().find(|s| s.id == id) {
                s.enabled = !s.enabled;
                if !s.enabled {
                    self.invalidate_test(&id);
                }
                self.persist_servers(next, cx);
            }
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
                    if d.saving {
                        return;
                    }
                    let mut next = d.servers.clone();
                    if let Some(s) = next.iter_mut().find(|s| s.id == id) {
                        s.confirmed = true;
                        s.enabled = true;
                        d.persist_servers(next, cx);
                    }
                });
            }),
        };
        cx.emit(AppRequest::Open(DialogKind::Confirm(spec)));
    }

    fn remove_server(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let mut next = self.servers.clone();
        let before = next.len();
        next.retain(|s| s.id != id);
        if next.len() != before {
            self.invalidate_test(id);
            self.persist_servers(next, cx);
        }
    }

    fn test_server(&mut self, id: String, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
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
        if self.testing.contains(&id) {
            return;
        }
        let generation = {
            let entry = self.test_gen.entry(id.clone()).or_insert(0);
            *entry = entry.wrapping_add(1);
            *entry
        };
        self.testing.insert(id.clone());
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
                this.finish_test(&id_done, generation, res, cx);
            },
        );
    }

    fn finish_test(
        &mut self,
        id: &str,
        generation: u64,
        res: Result<Vec<String>, String>,
        cx: &mut Context<Self>,
    ) {
        if self.test_gen.get(id).copied() != Some(generation) {
            return;
        }
        self.testing.remove(id);
        if !self.servers.iter().any(|s| s.id == id && s.may_spawn()) {
            self.test_status.remove(id);
            cx.notify();
            return;
        }
        match res {
            Ok(names) => {
                let summary = if names.is_empty() {
                    "Connected (0 tools advertised)".into()
                } else {
                    format!("{} tool(s): {}", names.len(), names.join(", "))
                };
                self.test_status.insert(id.to_string(), (true, summary));
            }
            Err(err) => {
                self.test_status.insert(id.to_string(), (false, err));
            }
        }
        cx.notify();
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
                                !self.saving,
                                &p,
                                cx.listener(move |this, _e, _w, cx| {
                                    this.confirm_and_enable(id_toggle.clone(), cx)
                                }),
                            ))
                            .child({
                                let can_test =
                                    !self.saving && s.may_spawn() && !self.testing.contains(&s.id);
                                button(
                                    gpui::ElementId::Name(format!("mcp-test-{i}").into()),
                                    if self.testing.contains(&s.id) {
                                        "Testing..."
                                    } else {
                                        "Test tools"
                                    },
                                    ButtonKind::Secondary,
                                    can_test,
                                    &p,
                                    cx.listener(move |this, _e, _w, cx| {
                                        if can_test {
                                            this.test_server(id_test.clone(), cx);
                                        }
                                    }),
                                )
                            })
                            .child(button(
                                gpui::ElementId::Name(format!("mcp-del-{i}").into()),
                                "Remove",
                                ButtonKind::Danger,
                                !self.saving,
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
                        !self.saving,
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

    #[gpui::test]
    fn persist_servers_guards_concurrent_mutations_and_rolls_back_on_error_or_none(
        cx: &mut TestAppContext,
    ) {
        let (dialog, cx): (_, &mut VisualTestContext) = cx.add_window_view(McpServersDialog::new);
        let initial = vec![McpServerConfig {
            id: "s1".into(),
            name: "Local".into(),
            command: "nekoterm".into(),
            args: vec!["--mcp".into()],
            enabled: true,
            confirmed: true,
        }];
        dialog.update(cx, |d, cx| {
            d.servers = initial.clone();
            d.saving = true;
            d.name.update(cx, |f, cx| f.set_text("Extra", cx));
            d.command.update(cx, |f, cx| f.set_text("echo", cx));

            // Concurrent mutations and tool tests while saving == true must be ignored.
            d.add_server(cx);
            d.confirm_and_enable("s1".into(), cx);
            d.remove_server("s1", cx);
            d.test_server("s1".into(), cx);
            assert_eq!(d.servers, initial);
            assert!(!d.testing.contains("s1"));
            assert!(!d.test_status.contains_key("s1"));

            // Simulate Err persist: rolls back and sets error.
            let optimistic = vec![];
            d.servers = optimistic;
            d.finish_persist(initial.clone(), Some(Err("vault locked".into())), cx);
            assert!(!d.saving);
            assert_eq!(d.servers, initial);
            assert_eq!(d.error.as_deref(), Some("vault locked"));

            // Simulate None (no store service): rolls back silently.
            d.saving = true;
            d.error = None;
            d.servers = vec![];
            d.finish_persist(initial.clone(), None, cx);
            assert!(!d.saving);
            assert_eq!(d.servers, initial);
            assert!(d.error.is_none());
        });
    }

    #[gpui::test]
    fn test_server_ignores_stale_generations_and_removed_or_disabled_servers(
        cx: &mut TestAppContext,
    ) {
        let (dialog, cx): (_, &mut VisualTestContext) = cx.add_window_view(McpServersDialog::new);
        let srv = McpServerConfig {
            id: "s1".into(),
            name: "Local".into(),
            command: "nekoterm".into(),
            args: vec!["--mcp".into()],
            enabled: true,
            confirmed: true,
        };
        dialog.update(cx, |d, cx| {
            d.servers = vec![srv.clone()];
            d.testing.insert("s1".into());
            d.test_gen.insert("s1".into(), 2);

            // While testing, a second test_server call is ignored without bumping generation.
            d.test_server("s1".into(), cx);
            assert_eq!(d.test_gen.get("s1").copied(), Some(2));

            // Stale generation completion is ignored.
            d.finish_test("s1", 1, Ok(vec!["stale_tool".into()]), cx);
            assert!(d.testing.contains("s1"));
            assert!(!d.test_status.contains_key("s1"));

            // Matching generation updates test_status and clears testing.
            d.finish_test("s1", 2, Ok(vec!["real_tool".into()]), cx);
            assert!(!d.testing.contains("s1"));
            assert_eq!(
                d.test_status.get("s1"),
                Some(&(true, "1 tool(s): real_tool".to_string()))
            );

            // Disabled server ignores late completion and clears status.
            d.servers[0].enabled = false;
            d.testing.insert("s1".into());
            d.test_gen.insert("s1".into(), 3);
            d.finish_test("s1", 3, Ok(vec!["ghost".into()]), cx);
            assert!(!d.testing.contains("s1"));
            assert!(!d.test_status.contains_key("s1"));

            // Removed server ignores late completion and does not resurrect status.
            d.servers.clear();
            d.testing.insert("s1".into());
            d.test_gen.insert("s1".into(), 4);
            d.finish_test("s1", 4, Err("late err".into()), cx);
            assert!(!d.testing.contains("s1"));
            assert!(!d.test_status.contains_key("s1"));
        });
    }
}
