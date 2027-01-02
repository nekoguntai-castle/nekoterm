//! The terminal's right-click menu in the window: opening it for a pane, owning the keyboard
//! while it is open (it is a `Layer::Menu` of the focus model), closing it, and running the
//! entry that was chosen. What the menu holds and the words for links and web searches are pure
//! functions in `term_menu`.

use super::*;
use crate::term_menu::{self, Cmd, MenuRequest, MenuState};
use gpui::ClipboardItem;

/// Snapshot of what the open terminal menu was built from (the choices act on this, not on
/// whatever the pane shows by the time one is picked).
struct TermMenuSnapshot {
    pane: PaneId,
    state: MenuState,
    block_prompt_line: Option<nekoterm_core::shell_integration::marks::LineId>,
    /// Where the menu opened: a submenu opens at the same place.
    at: gpui::Point<gpui::Pixels>,
}

impl Root {
    /// A pane's terminal asked for its menu. Ignored while a dialog, the palette or a menu owns
    /// the keyboard, and for a pane that is not the active one.
    pub(super) fn open_term_menu(
        &mut self,
        pane: PaneId,
        req: MenuRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.focus_state(window, cx).blocks_content() || !self.ws.is_active(pane) {
            return;
        }
        let Some(ps) = self.ws.pane(pane) else { return };
        // The same predicate as the Files button (a running shell, in a pane that has one).
        let ssh = matches!(&ps.view, Pane::Ssh(v) if v.read(cx).files_available());
        let tmux_entry = self.pane_offers_tmux_entry(pane, cx);
        let split_source = ps.split_source(cx);
        let same_host = crate::tab_label::splits_to_same_host(&split_source);
        let same_target = crate::tab_label::splits_to_same_target(&split_source);
        let tab = self.ws.tabs.get(self.ws.active);
        let recording = ps.view.is_casting(cx);
        let observe = ps.view.is_observe(cx);
        let broadcast_opt_out = ps.broadcast_opt_out;
        let state = MenuState {
            selection: req.selection,
            url: req.url,
            file_link: req.file_link,
            ssh,
            no_forwards: match &ps.view {
                Pane::Ssh(v) => v.read(cx).no_forwards_reason(),
                _ => None,
            },
            mosh: self.is_mosh_pane(pane, cx),
            tmux_entry,
            same_host,
            same_target,
            panes: tab.map_or(1, |t| t.pane_count()),
            zoomed: tab.is_some_and(|t| t.zoomed.is_some()),
            floating: tab.is_some_and(|t| t.is_floating(pane)),
            has_block: req.block_prompt_line.is_some(),
            block_failed: req.block_failed,
            recording,
            observe,
            broadcast_opt_out,
            // The setting is on and the pane has a session that can send or receive in band.
            inband: crate::inband_ui::enabled(&self.settings)
                && ps
                    .view
                    .terminal(cx)
                    .is_some_and(|v| v.read(cx).inband_control().is_some()),
            keys: term_menu::PaneKeys::from_keymap(&self.keymap),
        };
        let items = term_menu::items(&state);
        self.show_term_menu(
            pane,
            state,
            req.block_prompt_line,
            items,
            req.at,
            None,
            window,
            cx,
        );
    }

    /// Show the menu `items` (the menu itself, or one of its submenus) at `at` for `pane`.
    #[allow(clippy::too_many_arguments)]
    fn show_term_menu(
        &mut self,
        pane: PaneId,
        state: MenuState,
        block_prompt_line: Option<nekoterm_core::shell_integration::marks::LineId>,
        items: Vec<crate::ui::menu::MenuItem>,
        at: gpui::Point<gpui::Pixels>,
        // The parent row's name when `items` is one of its lists (a back row and Escape return).
        parent: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let open = TermMenuSnapshot {
            pane,
            state,
            block_prompt_line,
            at,
        };
        self.show_context_menu(
            ContextMenuSpec::new(
                MenuKind::Term,
                MenuStaleRule::ActivePane(pane),
                MenuFocusPolicy::RestoreActivePane,
                at,
                items,
            )
            .with_parent(parent),
            window,
            cx,
            move |this, id, _, window, cx| {
                this.term_menu_chosen(id, open, window, cx);
            },
        );
    }

    fn term_menu_chosen(
        &mut self,
        id: &str,
        open: TermMenuSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (pane, state, block_prompt_line, at) =
            (open.pane, open.state, open.block_prompt_line, open.at);
        // A pane that went away or lost its place while the menu was open gets nothing.
        if !self.ws.is_active(pane) {
            return;
        }
        // Escape or Left in a submenu: the menu it came from, again.
        if id == crate::ui::menu::BACK_ID {
            let items = term_menu::items(&state);
            self.show_term_menu(pane, state, block_prompt_line, items, at, None, window, cx);
            return;
        }
        let Some(cmd) = term_menu::cmd_of(id) else {
            return;
        };
        // Zoom and Close mean what the menu said when it opened: if the tab's pane count or zoom
        // changed meanwhile (the other pane exited), the choice is dropped.
        if matches!(cmd, Cmd::ZoomPane | Cmd::DetachPane | Cmd::ClosePane) {
            let tab = self.ws.tabs.get(self.ws.active);
            let panes = tab.map_or(1, |t| t.pane_count());
            let zoomed = tab.is_some_and(|t| t.zoomed.is_some());
            if term_menu::pane_entries_stale(&state, panes, zoomed) {
                return;
            }
        }
        let terminal = self.ws.pane(pane).and_then(|p| p.view.terminal(cx));
        match cmd {
            Cmd::Copy => {
                if let Some(text) = state.selection {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
            }
            Cmd::CopyOneLine => {
                if let Some(text) = state.selection {
                    cx.write_to_clipboard(ClipboardItem::new_string(term_menu::one_line(&text)));
                }
            }
            // The same path as Ctrl+Shift+V: bracketed paste, and the broadcast question.
            Cmd::Paste => {
                if let Some(t) = terminal {
                    t.update(cx, |v, cx| v.paste_clipboard(cx));
                }
            }
            Cmd::SelectAll => {
                if let Some(t) = terminal {
                    t.update(cx, |v, cx| v.select_all(cx));
                }
            }
            Cmd::Find => {
                if let Some(t) = terminal {
                    t.update(cx, |v, cx| v.open_find(window, cx));
                }
            }
            Cmd::SearchAllTabs => self.run_action(Action::SearchAllTabs, window, cx),
            Cmd::CopyMode => {
                if let Some(t) = terminal {
                    t.update(cx, |v, cx| v.toggle_copy_mode(window, cx));
                }
            }
            Cmd::QuickSelect => {
                if let Some(t) = terminal {
                    t.update(cx, |v, cx| v.toggle_quick_select(window, cx));
                }
            }
            Cmd::SwapPaneNext => self.run_action(Action::SwapPaneNext, window, cx),
            Cmd::SwapPanePrev => self.run_action(Action::SwapPanePrev, window, cx),
            Cmd::OpenLink => {
                if let Some(url) = state.url {
                    self.confirm_open_link(url, window, cx);
                }
            }
            Cmd::OpenFile => {
                if let Some(file_link) = state.file_link {
                    self.open_terminal_file_link(pane, file_link, window, cx);
                }
            }
            Cmd::SearchWeb => {
                if let Some(text) = state.selection {
                    self.confirm_web_search(&text, window, cx);
                }
            }
            Cmd::ExplainSelection => {
                if let Some(text) = state.selection {
                    self.explain_selection_with_ai(pane, &text, window, cx);
                }
            }
            Cmd::ExplainCommandError => {
                if let Some(line) = block_prompt_line {
                    self.explain_command_error_with_ai(pane, line, window, cx);
                }
            }
            Cmd::SplitRight => self.run_action(
                Action::SplitPane {
                    direction: SplitDirection::Right,
                },
                window,
                cx,
            ),
            Cmd::SplitDown => self.run_action(
                Action::SplitPane {
                    direction: SplitDirection::Down,
                },
                window,
                cx,
            ),
            // The keys' own actions: Close pane asks about a running session or transfers, and
            // with one pane it is the tab's own close question.
            Cmd::ClosePane => self.run_action(Action::ClosePane, window, cx),
            Cmd::DetachPane => self.run_action(Action::DetachPane, window, cx),
            Cmd::ZoomPane => self.run_action(Action::ToggleZoom, window, cx),
            Cmd::FloatPane => self.run_action(Action::ToggleFloatPane, window, cx),
            Cmd::OpenFiles => self.open_files_in_panel(window, cx),
            Cmd::PortForwards => self.run_action(Action::PortForwards, window, cx),
            Cmd::OpenTmuxSession => self.run_action(Action::OpenTmuxSession, window, cx),
            Cmd::CopyLastOutput => self.run_action(Action::CopyLastOutput, window, cx),
            Cmd::SelectCommandOutput => {
                if let (Some(t), Some(line)) = (terminal, block_prompt_line) {
                    t.update(cx, |v, cx| {
                        v.select_block_output(line, cx);
                    });
                }
            }
            Cmd::CopyCommandOutput => {
                if let (Some(t), Some(line)) = (terminal, block_prompt_line) {
                    let cut = t.update(cx, |v, cx| v.copy_block_output(line, cx));
                    match cut {
                        Some(true) => self.toast(
                            ToastLevel::Info,
                            "Copied command output (truncated at 1 MB).".into(),
                            cx,
                        ),
                        Some(false) => {
                            self.toast(ToastLevel::Success, "Copied command output.".into(), cx)
                        }
                        None => {}
                    }
                }
            }
            Cmd::PreviousPrompt => self.run_action(Action::PreviousPrompt, window, cx),
            Cmd::NextPrompt => self.run_action(Action::NextPrompt, window, cx),
            Cmd::ToggleAsciinemaRecord => {
                self.run_action(Action::ToggleAsciinemaRecord, window, cx)
            }
            Cmd::ExportAsciinema => self.run_action(Action::ExportAsciinema, window, cx),
            Cmd::ClearScrollback => self.run_action(Action::ClearScrollback, window, cx),
            Cmd::SaveOutputText => self.run_action(Action::SaveOutputText, window, cx),
            Cmd::ToggleObserve => self.toggle_observe_pane(pane, window, cx),
            Cmd::ToggleBroadcastOptOut => self.toggle_pane_broadcast_opt_out(pane, window, cx),
            Cmd::ToggleBroadcastTab => self.run_action(
                Action::ToggleBroadcast {
                    scope: crate::ui::broadcast::Scope::Tab,
                },
                window,
                cx,
            ),
            Cmd::ToggleBroadcastAll => self.run_action(
                Action::ToggleBroadcast {
                    scope: crate::ui::broadcast::Scope::All,
                },
                window,
                cx,
            ),
            Cmd::SplitRightLocal => self.run_action(
                Action::SplitPaneLocal {
                    direction: SplitDirection::Right,
                },
                window,
                cx,
            ),
            Cmd::SplitDownLocal => self.run_action(
                Action::SplitPaneLocal {
                    direction: SplitDirection::Down,
                },
                window,
                cx,
            ),
            Cmd::OpenFilesPane => self.run_action(Action::OpenFilesPane, window, cx),
            Cmd::SendFile => self.run_action(Action::InbandSendFile, window, cx),
            Cmd::ReceiveFile => self.run_action(Action::InbandReceiveFile, window, cx),
            // A submenu of this menu: the same pane, state and place, other rows.
            Cmd::Submenu(sub) => {
                let items = term_menu::sub_items(sub, &state);
                self.show_term_menu(
                    pane,
                    state,
                    block_prompt_line,
                    items,
                    at,
                    Some(sub.label()),
                    window,
                    cx,
                );
            }
        }
    }

    /// Ask before a link from the terminal opens in the browser. The text came from a program or
    /// a server, so the dialog shows the whole address, neutralised.
    pub(super) fn confirm_open_link(
        &mut self,
        url: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(link) = term_menu::parse_link(&url) else {
            return;
        };
        let href = link.href.clone();
        // The whole address, never cut (the details scroll), and the host on a line of its own.
        let spec = app::ConfirmSpec {
            title: "Open this link?".into(),
            message: "The link opens in your web browser. It was written by a program or a server, so check the host and the address first.".into(),
            confirm_label: "Open".into(),
            cancel_label: None,
            danger: false,
            starts_on_confirm: false,
            unattended: false,
            // The Enter that chose the menu entry must not answer this question.
            quiet_period: true,
            alt: None,
            details: vec![
                binding_trust::DetailLine {
                    label: "Host".into(),
                    text: binding_trust::quote(&link.host, link.host.chars().count()),
                    danger: false,
                },
                binding_trust::DetailLine {
                    label: "Address".into(),
                    text: binding_trust::quote(&href, href.chars().count()),
                    danger: false,
                },
            ],
            require_phrase: None,
            then: Rc::new(move |_window, cx| cx.open_url(&href)),
        };
        self.open_dialog(DialogKind::Confirm(spec), window, cx);
    }

    /// Ask before text from the terminal is sent to a search engine in the browser. The dialog
    /// shows the text as it will be sent and the address it opens.
    fn confirm_web_search(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(url) = term_menu::search_url(text) else {
            self.toast(
                ToastLevel::Info,
                "There is nothing to search for in the selection.".into(),
                cx,
            );
            return;
        };
        let sent = term_menu::search_text(text);
        let details = vec![
            binding_trust::DetailLine {
                label: "Text sent".into(),
                text: binding_trust::quote(&sent, term_menu::SEARCH_MAX_CHARS),
                danger: false,
            },
            binding_trust::DetailLine {
                label: "Address".into(),
                text: binding_trust::quote(&url, url.chars().count()),
                danger: false,
            },
        ];
        let spec = app::ConfirmSpec {
            title: "Search the web for the selection?".into(),
            message: "Your web browser opens a search on duckduckgo.com with the text below. The search engine and anyone who can see your web traffic will see it. Do not search for passwords or other secrets.".into(),
            confirm_label: "Search".into(),
            cancel_label: None,
            danger: false,
            starts_on_confirm: false,
            unattended: false,
            // The Enter that chose the menu entry must not answer this question.
            quiet_period: true,
            alt: None,
            details,
            require_phrase: None,
            then: Rc::new(move |_window, cx| cx.open_url(&url)),
        };
        self.open_dialog(DialogKind::Confirm(spec), window, cx);
    }

    /// Check whether `pane` must refuse AI explain actions due to Private status (including
    /// private tmux gateways) or hidden input / active prompt.
    fn explain_pane_refusal(&self, pane: PaneId, cx: &gpui::App) -> Option<&'static str> {
        let is_private = self.pane_is_private(pane)
            || self.active_pane_is_private(cx)
            || self
                .ws
                .pane(pane)
                .is_some_and(|ps| self.pane_is_hidden_from_mcp(pane, ps, cx));
        if is_private {
            return Some("Disabled in a Private tab.");
        }
        let hidden_or_prompt = self.ws.pane(pane).is_some_and(|p| {
            p.view.has_prompt(cx)
                || p.view
                    .terminal(cx)
                    .is_some_and(|t| t.read(cx).input_hidden())
        });
        if hidden_or_prompt {
            return Some("Disabled while hidden input (password prompt) is active.");
        }
        None
    }

    /// Open the AI panel and seed its composer with a sanitized, secret-scrubbed prompt for the
    /// selected terminal text. Never auto-sends so the user always reviews before contacting an LLM.
    fn explain_selection_with_ai(
        &mut self,
        pane: PaneId,
        raw_selection: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(reason) = self.explain_pane_refusal(pane, cx) {
            self.toast(ToastLevel::Info, reason.into(), cx);
            return;
        }
        let sanitized = nekoterm_core::mcp::strip_ansi_and_sanitize(raw_selection);
        let scrubbed = nekoterm_core::ai::scrub_secrets(&sanitized, None);
        let (bounded, cut) =
            nekoterm_core::mcp::cap_utf8_head(scrubbed.trim(), crate::ai_panel::MAX_CONTEXT_BYTES);
        if bounded.is_empty() {
            self.toast(
                ToastLevel::Info,
                "There is nothing in the selection to explain.".into(),
                cx,
            );
            return;
        }
        let note = if cut { " (truncated to 8 KiB)" } else { "" };
        let prompt = format!(
            "Explain this terminal output/selection and suggest next steps{note}:\n\n```\n{bounded}\n```"
        );
        self.open_ai_panel_with_seeded_prompt(prompt, window, cx);
    }

    /// Open the AI panel and seed its composer with a sanitized, secret-scrubbed prompt for a
    /// failed OSC 133 command block. Never auto-sends.
    fn explain_command_error_with_ai(
        &mut self,
        pane: PaneId,
        prompt_line: nekoterm_core::shell_integration::marks::LineId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(reason) = self.explain_pane_refusal(pane, cx) {
            self.toast(ToastLevel::Info, reason.into(), cx);
            return;
        }
        let Some(term) = self.ws.pane(pane).and_then(|p| p.view.terminal(cx)) else {
            return;
        };
        let Some(info) = term
            .read(cx)
            .block_failure_info(prompt_line, crate::ai_panel::MAX_CONTEXT_BYTES)
        else {
            self.toast(
                ToastLevel::Info,
                "No failed command output is available for that block.".into(),
                cx,
            );
            return;
        };
        let cmd_line = info
            .command
            .as_deref()
            .map(|c| {
                nekoterm_core::ai::scrub_secrets(
                    &nekoterm_core::mcp::strip_ansi_and_sanitize(c),
                    None,
                )
            })
            .filter(|c| !c.trim().is_empty());
        let output_clean = nekoterm_core::ai::scrub_secrets(
            &nekoterm_core::mcp::strip_ansi_and_sanitize(&info.output),
            None,
        );
        let (bounded_out, cut) = nekoterm_core::mcp::cap_utf8_head(
            output_clean.trim(),
            crate::ai_panel::MAX_CONTEXT_BYTES,
        );
        let trunc_note = if info.truncated || cut {
            " (truncated to 8 KiB)"
        } else {
            ""
        };
        let mut prompt = format!(
            "This command failed with exit code {}. Explain what went wrong and how to fix it{trunc_note}:\n",
            info.exit_code
        );
        if let Some(cmd) = cmd_line {
            prompt.push_str(&format!("\nCommand:\n```sh\n{}\n```\n", cmd.trim()));
        }
        if !bounded_out.is_empty() {
            prompt.push_str(&format!("\nOutput:\n```\n{bounded_out}\n```"));
        }
        self.open_ai_panel_with_seeded_prompt(prompt, window, cx);
    }

    fn open_ai_panel_with_seeded_prompt(
        &mut self,
        prompt: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ai_panel_visible = true;
        if f32::from(window.viewport_size().height) < 600.0 {
            self.set_widgets_visible(false, cx);
        }
        self.intent = Some(Intent::AiPanel);
        self.ai_panel.update(cx, |panel, cx| {
            panel.seed_explain_prompt(prompt, cx);
        });
        self.resize_all(window, cx);
        self.sync_focus(window, cx);
        cx.notify();
    }

    /// Open a local `file[:line[:col]]` path clicked or chosen from the menu in a plain local shell
    /// pane. Resolves the path and validates metadata + extension strictly off the UI thread.
    pub(super) fn open_terminal_file_link(
        &mut self,
        pane: PaneId,
        file_link: term_menu::FileLink,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ps) = self.ws.pane(pane) else {
            return;
        };
        if self.is_tmux_pane(pane) || !ps.origin.allows_local_file_links() {
            return;
        }
        let Pane::Local(view) = &ps.view else {
            return;
        };
        let local_pid = view.read(cx).local_pid();
        let osc7_cwd = view.read(cx).local_reported_cwd();
        let shown = crate::ui::display::display_text(&file_link.path, 120);

        app::bg_in(
            window,
            cx,
            move || -> Result<(), String> {
                let base_dir = local_pid
                    .and_then(nekoterm_core::platform::foreground)
                    .map(|f| f.cwd.into_path())
                    .or(osc7_cwd);
                let home_dir = nekoterm_core::platform::home_dir();
                let Some(resolved) = resolve_local_file_path(
                    &file_link.path,
                    base_dir.as_deref(),
                    home_dir.as_deref(),
                ) else {
                    return Err(format!("Could not resolve \"{shown}\"."));
                };
                if nekoterm_core::platform::is_unc_or_device_path(&resolved) {
                    return Err(
                        "Network or device paths cannot be opened in a local editor.".to_string(),
                    );
                }
                let meta = std::fs::metadata(&resolved)
                    .map_err(|_| format!("File not found: \"{shown}\"."))?;
                if !meta.is_file() {
                    return Err(format!("\"{shown}\" is not a regular file."));
                }
                if let Some(name) = resolved.file_name().and_then(|n| n.to_str())
                    && nekoterm_core::platform::is_dangerous_edit_extension(name)
                {
                    return Err(
                        "Executable or launcher files cannot be opened in a local editor."
                            .to_string(),
                    );
                }
                let canonical = std::fs::canonicalize(&resolved)
                    .map_err(|_| format!("File not found: \"{shown}\"."))?;
                if nekoterm_core::platform::is_unc_or_device_path(&canonical) {
                    return Err(
                        "Network or device paths cannot be opened in a local editor.".to_string(),
                    );
                }
                if let Some(name) = canonical.file_name().and_then(|n| n.to_str())
                    && nekoterm_core::platform::is_dangerous_edit_extension(name)
                {
                    return Err(
                        "Executable or launcher files cannot be opened in a local editor."
                            .to_string(),
                    );
                }
                nekoterm_core::platform::open_in_editor_at(&resolved, file_link.line, file_link.col)
                    .map_err(|e| format!("Could not open \"{shown}\": {e}"))
            },
            move |root: &mut Root, res, _window, cx| {
                if let Err(msg) = res {
                    root.toast(ToastLevel::Warning, msg, cx);
                }
            },
        );
    }
}

fn has_double_or_mixed_slash(s: &str) -> bool {
    s.as_bytes()
        .windows(2)
        .any(|w| matches!(w[0], b'/' | b'\\') && matches!(w[1], b'/' | b'\\'))
}

fn has_ascii_drive_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

fn is_safe_relative_tail(p: &std::path::Path) -> bool {
    use std::path::Component;
    !p.components()
        .any(|c| matches!(c, Component::RootDir | Component::Prefix(_)))
}

/// Pure local path resolution for clickable terminal file links: expands `~/` / `~\`, accepts
/// absolute local paths, and joins safe relative paths against `base_dir`. Rejects UNC/network
/// and mixed-slash prefixes (`//`, `\\`, `/\`, `\/`), `~otheruser/...`, `Path::join` replacement
/// tails, Windows UNC/device paths, and NUL/control characters.
pub(crate) fn resolve_local_file_path(
    raw: &str,
    base_dir: Option<&std::path::Path>,
    home_dir: Option<&std::path::Path>,
) -> Option<std::path::PathBuf> {
    if raw.is_empty()
        || has_double_or_mixed_slash(raw)
        || raw.contains('\0')
        || raw.chars().any(char::is_control)
    {
        return None;
    }
    if let Some(after_tilde) = raw.strip_prefix('~') {
        let rest = after_tilde
            .strip_prefix('/')
            .or_else(|| after_tilde.strip_prefix('\\'))?;
        if rest.is_empty()
            || rest.starts_with(['/', '\\'])
            || has_ascii_drive_prefix(rest)
            || !is_safe_relative_tail(std::path::Path::new(rest))
        {
            return None;
        }
        let joined = home_dir?.join(rest);
        return (!nekoterm_core::platform::is_unc_or_device_path(&joined)).then_some(joined);
    }
    let p = std::path::Path::new(raw);
    if p.is_absolute() {
        return (!nekoterm_core::platform::is_unc_or_device_path(p)).then(|| p.to_path_buf());
    }
    if raw.starts_with(['/', '\\']) || has_ascii_drive_prefix(raw) || !is_safe_relative_tail(p) {
        return None;
    }
    let joined = base_dir?.join(p);
    (!nekoterm_core::platform::is_unc_or_device_path(&joined)).then_some(joined)
}

#[cfg(test)]
mod tests {
    use super::resolve_local_file_path;
    use std::path::Path;

    #[test]
    fn resolve_local_file_path_handles_tilde_absolute_relative_and_rejects_unc() {
        let base = Path::new("/work/proj");
        let home = Path::new("/home/tester");

        assert_eq!(
            resolve_local_file_path("~/notes.txt", Some(base), Some(home)),
            Some(home.join("notes.txt"))
        );
        assert_eq!(
            resolve_local_file_path("~/notes.txt", Some(base), None),
            None
        );
        let abs = std::env::temp_dir().join("nekoterm_hosts_test");
        let abs_str = abs.to_str().expect("utf8 temp dir");
        assert_eq!(
            resolve_local_file_path(abs_str, Some(base), Some(home)),
            Some(abs)
        );
        #[cfg(unix)]
        assert_eq!(
            resolve_local_file_path("/etc/hosts", Some(base), Some(home)),
            Some(std::path::PathBuf::from("/etc/hosts"))
        );
        assert_eq!(
            resolve_local_file_path("src/view.rs", Some(base), Some(home)),
            Some(base.join("src/view.rs"))
        );
        assert_eq!(
            resolve_local_file_path("src/view.rs", None, Some(home)),
            None
        );

        for bad in [
            "",
            "//server/share/a.rs",
            r"\\server\share\a.rs",
            r"/\attacker.com\share\foo.rs",
            r"\/attacker.com\share\foo.rs",
            r"~/\\attacker.com\share\foo.rs",
            "~//etc/passwd",
            "~otheruser/foo.rs",
            r"~/C:\Windows\win.ini",
            r"\Windows\win.ini",
            "a\0b.rs",
        ] {
            assert_eq!(
                resolve_local_file_path(bad, Some(base), Some(home)),
                None,
                "{bad:?}"
            );
        }
    }

    /// M2 regression test: explain_pane_refusal blocks hidden-input panes and Private panes.
    #[cfg(not(windows))]
    #[gpui::test]
    fn explain_pane_refusal_blocks_private_and_hidden_input_panes(cx: &mut gpui::TestAppContext) {
        use crate::root::*;
        use crate::session::{EventSource, Session, SessionEvent};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::mpsc::{Receiver, channel};

        struct StubSession(Arc<AtomicBool>);
        impl Session for StubSession {
            fn write(&self, _data: &[u8]) {}
            fn resize(&self, _cols: u16, _rows: u16) {}
            fn close(&self) {}
            fn kind(&self) -> Option<nekoterm_core::stream::SessionKind> {
                Some(nekoterm_core::stream::SessionKind::Pty)
            }
            fn input_hidden(&self) -> Option<bool> {
                Some(self.0.load(Ordering::Relaxed))
            }
        }
        struct StubEvents(Receiver<SessionEvent>);
        impl EventSource for StubEvents {
            fn recv(&mut self) -> Option<SessionEvent> {
                self.0.recv().ok()
            }
        }

        let hidden = Arc::new(AtomicBool::new(false));
        let (_tx, rx) = channel();
        let (root, cx) = cx.add_window_view(Root::new_for_test);
        cx.run_until_parked();

        let pane = cx.update(|window, cx| {
            let term = cx.new(|cx| {
                TerminalView::from_connected_with(
                    crate::view::TermSettings::default(),
                    Arc::new(Theme::default()),
                    "term".into(),
                    Connected {
                        session: Arc::new(StubSession(Arc::clone(&hidden))),
                        events: Box::new(StubEvents(rx)),
                    },
                    None,
                    80,
                    24,
                    cx,
                )
            });
            root.update(cx, |r, cx| {
                let pane_id = PaneId::alloc();
                let sub = cx.subscribe(&term, |_, _, _, _| {});
                r.push_tab(
                    pane_id,
                    Pane::Local(term),
                    "term".into(),
                    None,
                    Layers::default(),
                    LogMeta::default(),
                    None,
                    sub,
                    Placement::NewTab,
                    window,
                    cx,
                );
                pane_id
            })
        });

        root.update(cx, |r, cx| {
            assert_eq!(r.explain_pane_refusal(pane, cx), None);
            hidden.store(true, Ordering::Relaxed);
            assert_eq!(
                r.explain_pane_refusal(pane, cx),
                Some("Disabled while hidden input (password prompt) is active.")
            );
            hidden.store(false, Ordering::Relaxed);
            assert_eq!(r.explain_pane_refusal(pane, cx), None);
            if let Some(ps) = r.ws.pane_mut(pane) {
                ps.private = true;
            }
            assert_eq!(
                r.explain_pane_refusal(pane, cx),
                Some("Disabled in a Private tab.")
            );
        });
    }
}
