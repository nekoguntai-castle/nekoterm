//! The editor's sections for telnet and serial bookmarks and for session logging. A child module of
//! the editor so it reuses the editor's fields, rows and validation display; the model it edits is
//! `streams::form`.

use super::{BookmarkEditor, eid};
use crate::app::bg_in;
use crate::streams::form::{StreamForm, Tri};
use crate::ui::select::{Select, SelectEvent, SelectOption};
use crate::ui::widgets::{
    ButtonKind, button, checkbox, form_row, message, section_title, segment, segmented,
};
use gpui::{
    AppContext, ClickEvent, Context, Entity, IntoElement, ParentElement, Styled, Subscription,
    Window, div, px,
};
use nekoterm_core::serial::PortInfo;
use nekoterm_store::model::{
    LogKind, SerialEol, SerialFlow, SerialParity, TelnetBinary, TelnetEnter,
};

/// Lifecycle of serial port enumeration: explicit state prevents re-scanning on every render when
/// the machine has zero serial ports.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PortScan {
    #[default]
    Unloaded,
    Loading,
    Loaded(Vec<PortInfo>),
    Failed(String),
}

impl PortScan {
    pub fn is_loading(&self) -> bool {
        matches!(self, PortScan::Loading)
    }

    pub fn should_auto_scan(&self) -> bool {
        matches!(self, PortScan::Unloaded)
    }

    pub fn error(&self) -> Option<&str> {
        match self {
            PortScan::Failed(e) => Some(e.as_str()),
            _ => None,
        }
    }
}

/// The enumerated serial ports and the combo that lists them.
pub struct StreamUi {
    pub port_select: Entity<Select>,
    pub scan: PortScan,
    pub _sub: Subscription,
}

impl StreamUi {
    pub fn new(p: crate::ui::palette::Palette, cx: &mut Context<BookmarkEditor>) -> StreamUi {
        let port_select = cx.new(|cx| {
            let mut s = Select::new(
                vec![SelectOption::new("", "(choose a detected port)")],
                Some(String::new()),
                p,
                cx,
            );
            s.set_width(px(300.0));
            s
        });
        let sub = cx.subscribe(
            &port_select,
            |this: &mut BookmarkEditor, _s, ev: &SelectEvent, cx| {
                let SelectEvent::Changed(v) = ev;
                if v.is_empty() {
                    return;
                }
                this.m.st.serial_port = v.clone();
                if let Some(f) = this.fields.get("s_port") {
                    let v = v.clone();
                    f.update(cx, |f, cx| f.set_text(&v, cx));
                }
                this.mark_touched("s_port");
                this.on_changed(cx);
            },
        );
        StreamUi {
            port_select,
            scan: PortScan::Unloaded,
            _sub: sub,
        }
    }
}

impl BookmarkEditor {
    /// Enumerate the serial ports on a background thread and fill the combo.
    pub(super) fn refresh_ports(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.st_ui.scan.is_loading() {
            return;
        }
        self.st_ui.scan = PortScan::Loading;
        cx.notify();
        bg_in(
            window,
            cx,
            || nekoterm_core::serial::list_ports().map_err(|e| e.to_string()),
            |this, r, _window, cx| {
                match r {
                    Ok(ports) => {
                        let mut opts = vec![SelectOption::new(
                            "",
                            if ports.is_empty() {
                                "(no serial ports found)"
                            } else {
                                "(choose a detected port)"
                            },
                        )];
                        opts.extend(ports.iter().map(|p| {
                            // Descriptions come from the device: cleaned by the core, capped again here.
                            let d = crate::ui::display::title_text(&p.description, "");
                            SelectOption::new(
                                p.name.clone(),
                                if d.is_empty() {
                                    p.name.clone()
                                } else {
                                    format!("{}  {}", p.name, d)
                                },
                            )
                        }));
                        let cur = this.m.st.serial_port.clone();
                        let sel = ports.iter().any(|p| p.name == cur).then_some(cur);
                        this.st_ui.scan = PortScan::Loaded(ports);
                        this.st_ui.port_select.update(cx, |s, cx| {
                            s.set_options(opts, cx);
                            s.set_selected(Some(sel.as_deref().unwrap_or("")), cx);
                        });
                    }
                    Err(e) => {
                        this.st_ui.scan =
                            PortScan::Failed(format!("Could not list the serial ports: {e}"));
                    }
                }
                cx.notify();
            },
        );
    }

    /// A row of exclusive choices over a `StreamForm` field.
    fn pick<T: Copy + PartialEq + 'static>(
        &self,
        id: &'static str,
        cur: T,
        opts: &[(&'static str, T)],
        cx: &mut Context<Self>,
        set: fn(&mut StreamForm, T),
    ) -> gpui::AnyElement {
        let p = self.palette;
        let segs = opts
            .iter()
            .map(|(label, v)| {
                let v = *v;
                segment(
                    eid(format!("{id}-{label}")),
                    *label,
                    cur == v,
                    &p,
                    cx.listener(move |this, _e, _w, cx| {
                        this.sync(cx);
                        set(&mut this.m.st, v);
                        this.on_changed(cx);
                    }),
                )
            })
            .collect();
        segmented(eid(id), &p, segs).into_any_element()
    }

    fn st_check(
        &self,
        id: &'static str,
        label: &str,
        checked: bool,
        cx: &mut Context<Self>,
        set: fn(&mut StreamForm, bool),
    ) -> gpui::AnyElement {
        checkbox(
            eid(id),
            label.to_string(),
            checked,
            true,
            &self.palette,
            cx.listener(move |this, _e: &ClickEvent, _w, cx| {
                this.sync(cx);
                set(&mut this.m.st, !checked);
                this.login_unticked(cx);
                this.on_changed(cx);
            }),
        )
        .into_any_element()
    }

    fn tri(
        &self,
        id: &'static str,
        cur: Tri,
        cx: &mut Context<Self>,
        set: fn(&mut StreamForm, Tri),
    ) -> gpui::AnyElement {
        self.pick(
            id,
            cur,
            &[
                ("Driver default", Tri::Default),
                ("On", Tri::On),
                ("Off", Tri::Off),
            ],
            cx,
            set,
        )
    }

    pub(super) fn telnet_section(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = self.palette;
        let st = self.m.st.clone();
        let mut c = div().flex().flex_col();
        c = c.child(section_title("Connection", &p));
        c = c.child(self.row("Host", "host", None));
        c = c.child(form_row(
            "Port",
            None,
            div().w(px(110.0)).child(self.field("port")),
            &p,
        ));
        c = c.child(self.row(
            "Connect timeout (s)",
            "t_connect_timeout",
            Some("1 to 600 seconds; empty uses the 15 s default."),
        ));
        c = c.child(self.row(
            "TCP keepalive (s)",
            "t_keepalive",
            Some("0 turns keepalive off; empty uses the 60 s default."),
        ));
        c = c.child(section_title("Terminal", &p));
        c = c.child(self.row(
            "Terminal type",
            "term",
            Some("Answered when the server asks (TTYPE)."),
        ));
        c = c.child(form_row(
            "Binary mode",
            Some("RFC 856".into()),
            self.pick(
                "binary",
                st.binary,
                &[
                    ("Refuse", TelnetBinary::Refuse),
                    ("Accept", TelnetBinary::Accept),
                    ("Request", TelnetBinary::Request),
                ],
                cx,
                |s, v| s.binary = v,
            ),
            &p,
        ));
        c = c.child(form_row(
            "Enter sends",
            Some("Outside binary mode.".into()),
            self.pick(
                "enter",
                st.enter,
                &[
                    ("CR NUL", TelnetEnter::CrNul),
                    ("CR LF", TelnetEnter::CrLf),
                    ("CR", TelnetEnter::Raw),
                ],
                cx,
                |s, v| s.enter = v,
            ),
            &p,
        ));
        c = c.child(form_row(
            "Line endings",
            None,
            self.st_check(
                "lf-crlf",
                "Turn a bare LF from the server into CR LF",
                st.lf_to_crlf,
                cx,
                |s, v| s.lf_to_crlf = v,
            ),
            &p,
        ));
        c = c.child(section_title("Automatic login", &p));
        c = c.child(form_row(
            "Login",
            None,
            self.st_check(
                "login",
                "Answer the login prompts for me",
                st.login,
                cx,
                |s, v| s.login = v,
            ),
            &p,
        ));
        if st.login {
            c = c.child(self.row("User name", "user", Some("Plain text, one line.")));
            if let Some(pr) = &self.status.problem {
                let mut warn = div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(message(pr.clone(), p.warn));
                if self.status.unlock {
                    warn = warn.child(button(
                        "unlock",
                        "Unlock...",
                        ButtonKind::Secondary,
                        true,
                        &p,
                        cx.listener(|this, _e, _w, cx| this.unlock(cx)),
                    ));
                }
                c = c.child(warn);
            }
            let pw = self.password.clone();
            c = c.child(self.secret_row(
                "Password",
                &pw,
                self.status.password,
                self.remove_password,
                cx,
                |t| t.remove_password = !t.remove_password,
            ));
            c = c.child(form_row(
                "",
                Some("Most telnet servers announce echo for the whole session, so this only keeps the password from a server that plainly does not hide input; it does not prove the server hides it at the password prompt. The password is stored in the system keychain or the encrypted vault, tied to this host, port and user name, never in the bookmark.".into()),
                self.st_check("need-echo", "Send the saved password only if the server has taken over echo", st.need_echo, cx, |s, v| s.need_echo = v),
                &p,
            ));
        }
        c = c.child(self.env_ui(cx));
        c.into_any_element()
    }

    pub(super) fn serial_section(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let p = self.palette;
        let st = self.m.st.clone();
        if self.st_ui.scan.should_auto_scan() {
            self.refresh_ports(window, cx);
        }
        let mut c = div().flex().flex_col();
        c = c.child(section_title("Port", &p));
        let loading = self.st_ui.scan.is_loading();
        let combo = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(
                div()
                    .flex()
                    .gap(px(6.0))
                    .items_start()
                    .child(self.st_ui.port_select.clone())
                    .child(button(
                        "ports-refresh",
                        if loading { "Searching..." } else { "Refresh" },
                        ButtonKind::Secondary,
                        !loading,
                        &p,
                        cx.listener(|this, _e, w, cx| this.refresh_ports(w, cx)),
                    )),
            )
            .child(self.field("s_port"));
        c = c.child(form_row(
            "Port",
            Some("Pick a detected port or type one (/dev/ttyUSB0, COM3).".into()),
            combo,
            &p,
        ));
        if let Some(e) = self.st_ui.scan.error() {
            c = c.child(message(e.to_string(), p.warn));
        }
        c = c.child(form_row(
            "Baud rate",
            None,
            div().w(px(140.0)).child(self.field("s_baud")),
            &p,
        ));
        c = c.child(form_row(
            "Data bits",
            None,
            self.pick(
                "data-bits",
                st.data_bits,
                &[("5", 5u8), ("6", 6), ("7", 7), ("8", 8)],
                cx,
                |s, v| s.data_bits = v,
            ),
            &p,
        ));
        c = c.child(form_row(
            "Parity",
            None,
            self.pick(
                "parity",
                st.parity,
                &[
                    ("None", SerialParity::None),
                    ("Odd", SerialParity::Odd),
                    ("Even", SerialParity::Even),
                ],
                cx,
                |s, v| s.parity = v,
            ),
            &p,
        ));
        c = c.child(form_row(
            "Stop bits",
            None,
            self.pick(
                "stop-bits",
                st.stop_bits,
                &[("1", 1u8), ("2", 2)],
                cx,
                |s, v| s.stop_bits = v,
            ),
            &p,
        ));
        c = c.child(form_row(
            "Flow control",
            None,
            self.pick(
                "flow",
                st.flow,
                &[
                    ("None", SerialFlow::None),
                    ("RTS/CTS", SerialFlow::RtsCts),
                    ("XON/XOFF", SerialFlow::XonXoff),
                ],
                cx,
                |s, v| s.flow = v,
            ),
            &p,
        ));
        c = c.child(section_title("Text", &p));
        let eols = [
            ("Keep", SerialEol::Keep),
            ("LF\u{2192}CRLF", SerialEol::LfToCrLf),
            ("CR\u{2192}CRLF", SerialEol::CrToCrLf),
            ("Any\u{2192}CRLF", SerialEol::AnyToCrLf),
            ("CR\u{2192}LF", SerialEol::CrToLf),
        ];
        c = c.child(form_row(
            "Received line ends",
            Some("Device to screen.".into()),
            self.pick("rx-eol", st.rx_eol, &eols, cx, |s, v| s.rx_eol = v),
            &p,
        ));
        c = c.child(form_row(
            "Sent line ends",
            Some("Enter arrives as CR.".into()),
            self.pick("tx-eol", st.tx_eol, &eols, cx, |s, v| s.tx_eol = v),
            &p,
        ));
        c = c.child(form_row(
            "Local echo",
            None,
            self.st_check(
                "local-echo",
                "Show what I type (for devices that do not echo)",
                st.local_echo,
                cx,
                |s, v| s.local_echo = v,
            ),
            &p,
        ));
        c = c.child(section_title("Control lines", &p));
        c = c.child(form_row(
            "DTR at open",
            None,
            self.tri("dtr", st.dtr, cx, |s, v| s.dtr = v),
            &p,
        ));
        c = c.child(form_row(
            "RTS at open",
            None,
            self.tri("rts", st.rts, cx, |s, v| s.rts = v),
            &p,
        ));
        c = c.child(section_title("When the device goes away", &p));
        c = c.child(form_row(
            "Reconnect",
            None,
            self.st_check(
                "reconnect",
                "Wait for the device and reattach",
                st.reconnect,
                cx,
                |s, v| s.reconnect = v,
            ),
            &p,
        ));
        if st.reconnect {
            c = c.child(form_row(
                "",
                Some("A different USB device that takes the port's name is refused.".into()),
                self.st_check(
                    "same-device",
                    "Only reattach the same USB device",
                    st.same_device,
                    cx,
                    |s, v| s.same_device = v,
                ),
                &p,
            ));
        }
        c.into_any_element()
    }

    pub(super) fn logging_section(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = self.palette;
        let st = self.m.st.clone();
        let mut c = div().flex().flex_col();
        c = c.child(section_title("Session log for this bookmark", &p));
        let modes = [
            ("Global", None),
            ("Off", Some(LogKind::Off)),
            ("Raw", Some(LogKind::Raw)),
            ("Text", Some(LogKind::Text)),
        ];
        c = c.child(form_row(
            "Logging",
            Some("Where the files go is set in Settings.".into()),
            self.pick("log-mode", st.log_mode, &modes, cx, |s, v| s.log_mode = v),
            &p,
        ));
        c = c.child(form_row(
            "Time stamps",
            Some("Text logs only.".into()),
            self.tri("log-ts", st.log_timestamps, cx, |s, v| s.log_timestamps = v),
            &p,
        ));
        c = c.child(form_row(
            "Log typed input",
            None,
            self.tri("log-input", st.log_input, cx, |s, v| s.log_input = v),
            &p,
        ));
        if st.log_input == Tri::On && st.log_mode != Some(LogKind::Off) {
            c = c.child(message("Warning: typed input includes passwords typed at prompts that do not echo. They would be written to the log in plain text.", p.danger));
        }
        c.into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_port_scan_result_does_not_retrigger_auto_scan() {
        let mut scan = PortScan::default();
        assert!(scan.should_auto_scan());
        assert!(!scan.is_loading());
        scan = PortScan::Loading;
        assert!(!scan.should_auto_scan());
        assert!(scan.is_loading());
        // Zero detected serial ports must settle in Loaded(empty), not re-trigger auto-scan.
        scan = PortScan::Loaded(Vec::new());
        assert!(!scan.should_auto_scan());
        assert!(!scan.is_loading());
        assert_eq!(scan.error(), None);
        // A failure also does not loop auto-scan and exposes its error.
        scan = PortScan::Failed("permission denied".into());
        assert!(!scan.should_auto_scan());
        assert_eq!(scan.error(), Some("permission denied"));
    }
}
