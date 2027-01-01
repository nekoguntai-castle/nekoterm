//! The hand-recorded rows of the ways-in dump (`Dump::code`, `Dump::other`): a control drawn inline
//! in a view has no pure builder, so each row names the source file and one piece of text that
//! must still be in it. A test reads the files and fails when the text is gone (the control was
//! renamed or moved: re-read it and update the row and this table) or when a row has no entry here.

/// `(action@place, file, needle)`. The key is the `action` column and the `place` column of the row.
pub(super) const NEEDLES: &[(&str, &str, &str)] = &[
    (
        "new_window@tabbar",
        "root.rs",
        r##"tip("New window", &Action::NewWindow)"##,
    ),
    (
        "show_shortcuts@tabbar",
        "root.rs",
        r##"tip("Keyboard shortcuts", &Action::ShowShortcuts)"##,
    ),
    (
        "command_palette@tabbar",
        "root.rs",
        r##"tip("Command palette", &Action::CommandPalette)"##,
    ),
    (
        "settings@tabbar",
        "root.rs",
        r##"tip("Settings", &Action::Settings)"##,
    ),
    (
        "new_tab_with_shell@tabbar",
        "ui/tabs.rs",
        r##".child("+")"##,
    ),
    ("close_tab@tabbar", "ui/tabs.rs", r##".child("\u{00d7}")"##),
    (
        "~update-mark@tabbar",
        "root.rs",
        r##"mark_button("update-mark""##,
    ),
    (
        "~plus.layout@tabbar/+menu",
        "root/tab_menu.rs",
        r##"format!("Layout: {}""##,
    ),
    (
        "toggle_float_pane@paneheader",
        "root.rs",
        r##".child(crate::term_menu::FLOAT_BUTTON_LABEL)"##,
    ),
    (
        "toggle_zoom@paneheader",
        "root.rs",
        r##"action_tip(&self.keymap, zoom_label, &Action::ToggleZoom)"##,
    ),
    (
        "close_pane@paneheader",
        "root.rs",
        r##"action_tip(&self.keymap, "Close pane", &Action::ClosePane)"##,
    ),
    (
        "toggle_observe_mode@paneheader",
        "root.rs",
        r##"crate::watch_only::button_label(observe)"##,
    ),
    (
        "~paneheader.options@paneheader",
        "root.rs",
        r##"chrome_tooltip("Pane options""##,
    ),
    (
        "~sidebar.headerplus@sidebar",
        "sidebar.rs",
        r##"header_btn("sb-add", "+""##,
    ),
    (
        "~sidebar.search@sidebar",
        "sidebar.rs",
        r##""sb-search-box""##,
    ),
    (
        "~sidebar.filter@sidebar",
        "sidebar.rs",
        r##"let filter_btn = {"##,
    ),
    (
        "save_layout@sidebar/layouts",
        "sidebar.rs",
        r##".child(crate::layouts_ui::SAVE_LAYOUT_LABEL)"##,
    ),
    (
        "open_layout:id=@sidebar/layouts",
        "sidebar.rs",
        r##".id("sb-layouts")"##,
    ),
    (
        "~sidebar.recent_save@sidebar/recent",
        "sidebar.rs",
        r##"small(("sb-recent-save", i), RECENT_SAVE_LABEL)"##,
    ),
    (
        "~sidebar.ssh_config_import@sidebar/sshconfig",
        "sidebar.rs",
        r##".child(SSH_CONFIG_IMPORT_LABEL)"##,
    ),
    (
        "~sidebar.empty_import_compact@sidebar/empty-compact",
        "sidebar.rs",
        r##"link("sb-empty-import", EMPTY_IMPORT_COMPACT)"##,
    ),
    (
        "~sidebar.empty_new_compact@sidebar/empty-compact",
        "sidebar.rs",
        r##"link("sb-empty-new", EMPTY_NEW_COMPACT)"##,
    ),
    (
        "quick_connect@sidebar/recent",
        "sidebar.rs",
        r##"connections made with Quick connect ({k})"##,
    ),
    (
        "toggle_quick_commands@rail",
        "root/left.rs",
        r##""Quick commands",
                &Action::ToggleQuickCommands,"##,
    ),
    (
        "~rail.server_view@rail/filestip",
        "root/left.rs",
        r##"action_tip(&self.keymap, "Server""##,
    ),
    (
        "toggle_transfers@rail/filestip",
        "root/left.rs",
        r##"action_tip(&self.keymap, "Transfer history", &Action::ToggleTransfers)"##,
    ),
    (
        "customize_toolbar@toptoolbar/menu",
        "root/toolbar.rs",
        r##"MenuItem::new("customize", "Customize top toolbar...")"##,
    ),
    (
        "toggle_toolbar@toptoolbar/menu",
        "root/toolbar.rs",
        r##"MenuItem::new("hide", "Hide top toolbar")"##,
    ),
    (
        "reconnect@banner/disconnected",
        "disconnect.rs",
        r##"Action::Reconnect => "Reconnect""##,
    ),
    (
        "cancel_keychain_wait@banner/keychain-wait",
        "root.rs",
        r##""keychain-wait-cancel",
                                "Cancel","##,
    ),
    (
        "serial_toggle_hex_view@streambar",
        "streams/view.rs",
        r##""bar-hex",
                    "Hex".into(),"##,
    ),
    (
        "serial_toggle_timestamps@streambar",
        "streams/view.rs",
        r##""bar-timestamps",
                    self.timestamp_mode.label().into(),"##,
    ),
    (
        "serial_send_hex@streambar",
        "streams/view.rs",
        r##""bar-send-hex",
                    "Send hex".into(),"##,
    ),
    (
        "serial_send_file@streambar",
        "streams/view.rs",
        r##""bar-send-file",
                    "Send raw...".into(),"##,
    ),
    (
        "~streambar.counters@streambar",
        "streams/view.rs",
        r##""bar-counters""##,
    ),
    (
        "serial_toggle_dtr@streambar",
        "streams/view.rs",
        r##"format!("DTR {}{}""##,
    ),
    (
        "serial_toggle_rts@streambar",
        "streams/view.rs",
        r##"format!("RTS {}{}""##,
    ),
    (
        "serial_send_break@streambar",
        "streams/view.rs",
        r##""bar-break", "BREAK".into()"##,
    ),
    (
        "telnet_details@streambar",
        "streams/view.rs",
        r##""bar-details",
                "Details".into(),"##,
    ),
    (
        "notice_history@streambar",
        "streams/view.rs",
        r##"format!("Notices ({})""##,
    ),
    (
        "~streambar.baud_menu@streambar",
        "streams/view.rs",
        r##"pub fn toggle_baud_menu"##,
    ),
    (
        "~streambar.dismiss_one@streambar",
        "streams/view.rs",
        r##""notice-x","##,
    ),
    (
        "show_about@settings/updates",
        "settings_ui.rs",
        r##""about-open",
                    "About NekoTerm...","##,
    ),
    (
        "report_problem@settings/updates",
        "settings_ui.rs",
        r##""report-problem-open",
                    "Report a problem...","##,
    ),
    (
        "customize_toolbar@settings/window",
        "settings_ui.rs",
        r##""Customize top toolbar...""##,
    ),
    (
        "manage_mcp_servers@settings/ai",
        "settings_ui.rs",
        r##""Manage MCP servers...""##,
    ),
    (
        "mcp_bridge_activity@status-bar",
        "status_bar.rs",
        r##""sb-mcp-bridge""##,
    ),
    (
        "sync_now@settings/updates",
        "settings_ui.rs",
        r##""Sync now...""##,
    ),
    (
        "show_shell_integration@settings/shell",
        "settings_ui.rs",
        r##""Set up shell integration...""##,
    ),
    (
        "manage_triggers@settings/terminal",
        "settings_ui.rs",
        r##"Msg::TriggersManageBtn"##,
    ),
    (
        "secrets@settings/security",
        "settings_ui.rs",
        r##""Saved passwords...""##,
    ),
    (
        "generate_ssh_key@settings/security",
        "settings_ui.rs",
        r##"Msg::GenerateSshKeyBtn"##,
    ),
    (
        "manage_known_hosts@settings/security",
        "settings_ui.rs",
        r##""Manage known hosts...""##,
    ),
    (
        "~settings.view_keys@settings/security",
        "settings_ui.rs",
        r##"Msg::ViewSshKeysBtn"##,
    ),
    (
        "~settings.themes@settings/appearance",
        "settings_ui.rs",
        r##"theme_rows: HashMap<String, FocusHandle>"##,
    ),
    (
        "~settings.font_size@settings/appearance",
        "settings_ui.rs",
        r##"move |s| s.font_size = v as f32"##,
    ),
    (
        "~settings.profiles@settings",
        "settings_ui.rs",
        r##"pf: profiles::ProfilesUi"##,
    ),
    (
        "~settings.log_folder@settings/logging",
        "settings_ui/logging.rs",
        r##"folder_summary(&l.directory"##,
    ),
    (
        "~settings.logging@settings/logging",
        "settings_ui/logging.rs",
        r##""session_log.mode""##,
    ),
    (
        "lock_vault@dialog/secrets",
        "secrets_ui.rs",
        r##"Btn::secondary("lock", "Lock now", &p)"##,
    ),
    (
        "check_for_updates@dialog/about",
        "discover_ui.rs",
        r##"Btn::secondary("about-check", "Check for updates""##,
    ),
    (
        "~importexport.ssh_config@dialog/importexport",
        "import_export.rs",
        r##"Import from ~/.ssh/config..."##,
    ),
    (
        "~fleetdiff.shell_setup@panel/fleetdiff",
        "fleet_diff_panel.rs",
        r##"Setup Shell Integration..."##,
    ),
    (
        "~ai.manage_mcp@panel/ai",
        "root.rs",
        r##"AiPanelEvent::ManageMcp =>"##,
    ),
    (
        "~files.arrange@files/bar",
        "root/left.rs",
        r##""The two lists side by side""##,
    ),
    (
        "~files.follow@files/bar",
        "root/left.rs",
        r##""Follow terminal folder""##,
    ),
    (
        "~files.goto_terminal@files/bar",
        "root/left.rs",
        r##""Go to terminal folder""##,
    ),
    (
        "stop_broadcast@broadcastbar",
        "root.rs",
        r##""broadcast-stop",
                    "Stop","##,
    ),
    (
        "switch_to_tab:index=1@tabbar/tabs",
        "ui/tabs.rs",
        r##".on_click(move |e: &ClickEvent, w, cx| {"##,
    ),
    (
        "~toolbar.widget_broadcast@toptoolbar",
        "root/toolbar.rs",
        r##"ToolbarWidgetKind::BroadcastIndicator =>"##,
    ),
    (
        "~toolbar.widget_logging@toptoolbar",
        "store/toolbar.rs",
        r##"ToolbarWidgetKind::LoggingToggle"##,
    ),
    (
        "~tmux.row@tabbar/tmux-row",
        "ui/tmux_rows.rs",
        r##"pub fn session_identity("##,
    ),
    (
        "~tmux.row_prev@tabbar/tmux-row",
        "ui/tmux_rows.rs",
        r##"pub fn session_identity("##,
    ),
    (
        "~streambar.baud_menu_down@streambar",
        "streams/view.rs",
        r##"pub fn toggle_baud_menu"##,
    ),
    (
        "~pane.divider_left@pane/divider",
        "ui/tiles.rs",
        r##"pub fn drag_divider("##,
    ),
    (
        "~pane.divider_right@pane/divider",
        "ui/tiles.rs",
        r##"pub fn drag_divider("##,
    ),
    (
        "~pane.divider_up@pane/divider",
        "ui/tiles.rs",
        r##"pub fn drag_divider("##,
    ),
    (
        "~pane.divider_down@pane/divider",
        "ui/tiles.rs",
        r##"pub fn drag_divider("##,
    ),
    ("~app-menu@tabbar", "root.rs", r##".id("app-menu")"##),
];
/// The text of a source file named in [`NEEDLES`].
pub(super) fn source(file: &str) -> Option<&'static str> {
    Some(match file {
        "disconnect.rs" => include_str!("../../disconnect.rs"),
        "discover_ui.rs" => include_str!("../../discover_ui.rs"),
        "fleet_diff_panel.rs" => include_str!("../../fleet_diff_panel.rs"),
        "import_export.rs" => include_str!("../../import_export.rs"),
        "root.rs" => include_str!("../../root.rs"),
        "root/left.rs" => include_str!("../../root/left.rs"),
        "root/tab_menu.rs" => include_str!("../../root/tab_menu.rs"),
        "root/toolbar.rs" => include_str!("../../root/toolbar.rs"),
        "secrets_ui.rs" => include_str!("../../secrets_ui.rs"),
        "settings_ui.rs" => include_str!("../../settings_ui.rs"),
        "settings_ui/logging.rs" => include_str!("../../settings_ui/logging.rs"),
        "sidebar.rs" => include_str!("../../sidebar.rs"),
        "status_bar.rs" => include_str!("../../status_bar.rs"),
        "store/toolbar.rs" => include_str!("../../../../nekoterm-store/src/toolbar.rs"),
        "streams/view.rs" => include_str!("../../streams/view.rs"),
        "ui/tiles.rs" => include_str!("../../../../nekoterm-ui/src/ui/tiles.rs"),
        "ui/tabs.rs" => include_str!("../../../../nekoterm-ui/src/ui/tabs.rs"),
        "ui/tmux_rows.rs" => include_str!("../../../../nekoterm-ui/src/ui/tmux_rows.rs"),
        _ => return None,
    })
}

/// The file of the row `<action>@<place>`; a marker when it has no entry (the needle test fails).
pub(super) fn file_of(action: &str, place: &str) -> String {
    let key = format!("{action}@{place}");
    NEEDLES
        .iter()
        .find(|(k, _, _)| *k == key)
        .map_or_else(|| "NO NEEDLE".to_string(), |(_, f, _)| (*f).to_string())
}
