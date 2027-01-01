//! Dedicated Quick Commands drawer in the left panel.
//!
//! Lists commands scoped to the active pane's bookmark ("This host") prominently alongside global
//! commands grouped by folder, with search/filter, collapsible folders, hover command previews,
//! keyboard navigation (Up/Down/Enter/Esc), click-to-run, and `+ New` / `Manage...` actions.

use crate::actions::Action;
use crate::app::{AppRequest, KeymapGlobal, with_store};
use crate::ui::display::display_text;
use crate::ui::flex::LayoutExt;
use crate::ui::list::{SCROLLBAR_GUTTER, list_thumb_overlay, sync_list_state_keys};
use crate::ui::palette::{self, Palette, hsla};
use crate::ui::scale::{R_CONTROL, T_BODY, T_CAPTION, T_SMALL};
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::tooltip::with_tooltip;
use crate::ui::widgets::{Btn, focus_ring_edge};
use gpui::{
    AnyElement, AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement, IntoElement, KeyDownEvent, ListAlignment, ListState, ParentElement, Render,
    StatefulInteractiveElement, Styled, Subscription, Window, div, list, px,
};
use nekoterm_store::QuickCommand;
use nekoterm_store::quick_commands::parse_placeholders;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

/// One visual row in the Quick Commands drawer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DrawerRow {
    Section {
        key: String,
        title: String,
        count: usize,
        collapsed: bool,
        is_host: bool,
    },
    Item {
        cmd: QuickCommand,
        is_host: bool,
        vars: usize,
        scope_note: Option<String>,
    },
}

fn matches_query(cmd: &QuickCommand, bookmark_title: &str, terms: &[&str]) -> bool {
    if terms.is_empty() {
        return true;
    }
    let hay = format!(
        "{}\n{}\n{}\n{}\n{}",
        cmd.name, cmd.folder, cmd.description, cmd.text, bookmark_title
    )
    .to_lowercase();
    terms.iter().all(|t| hay.contains(t))
}

/// Build the ordered list of section headers and command items for the drawer.
pub fn build_drawer_rows(
    commands: &[QuickCommand],
    active_bookmark_id: Option<&str>,
    active_bookmark_title: Option<&str>,
    bookmark_titles: &HashMap<String, String>,
    query: &str,
    collapsed: &HashSet<String>,
) -> Vec<DrawerRow> {
    let q = query.trim().to_lowercase();
    let terms: Vec<&str> = q.split_whitespace().collect();
    let searching = !terms.is_empty();

    let mut host_cmds: Vec<&QuickCommand> = Vec::new();
    let mut unfoldered_global: Vec<&QuickCommand> = Vec::new();
    let mut foldered_global: BTreeMap<String, Vec<&QuickCommand>> = BTreeMap::new();
    let mut other_scoped: Vec<&QuickCommand> = Vec::new();

    for cmd in commands {
        let bm_title = cmd
            .bookmark_id
            .as_deref()
            .and_then(|id| bookmark_titles.get(id))
            .map(String::as_str)
            .unwrap_or("");
        if !matches_query(cmd, bm_title, &terms) {
            continue;
        }
        match cmd.bookmark_id.as_deref() {
            Some(bid) if active_bookmark_id == Some(bid) => host_cmds.push(cmd),
            Some(_) => {
                if searching {
                    other_scoped.push(cmd);
                }
            }
            None => {
                if cmd.folder.trim().is_empty() {
                    unfoldered_global.push(cmd);
                } else {
                    foldered_global
                        .entry(cmd.folder.trim().to_string())
                        .or_default()
                        .push(cmd);
                }
            }
        }
    }

    let mut out = Vec::new();
    let is_collapsed = |key: &str| !searching && collapsed.contains(key);

    if !host_cmds.is_empty() {
        let key = "__host__".to_string();
        let live_title = active_bookmark_id
            .and_then(|id| bookmark_titles.get(id))
            .map(String::as_str)
            .filter(|t| !t.trim().is_empty())
            .or_else(|| active_bookmark_title.filter(|t| !t.trim().is_empty()));
        let host_label = live_title
            .map(|t| format!("This host: {}", display_text(t, 24)))
            .unwrap_or_else(|| "This host".to_string());
        let col = is_collapsed(&key);
        out.push(DrawerRow::Section {
            key,
            title: host_label,
            count: host_cmds.len(),
            collapsed: col,
            is_host: true,
        });
        if !col {
            for cmd in host_cmds {
                let vars = parse_placeholders(&cmd.text).len();
                let scope_note =
                    (!cmd.folder.trim().is_empty()).then(|| display_text(cmd.folder.trim(), 20));
                out.push(DrawerRow::Item {
                    cmd: cmd.clone(),
                    is_host: true,
                    vars,
                    scope_note,
                });
            }
        }
    }

    let show_general_header =
        !unfoldered_global.is_empty() && (!foldered_global.is_empty() || !out.is_empty());
    if !unfoldered_global.is_empty() {
        let col = if show_general_header {
            let key = "__general__".to_string();
            let c = is_collapsed(&key);
            out.push(DrawerRow::Section {
                key,
                title: "Global".to_string(),
                count: unfoldered_global.len(),
                collapsed: c,
                is_host: false,
            });
            c
        } else {
            false
        };
        if !col {
            for cmd in unfoldered_global {
                let vars = parse_placeholders(&cmd.text).len();
                out.push(DrawerRow::Item {
                    cmd: cmd.clone(),
                    is_host: false,
                    vars,
                    scope_note: None,
                });
            }
        }
    }

    for (folder, cmds) in foldered_global {
        let key = format!("folder:{folder}");
        let col = is_collapsed(&key);
        out.push(DrawerRow::Section {
            key,
            title: display_text(&folder, 36),
            count: cmds.len(),
            collapsed: col,
            is_host: false,
        });
        if !col {
            for cmd in cmds {
                let vars = parse_placeholders(&cmd.text).len();
                out.push(DrawerRow::Item {
                    cmd: cmd.clone(),
                    is_host: false,
                    vars,
                    scope_note: None,
                });
            }
        }
    }

    if !other_scoped.is_empty() {
        let key = "__other_hosts__".to_string();
        let col = is_collapsed(&key);
        out.push(DrawerRow::Section {
            key,
            title: "Other bookmarks".to_string(),
            count: other_scoped.len(),
            collapsed: col,
            is_host: false,
        });
        if !col {
            for cmd in other_scoped {
                let vars = parse_placeholders(&cmd.text).len();
                let scope_note = cmd.bookmark_id.as_deref().map(|bid| {
                    bookmark_titles
                        .get(bid)
                        .map(|t| display_text(t, 24))
                        .unwrap_or_else(|| "Missing bookmark".to_string())
                });
                out.push(DrawerRow::Item {
                    cmd: cmd.clone(),
                    is_host: false,
                    vars,
                    scope_note,
                });
            }
        }
    }

    out
}

/// Sanitized hover preview text for a quick command row.
pub fn hover_preview(cmd: &QuickCommand, shortcut: Option<&str>) -> String {
    let preview_line = display_text(&cmd.text, 160);
    let mut parts = vec![preview_line];
    if cmd.enter {
        parts.push("Presses Enter".to_string());
    }
    if !cmd.description.trim().is_empty() {
        parts.push(display_text(&cmd.description, 100));
    }
    if let Some(s) = shortcut {
        parts.push(format!("Shortcut: {s}"));
    }
    parts.join("\n")
}

pub struct QuickDrawer {
    commands: Vec<QuickCommand>,
    bookmark_titles: HashMap<String, String>,
    active_bookmark_id: Option<String>,
    active_bookmark_title: Option<String>,
    search: Entity<TextField>,
    collapsed: HashSet<String>,
    selected_id: Option<String>,
    cached_rows: Arc<Vec<DrawerRow>>,
    cached_query: String,
    focus: FocusHandle,
    list_state: ListState,
    reload_checks: crate::bg_image::Latest,
    _sub: Subscription,
}

impl EventEmitter<AppRequest> for QuickDrawer {}

impl Focusable for QuickDrawer {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.search.read(_cx).focus_handle(_cx)
    }
}

impl QuickDrawer {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> QuickDrawer {
        let search = cx.new(|cx| {
            TextField::new("quick-drawer-search", cx).placeholder("Filter quick commands...")
        });
        let sub = cx.subscribe_in(
            &search,
            window,
            |this, f, ev: &FieldEvent, _window, cx| match ev {
                FieldEvent::Changed => {
                    this.ensure_valid_selection(cx);
                    cx.notify();
                }
                FieldEvent::Submit => this.run_selected(cx),
                FieldEvent::Cancel => {
                    if !f.read(cx).text().is_empty() {
                        f.update(cx, |tf, cx| tf.clear(cx));
                        this.ensure_valid_selection(cx);
                        cx.notify();
                    }
                }
            },
        );
        let mut d = QuickDrawer {
            commands: Vec::new(),
            bookmark_titles: HashMap::new(),
            active_bookmark_id: None,
            active_bookmark_title: None,
            search,
            collapsed: HashSet::new(),
            selected_id: None,
            cached_rows: Arc::new(Vec::new()),
            cached_query: String::new(),
            focus: cx.focus_handle(),
            list_state: ListState::new(0, ListAlignment::Top, px(200.0)),
            reload_checks: Default::default(),
            _sub: sub,
        };
        d.reload(cx);
        d
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let tok = self.reload_checks.next();
        with_store(
            cx,
            |svc| {
                let cmds = svc.store().list_quick_commands().ok()?;
                let bms: HashMap<String, String> = svc
                    .store()
                    .list_summaries()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|b| (b.id, b.title))
                    .collect();
                Some((cmds, bms))
            },
            move |this, r, cx| {
                if !this.reload_checks.is_current(tok) {
                    return;
                }
                if let Some(Some((cmds, bms))) = r {
                    this.commands = cmds;
                    this.bookmark_titles = bms;
                    this.ensure_valid_selection(cx);
                    cx.notify();
                }
            },
        );
    }

    pub fn matches_active_bookmark(&self, id: Option<&str>, title: Option<&str>) -> bool {
        self.active_bookmark_id.as_deref() == id && self.active_bookmark_title.as_deref() == title
    }

    pub fn set_active_bookmark(
        &mut self,
        id: Option<String>,
        title: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.active_bookmark_id == id && self.active_bookmark_title == title {
            return;
        }
        self.active_bookmark_id = id;
        self.active_bookmark_title = title;
        self.ensure_valid_selection(cx);
        cx.notify();
    }

    pub fn owns_handle(&self, h: &FocusHandle, window: &Window, cx: &gpui::App) -> bool {
        let search = self.search.read(cx).focus_handle(cx);
        *h == search
            || *h == self.focus
            || self.focus.contains(h, window)
            || search.contains(h, window)
    }

    pub fn has_focus(&self, window: &Window, cx: &gpui::App) -> bool {
        self.focus.contains_focused(window, cx)
            || self
                .search
                .read(cx)
                .focus_handle(cx)
                .contains_focused(window, cx)
    }

    pub fn search_empty(&self, cx: &gpui::App) -> bool {
        self.search.read(cx).text().is_empty()
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn search_field(&self) -> &Entity<TextField> {
        &self.search
    }

    fn rebuild_rows(&mut self, cx: &gpui::App) {
        let query = self.search.read(cx).text();
        let query_changed = self.cached_query != query;
        let rows = build_drawer_rows(
            &self.commands,
            self.active_bookmark_id.as_deref(),
            self.active_bookmark_title.as_deref(),
            &self.bookmark_titles,
            query,
            &self.collapsed,
        );
        self.cached_query = query.to_string();
        if query_changed {
            self.list_state.reset(rows.len());
        } else {
            sync_list_state_keys(&self.list_state, &self.cached_rows, &rows);
        }
        self.cached_rows = Arc::new(rows);
    }

    fn visible_command_ids(&self) -> Vec<String> {
        self.cached_rows
            .iter()
            .filter_map(|r| match r {
                DrawerRow::Item { cmd, .. } => Some(cmd.id.clone()),
                DrawerRow::Section { .. } => None,
            })
            .collect()
    }

    fn ensure_valid_selection(&mut self, cx: &gpui::App) {
        self.rebuild_rows(cx);
        let ids = self.visible_command_ids();
        if let Some(ref cur) = self.selected_id
            && ids.iter().any(|id| id == cur)
        {
            return;
        }
        self.selected_id = ids.into_iter().next();
    }

    fn step_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.cached_query != self.search.read(cx).text() {
            self.rebuild_rows(cx);
        }
        let ids = self.visible_command_ids();
        if ids.is_empty() {
            self.selected_id = None;
            return;
        }
        let i = self
            .selected_id
            .as_deref()
            .and_then(|cur| ids.iter().position(|x| x == cur))
            .unwrap_or(0) as isize;
        let next = (i + delta).clamp(0, ids.len() as isize - 1) as usize;
        let next_id = ids[next].clone();
        if let Some(row_ix) = self
            .cached_rows
            .iter()
            .position(|r| matches!(r, DrawerRow::Item { cmd, .. } if cmd.id == next_id))
        {
            self.list_state.scroll_to_reveal_item(row_ix);
        }
        self.selected_id = Some(next_id);
        cx.notify();
    }

    fn run_selected(&mut self, cx: &mut Context<Self>) {
        if self.cached_query != self.search.read(cx).text() {
            self.rebuild_rows(cx);
        }
        let ids = self.visible_command_ids();
        let target = self
            .selected_id
            .as_deref()
            .filter(|cur| ids.iter().any(|id| id == cur))
            .map(str::to_string)
            .or_else(|| ids.into_iter().next());
        if let Some(id) = target {
            cx.emit(AppRequest::Run(Action::RunQuickCommand { id }));
        }
    }

    fn toggle_section(&mut self, key: &str, cx: &mut Context<Self>) {
        if !self.collapsed.remove(key) {
            self.collapsed.insert(key.to_string());
        }
        self.ensure_valid_selection(cx);
        cx.notify();
    }

    fn on_key_down(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let m = ev.keystroke.modifiers;
        if m.control || m.alt || m.platform {
            return;
        }
        if ev.keystroke.key == "tab" {
            crate::ui::focus::move_focus(window, cx, !m.shift);
            cx.stop_propagation();
            return;
        }
        if m.shift {
            return;
        }
        let search_focused = self.search.read(cx).focus_handle(cx).is_focused(window);
        let on_search_or_root = search_focused || self.focus.is_focused(window);
        match ev.keystroke.key.as_str() {
            "up" if on_search_or_root => {
                self.step_selection(-1, cx);
                cx.stop_propagation();
            }
            "down" if on_search_or_root => {
                self.step_selection(1, cx);
                cx.stop_propagation();
            }
            "enter" if on_search_or_root => {
                self.run_selected(cx);
                cx.stop_propagation();
            }
            "escape" if !self.search_empty(cx) => {
                self.search.update(cx, |tf, cx| {
                    tf.clear(cx);
                    tf.focus(window);
                });
                self.ensure_valid_selection(cx);
                cx.stop_propagation();
                cx.notify();
            }
            _ => {}
        }
    }
    fn render_drawer_row(
        row: &DrawerRow,
        selected_id: Option<&str>,
        p: Palette,
        me: &Entity<Self>,
        cx: &gpui::App,
    ) -> AnyElement {
        let el = match row {
            DrawerRow::Section {
                key,
                title,
                count,
                collapsed,
                is_host,
            } => {
                let arrow = if *collapsed { "\u{25b8}" } else { "\u{25be}" };
                let key_click = key.clone();
                let hover = p.hover;
                let me_click = me.clone();
                div()
                    .id(gpui::ElementId::Name(format!("qd-sec-{key}").into()))
                    .hbox_center()
                    .gap(px(5.0))
                    .px(px(6.0))
                    .py(px(4.0))
                    .mt(px(4.0))
                    .rounded(px(R_CONTROL))
                    .cursor_pointer()
                    .hover(move |s| s.bg(hsla(hover)))
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(if *is_host { p.accent_fg } else { p.text_dim }))
                    .on_click(move |_e, _w, cx| {
                        me_click.update(cx, |this, cx| this.toggle_section(&key_click, cx));
                    })
                    .child(div().flex_none().child(arrow))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .overflow_hidden()
                            .child(title.clone()),
                    )
                    .child(div().flex_none().child(format!("{count}")))
                    .into_any_element()
            }
            DrawerRow::Item {
                cmd,
                is_host,
                vars,
                scope_note,
            } => {
                let id = cmd.id.clone();
                let sel = selected_id == Some(cmd.id.as_str());
                let shortcut = cx
                    .try_global::<KeymapGlobal>()
                    .and_then(|k| k.0.label(&Action::RunQuickCommand { id: cmd.id.clone() }));
                let tip = hover_preview(cmd, shortcut.as_deref());
                let hover = p.hover;
                let me_click = me.clone();

                let mut top = div().hbox_center().gap(px(4.0)).child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_size(px(T_BODY))
                        .child(display_text(&cmd.name, 42)),
                );
                if *vars > 0 {
                    top = top.child(
                        div()
                            .flex_none()
                            .px(px(4.0))
                            .rounded(px(R_CONTROL))
                            .bg(hsla(p.raised))
                            .border_1()
                            .border_color(hsla(p.border))
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(if sel { p.selected_text } else { p.accent_fg }))
                            .child(format!("{vars}v")),
                    );
                }
                if let Some(sc) = &shortcut {
                    top = top.child(
                        div()
                            .flex_none()
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(if sel { p.selected_text } else { p.text_dim }))
                            .child(sc.clone()),
                    );
                }

                let mut meta_parts: Vec<String> = Vec::new();
                if let Some(note) = scope_note {
                    meta_parts.push(note.clone());
                }
                if !cmd.description.trim().is_empty() {
                    meta_parts.push(display_text(&cmd.description, 44));
                } else {
                    meta_parts.push(display_text(&cmd.text, 44));
                }

                let row_el = div()
                    .id(gpui::ElementId::Name(format!("qd-item-{}", cmd.id).into()))
                    .vbox()
                    .px(px(8.0))
                    .py(px(4.0))
                    .rounded(px(R_CONTROL))
                    .border_1()
                    .border_color(if *is_host && !sel {
                        hsla(p.border)
                    } else {
                        p.chrome_inner(p.panel)
                    })
                    .bg(if sel {
                        hsla(p.selected)
                    } else {
                        p.chrome_inner(p.panel)
                    })
                    .text_color(hsla(if sel { p.selected_text } else { p.text }))
                    .cursor_pointer()
                    .hover(move |s| if sel { s } else { s.bg(hsla(hover)) })
                    .on_click(move |_e, _w, cx| {
                        let run_id = id.clone();
                        me_click.update(cx, |this, cx| {
                            this.selected_id = Some(run_id.clone());
                            cx.emit(AppRequest::Run(Action::RunQuickCommand { id: run_id }));
                        });
                    })
                    .child(top)
                    .child(
                        div()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(if sel { p.selected_text } else { p.text_dim }))
                            .child(meta_parts.join(" · ")),
                    );

                let row_with_tip = with_tooltip(row_el, tip, p);
                focus_ring_edge(row_with_tip, &p).into_any_element()
            }
        };

        div()
            .w_full()
            .pl(px(6.0))
            .pr(px(SCROLLBAR_GUTTER + 2.0))
            .pb(px(2.0))
            .child(el)
            .into_any_element()
    }
}

impl Render for QuickDrawer {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        self.search.update(cx, |f, _| f.set_palette(p));
        if self.cached_query != self.search.read(cx).text() {
            self.rebuild_rows(cx);
        }
        let rows = Arc::clone(&self.cached_rows);
        let query = self.cached_query.trim().to_string();

        // Two rows: the title, then the buttons. In the default panel width one row cut
        // "Manage..." at the edge and put the title against "+ New".
        let header = div()
            .vbox()
            .gap(px(4.0))
            .px(px(8.0))
            .pt(px(6.0))
            .pb(px(4.0))
            .child(
                div()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text_dim))
                    .child("Quick commands"),
            )
            .child(
                div()
                    .hbox()
                    .gap(px(4.0))
                    .child(
                        Btn::secondary("quick-drawer-new", "+ New", &p).on(cx.listener(
                            |_this, _e, _w, cx| {
                                cx.emit(AppRequest::OpenQuickCommands { create: true });
                            },
                        )),
                    )
                    .child(
                        Btn::ghost("quick-drawer-manage", "Manage...", &p).on(cx.listener(
                            |_this, _e, _w, cx| {
                                cx.emit(AppRequest::OpenQuickCommands { create: false });
                            },
                        )),
                    ),
            );

        let search_box = div().px(px(8.0)).pb(px(6.0)).child(self.search.clone());

        let list_area = if rows.is_empty() {
            let empty_msg = if self.commands.is_empty() {
                "No quick commands yet. Click + New to create one."
            } else if !query.is_empty() {
                "No matching quick commands."
            } else {
                "No global or host commands here. Type to search all, or click + New."
            };
            div()
                .id("quick-drawer-list")
                .flex_1()
                .min_h(px(0.0))
                .vbox()
                .px(px(6.0))
                .pb(px(8.0))
                .child(
                    div()
                        .px(px(6.0))
                        .py(px(10.0))
                        .text_size(px(T_SMALL))
                        .text_color(hsla(p.text_dim))
                        .child(empty_msg),
                )
        } else {
            let me = cx.entity();
            let selected_id = self.selected_id.clone();
            let rows_for_list = Arc::clone(&rows);
            let list_el = list(
                self.list_state.clone(),
                move |ix, _w, cx| match rows_for_list.get(ix) {
                    Some(row) => {
                        QuickDrawer::render_drawer_row(row, selected_id.as_deref(), p, &me, cx)
                    }
                    None => div().into_any_element(),
                },
            )
            .size_full()
            .pb(px(8.0));
            div()
                .id("quick-drawer-list")
                .relative()
                .flex_1()
                .min_h(px(0.0))
                .w_full()
                .child(list_el)
                .child(list_thumb_overlay(self.list_state.clone(), p))
        };

        div()
            .id("quick-drawer")
            .track_focus(&self.focus)
            .size_full()
            .vbox()
            .overflow_hidden()
            .on_key_down(cx.listener(Self::on_key_down))
            .child(header)
            .child(search_box)
            .child(list_area)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(id: &str, name: &str, folder: &str, text: &str, bm: Option<&str>) -> QuickCommand {
        QuickCommand {
            id: id.into(),
            name: name.into(),
            text: text.into(),
            enter: true,
            description: String::new(),
            folder: folder.into(),
            bookmark_id: bm.map(str::to_string),
            sort_order: 0,
            reviewed: true,
        }
    }

    #[test]
    fn drawer_groups_host_commands_first_and_folders_after() {
        let list = vec![
            cmd("g1", "whoami", "", "whoami", None),
            cmd("f1", "tail", "Logs", "tail -f /var/log/syslog", None),
            cmd("h1", "deploy", "Ops", "deploy {{tag=latest}}", Some("bm-1")),
            cmd("other", "staging", "Ops", "echo stg", Some("bm-2")),
        ];
        let mut bms = HashMap::new();
        bms.insert("bm-1".into(), "Prod".into());
        bms.insert("bm-2".into(), "Staging".into());

        let rows = build_drawer_rows(&list, Some("bm-1"), Some("Prod"), &bms, "", &HashSet::new());
        // Should show This host (h1), Global (g1), Logs (f1) — NOT bm-2 when unfiltered.
        let ids: Vec<String> = rows
            .iter()
            .filter_map(|r| match r {
                DrawerRow::Item { cmd, .. } => Some(cmd.id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(ids, vec!["h1", "g1", "f1"]);
        assert!(matches!(
            &rows[0],
            DrawerRow::Section { is_host: true, title, count: 1, .. } if title.contains("Prod")
        ));

        // Collapsing Logs hides f1.
        let mut col = HashSet::new();
        col.insert("folder:Logs".into());
        let rows_col = build_drawer_rows(&list, Some("bm-1"), Some("Prod"), &bms, "", &col);
        assert!(
            !rows_col
                .iter()
                .any(|r| matches!(r, DrawerRow::Item { cmd, .. } if cmd.id == "f1"))
        );

        // Searching expands collapsed folders and finds matching commands across all scopes.
        let rows_search = build_drawer_rows(&list, Some("bm-1"), Some("Prod"), &bms, "stg", &col);
        assert!(
            rows_search
                .iter()
                .any(|r| matches!(r, DrawerRow::Item { cmd, .. } if cmd.id == "other"))
        );
    }

    #[test]
    fn hover_preview_sanitizes_control_chars_and_shows_metadata() {
        let mut c = cmd("1", "n", "", "echo ok\u{202e}evil", None);
        c.description = "check status".into();
        let tip = hover_preview(&c, Some("Alt+1"));
        assert!(!tip.contains('\u{202e}'));
        assert!(tip.contains("Presses Enter"));
        assert!(tip.contains("check status"));
        assert!(tip.contains("Shortcut: Alt+1"));
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn drawer_keyboard_navigation_runs_selected_and_clears_search_on_esc(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::app::{AppRequest, Services};
        use nekoterm_store::{QuickCommandInput, Store};

        struct Host {
            drawer: Entity<QuickDrawer>,
        }
        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child(self.drawer.clone())
            }
        }

        let store = Store::open_in_memory().unwrap();
        let q1 = store
            .create_quick_command(&QuickCommandInput {
                name: "First".into(),
                text: "echo 1".into(),
                ..Default::default()
            })
            .unwrap();
        let q2 = store
            .create_quick_command(&QuickCommandInput {
                name: "Second".into(),
                text: "echo 2".into(),
                folder: "Ops".into(),
                ..Default::default()
            })
            .unwrap();

        let ran: std::rc::Rc<std::cell::RefCell<Vec<Action>>> = Default::default();
        let ran_clone = ran.clone();

        let (host, cx): (Entity<Host>, &mut gpui::VisualTestContext) =
            cx.add_window_view(|window, cx| {
                cx.set_global(crate::ui::palette::Palette::from_theme(
                    &nekoterm_store::theme::builtin_themes()[0],
                ));
                cx.set_global(Services::new(store));
                let drawer = cx.new(|cx| QuickDrawer::new(window, cx));
                cx.subscribe(&drawer, move |_, _d, req: &AppRequest, _cx| {
                    if let AppRequest::Run(a) = req {
                        ran_clone.borrow_mut().push(a.clone());
                    }
                })
                .detach();
                Host { drawer }
            });
        cx.run_until_parked();
        let drawer = host.read_with(cx, |h, _| h.drawer.clone());

        // Populate directly and test selection + keyboard navigation.
        drawer.update(cx, |d, cx| {
            d.commands = vec![q1.clone(), q2.clone()];
            d.ensure_valid_selection(cx);
            assert_eq!(d.selected_id.as_deref(), Some(q1.id.as_str()));
            d.step_selection(1, cx);
            assert_eq!(d.selected_id.as_deref(), Some(q2.id.as_str()));
            d.run_selected(cx);
        });
        cx.run_until_parked();
        assert_eq!(
            *ran.borrow(),
            vec![Action::RunQuickCommand { id: q2.id.clone() }]
        );
    }

    #[test]
    fn drawer_this_host_prefers_live_bookmark_title_over_stale_fallback() {
        let list = vec![cmd("h1", "deploy", "", "deploy", Some("bm-1"))];
        let mut bms = HashMap::new();
        bms.insert("bm-1".into(), "Prod Live".into());
        let rows = build_drawer_rows(
            &list,
            Some("bm-1"),
            Some("Stale Label"),
            &bms,
            "",
            &HashSet::new(),
        );
        assert!(matches!(
            &rows[0],
            DrawerRow::Section { is_host: true, title, .. } if title == "This host: Prod Live"
        ));
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn enter_on_header_button_activates_button_without_running_command_and_esc_clears_search(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::app::{AppRequest, Services};
        use nekoterm_store::{QuickCommandInput, Store};

        struct Host {
            drawer: Entity<QuickDrawer>,
        }
        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child(self.drawer.clone())
            }
        }

        let store = Store::open_in_memory().unwrap();
        let q1 = store
            .create_quick_command(&QuickCommandInput {
                name: "First".into(),
                text: "echo 1".into(),
                ..Default::default()
            })
            .unwrap();

        let ran: std::rc::Rc<std::cell::RefCell<Vec<Action>>> = Default::default();
        let opened: std::rc::Rc<std::cell::RefCell<Vec<bool>>> = Default::default();
        let ran_clone = ran.clone();
        let opened_clone = opened.clone();

        let (host, cx): (Entity<Host>, &mut gpui::VisualTestContext) =
            cx.add_window_view(|window, cx| {
                cx.set_global(crate::ui::palette::Palette::from_theme(
                    &nekoterm_store::theme::builtin_themes()[0],
                ));
                cx.set_global(Services::new(store));
                let drawer = cx.new(|cx| QuickDrawer::new(window, cx));
                cx.subscribe(&drawer, move |_, _d, req: &AppRequest, _cx| match req {
                    AppRequest::Run(a) => ran_clone.borrow_mut().push(a.clone()),
                    AppRequest::OpenQuickCommands { create } => {
                        opened_clone.borrow_mut().push(*create);
                    }
                    _ => {}
                })
                .detach();
                Host { drawer }
            });
        cx.simulate_resize(gpui::size(px(320.0), px(480.0)));
        cx.run_until_parked();
        let drawer = host.read_with(cx, |h, _| h.drawer.clone());

        drawer.update(cx, |d, cx| {
            d.commands = vec![q1.clone()];
            d.ensure_valid_selection(cx);
            d.search.update(cx, |tf, cx| tf.set_text("First", cx));
        });
        cx.run_until_parked();

        // Shift+Down while search is focused must not change selection.
        cx.update(|window, cx| {
            let fh = drawer.read(cx).search.read(cx).focus_handle(cx);
            window.focus(&fh);
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("shift-down");
        cx.run_until_parked();
        drawer.read_with(cx, |d, _| {
            assert_eq!(d.selected_id.as_deref(), Some(q1.id.as_str()));
        });

        let press_enter = |cx: &mut gpui::VisualTestContext| {
            cx.simulate_keystrokes("enter");
            cx.simulate_event(gpui::KeyUpEvent {
                keystroke: gpui::Keystroke::parse("enter").unwrap(),
            });
            cx.run_until_parked();
        };

        // Move focus to `+ New` button via Tab, then press Enter -> opens New, does NOT run q1.
        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        cx.update(|window, cx| {
            let d = drawer.read(cx);
            assert!(!d.search.read(cx).focus_handle(cx).is_focused(window));
            assert!(d.has_focus(window, cx));
        });
        press_enter(cx);
        assert_eq!(*opened.borrow(), vec![true]);
        assert!(ran.borrow().is_empty(), "Enter on + New must not run q1");

        // Move focus to `Manage...` button via Tab, then press Enter -> opens Manage, does NOT run q1.
        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        press_enter(cx);
        assert_eq!(*opened.borrow(), vec![true, false]);
        assert!(ran.borrow().is_empty(), "Enter on Manage must not run q1");

        // Pressing Esc while focus is on `Manage...` (not search) and search is non-empty clears
        // search and refocuses search.
        drawer.read_with(cx, |d, cx| assert!(!d.search_empty(cx)));
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        cx.update(|window, cx| {
            let d = drawer.read(cx);
            assert!(
                d.search_empty(cx),
                "Esc must clear search from header button"
            );
            assert!(d.search.read(cx).focus_handle(cx).is_focused(window));
        });
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn drawer_caches_rows_across_selection_and_syncs_list_state(cx: &mut gpui::TestAppContext) {
        use crate::app::Services;
        use nekoterm_store::{QuickCommandInput, Store};

        let store = Store::open_in_memory().unwrap();
        let q1 = store
            .create_quick_command(&QuickCommandInput {
                name: "First".into(),
                text: "echo 1".into(),
                ..Default::default()
            })
            .unwrap();
        let q2 = store
            .create_quick_command(&QuickCommandInput {
                name: "Second".into(),
                text: "echo 2".into(),
                folder: "Ops".into(),
                ..Default::default()
            })
            .unwrap();

        let (drawer, cx): (Entity<QuickDrawer>, &mut gpui::VisualTestContext) =
            cx.add_window_view(|window, cx| {
                cx.set_global(crate::ui::palette::Palette::from_theme(
                    &nekoterm_store::theme::builtin_themes()[0],
                ));
                cx.set_global(Services::new(store));
                QuickDrawer::new(window, cx)
            });
        cx.run_until_parked();

        drawer.update(cx, |d, cx| {
            d.commands = vec![q1.clone(), q2.clone()];
            d.ensure_valid_selection(cx);
            let before = Arc::clone(&d.cached_rows);
            assert_eq!(d.list_state.item_count(), before.len());
            assert_eq!(before.len(), 4); // Global header + q1 + Ops header + q2

            // Stepping selection reuses the cached DrawerRow Vec without rebuilding.
            d.step_selection(1, cx);
            assert!(Arc::ptr_eq(&before, &d.cached_rows));
            assert_eq!(d.list_state.item_count(), d.cached_rows.len());

            // Collapsing a folder invalidates cache and shrinks ListState in lockstep.
            d.toggle_section("folder:Ops", cx);
            assert!(!Arc::ptr_eq(&before, &d.cached_rows));
            assert_eq!(d.cached_rows.len(), 3);
            assert_eq!(d.list_state.item_count(), 3);
        });
    }
}
