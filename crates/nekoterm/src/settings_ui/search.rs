//! Search, the "changed" marker with per-setting reset, and "revert since opened" for the
//! Settings dialog (`docs/ui-design.md`, section 3, principles 4 and 5). A child of the dialog
//! so it shares its `queue`/write plumbing.
//!
//! The changed dot, "Reset to default" and revert compare against the dialog's own copy of the
//! settings and the snapshot taken when it opened, so a change made elsewhere while Settings is
//! open is not reflected. Keyboard shortcuts and the secrets storage choice are not reverted.
//!
//! Keyboard: the search field is focused when Settings opens, shows a magnifier and a "Ctrl+F"
//! hint, and Ctrl+F focuses it from anywhere in the dialog. A printable key typed while the
//! dialog has the keyboard but no text field does (a section button, a checkbox) goes to the
//! search field. Up/Down move the selection in the results, Enter opens the selected one, Esc
//! clears the search and, with nothing to clear, closes the dialog. Focus only moves inside the
//! dialog, in direct response to the user's keys (the rule in `ui/focus.rs`).
//!
//! Limit: the redirect works from the key event's text (`key_char`). Input that arrives with no
//! key event (Unicode injection, an IME commit) goes to the focused element's text input, so while
//! a section button or checkbox has the keyboard it is dropped rather than redirected.

use super::{SettingsDialog, Write};
use crate::app::{AppRequest, SettingsSection};
use crate::ui::flex::LayoutExt;
use crate::ui::palette::{Palette, hsla};
use crate::ui::scale::{R_CONTROL, T_BODY, T_CAPTION};
use crate::ui::scroll::ensure_visible;
use crate::ui::toast::ToastLevel;
use crate::ui::widgets::{Btn, focus_ring, message, section_title};
use gpui::{
    AnyElement, App, Context, Div, ElementId, Focusable, InteractiveElement, IntoElement,
    MouseButton, ParentElement, PathBuilder, SharedString, StatefulInteractiveElement, Styled,
    Window, canvas, div, point, px,
};
use nekoterm_store::settings::AppSettings;
use nekoterm_store::settings_registry::{self as registry, Page, SettingInfo};
use std::sync::Arc;
use std::time::Duration;

/// How long a row stays highlighted after it was opened from the search results.
const HIGHLIGHT: Duration = Duration::from_millis(1800);

/// Room the search field leaves for the magnifier on its left and the "Ctrl+F" hint on its right.
pub const ICON_ROOM: f32 = 28.0;
pub const HINT_ROOM: f32 = 52.0;

/// Is this the keystroke that jumps to the search field (Ctrl+F, or Cmd+F on macOS)?
pub fn is_find_chord(key: &str, ctrl: bool, alt: bool, shift: bool, platform: bool) -> bool {
    if key != "f" || alt || shift {
        return false;
    }
    if cfg!(target_os = "macos") {
        ctrl ^ platform
    } else {
        ctrl && !platform
    }
}

/// A search result that is not a registry setting: a row or page of Settings that has its own
/// controls (the Profiles page).
pub struct PageHit {
    /// What the row is highlighted by; not a registry key.
    pub key: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub keywords: &'static [&'static str],
    pub section: SettingsSection,
}

pub const PAGE_HITS: &[PageHit] = &[
    PageHit {
        key: "profiles",
        title: "Profiles",
        description: "Named sets of terminal settings that bookmarks can use",
        keywords: &["profile", "named", "preset"],
        section: SettingsSection::Profiles,
    },
    PageHit {
        key: "profiles.manage",
        title: "Create, rename, duplicate or delete a profile",
        description: "The list of profiles, and their order",
        keywords: &[
            "profile",
            "new profile",
            "delete profile",
            "reorder",
            "copy",
        ],
        section: SettingsSection::Profiles,
    },
    PageHit {
        key: "profiles.default",
        title: "Default profile",
        description: "The profile local tabs and bookmarks that name none use",
        keywords: &["profile", "new tab", "local"],
        section: SettingsSection::Profiles,
    },
    PageHit {
        key: "profiles.values",
        title: "Profile settings",
        description: "Theme, font, cursor, scrollback and copy on select, set for one profile or taken from Settings",
        keywords: &[
            "profile",
            "inherit",
            "inherited",
            "override",
            "global",
            "theme",
            "font",
            "cursor",
            "scrollback",
            "copy on select",
            "use global value",
        ],
        section: SettingsSection::Profiles,
    },
    PageHit {
        key: "password_managers",
        title: "Password managers",
        description: "Take passwords from 1Password, Bitwarden, KeePassXC, HashiCorp Vault or pass",
        keywords: &[
            "1password",
            "bitwarden",
            "keepassxc",
            "keepass",
            "hashicorp",
            "vault token",
            "secrets",
        ],
        section: SettingsSection::Secrets,
    },
    PageHit {
        key: "quick_commands",
        title: "Quick commands",
        description: "Saved text commands and snippets sent to the active terminal",
        keywords: &[
            "quick command",
            "snippet",
            "macro",
            "command",
            "text",
            "paste",
        ],
        section: SettingsSection::QuickCommands,
    },
];

/// One search result.
#[derive(Clone, Copy)]
pub enum Hit {
    Setting(&'static SettingInfo),
    Page(&'static PageHit),
}

impl Hit {
    pub fn key(&self) -> &'static str {
        match self {
            Hit::Setting(i) => i.key,
            Hit::Page(h) => h.key,
        }
    }
}

/// Page hits that match every word of `query` (title, keywords or description, case-insensitive).
pub fn page_hits(query: &str) -> Vec<&'static PageHit> {
    // A plural matches its singular ("profiles" finds "Default profile").
    let tokens: Vec<String> = query
        .split_whitespace()
        .map(|t| {
            let t = t.to_lowercase();
            match t.strip_suffix('s') {
                Some(s) if s.chars().count() >= 4 => s.to_string(),
                _ => t,
            }
        })
        .collect();
    if tokens.is_empty() {
        return Vec::new();
    }
    PAGE_HITS
        .iter()
        .filter(|h| {
            let hay = format!(
                "{} {} {}",
                h.title.to_lowercase(),
                h.keywords.join(" "),
                h.description.to_lowercase()
            );
            tokens.iter().all(|t| hay.contains(t.as_str()))
        })
        .collect()
}

/// Registry settings first, then the rows of pages that have their own controls.
pub fn search_hits(query: &str) -> Vec<Hit> {
    registry::search(query)
        .into_iter()
        .map(Hit::Setting)
        .chain(page_hits(query).into_iter().map(Hit::Page))
        .collect()
}

/// The name the nav shows for a section.
pub fn section_label(s: SettingsSection) -> &'static str {
    super::SECTIONS
        .iter()
        .find(|(sec, _)| *sec == s)
        .map_or("", |(_, n)| *n)
}

pub fn section_of(p: Page) -> SettingsSection {
    match p {
        Page::Appearance => SettingsSection::Appearance,
        Page::Background => SettingsSection::Background,
        Page::Terminal => SettingsSection::Terminal,
        Page::Shell => SettingsSection::Shell,
        Page::Window => SettingsSection::Window,
        Page::Connections => SettingsSection::Connections,
        Page::Keybindings => SettingsSection::Keybindings,
        Page::Logging => SettingsSection::Logging,
        Page::Secrets => SettingsSection::Secrets,
        Page::Updates => SettingsSection::Updates,
        Page::Ai => SettingsSection::Ai,
    }
}

impl Hit {
    /// The page a hit opens. `None` for a setting with no page of its own.
    pub fn section(self) -> Option<SettingsSection> {
        match self {
            Hit::Setting(info) => info.page.map(section_of),
            Hit::Page(h) => Some(h.section),
        }
    }
}

/// Which page the navigation marks: while a search shows results, the page of the selected
/// result (none when nothing matches), so a Terminal setting is never shown under a marked
/// "General" (rc.4 on-screen follow-up); otherwise the page that is shown.
pub fn nav_marked(
    searching: bool,
    selected: Option<SettingsSection>,
    shown: SettingsSection,
) -> Option<SettingsSection> {
    if searching { selected } else { Some(shown) }
}

/// The scroll area's child that holds result `sel`: its first child is the scrollbar overlay,
/// the result rows follow with nothing between them.
pub fn result_child_index(sel: usize) -> usize {
    sel + 1
}

/// Move the selected result (clamped, no wrap).
pub fn step_selection(cur: usize, len: usize, delta: isize) -> usize {
    if len == 0 {
        return 0;
    }
    (cur as isize + delta).clamp(0, len as isize - 1) as usize
}

/// The text a key press types into the search field when no text field has the keyboard: only
/// what the key event itself carries (`key_char`), so a key with no text does nothing. Letters
/// and digits only (Space and Enter belong to the focused button or checkbox), and never with
/// Ctrl, Alt or the platform key held.
pub fn typed_char(key_char: Option<&str>, ctrl: bool, alt: bool, platform: bool) -> Option<String> {
    if ctrl || alt || platform {
        return None;
    }
    let text = key_char?;
    let mut it = text.chars();
    match (it.next(), it.next()) {
        (Some(c), None) if c.is_alphanumeric() => Some(text.to_string()),
        _ => None,
    }
}

impl SettingsDialog {
    /// Whether a text field, number field or drop-down of this dialog has the keyboard.
    fn text_input_focused(&self, window: &Window, cx: &App) -> bool {
        let Some(f) = window.focused(cx) else {
            return false;
        };
        let l = &self.log_ui;
        let handles = [
            self.search.read(cx).focus_handle(cx),
            self.locale_select.read(cx).focus_handle(cx),
            self.shell_select.read(cx).focus_handle(cx),
            self.aws_profile_select.read(cx).focus_handle(cx),
            self.aws_region_select.read(cx).focus_handle(cx),
            self.import_path.read(cx).focus_handle(cx),
            self.export_path.read(cx).focus_handle(cx),
            self.sync_path.read(cx).focus_handle(cx),
            self.ai_endpoint.read(cx).focus_handle(cx),
            self.ai_model.read(cx).focus_handle(cx),
            self.ai_key_input.read(cx).focus_handle(cx),
            self.size.read(cx).focus_handle(cx),
            self.scrollback.read(cx).focus_handle(cx),
            self.hist_conn.read(cx).focus_handle(cx),
            self.hist_quick.read(cx).focus_handle(cx),
            self.auto_lock.read(cx).focus_handle(cx),
            self.ssh_connect_timeout.read(cx).focus_handle(cx),
            self.ssh_keepalive.read(cx).focus_handle(cx),
            self.visor_height.read(cx).focus_handle(cx),
            l.rotate.read(cx).focus_handle(cx),
            l.keep.read(cx).focus_handle(cx),
            self.font.read(cx).focus_handle(cx),
            self.quick.search.read(cx).focus_handle(cx),
            self.startup_layout.read(cx).focus_handle(cx),
            self.quick.name.read(cx).focus_handle(cx),
            self.quick.text.read(cx).focus_handle(cx),
            self.quick.description.read(cx).focus_handle(cx),
            self.quick.folder_text.read(cx).focus_handle(cx),
            self.quick.scope_select.read(cx).focus_handle(cx),
            self.pf.name.read(cx).focus_handle(cx),
            self.pf.font.read(cx).focus_handle(cx),
            self.pf.theme.read(cx).focus_handle(cx),
            self.pf.default_sel.read(cx).focus_handle(cx),
            self.pf.size.read(cx).focus_handle(cx),
            self.pf.scrollback.read(cx).focus_handle(cx),
            self.bg.path.read(cx).focus_handle(cx),
            self.bg.tint_hex.read(cx).focus_handle(cx),
            self.kb_filter.read(cx).focus_handle(cx),
        ];
        if handles.contains(&f) {
            return true;
        }
        // Fields made per row: your own environment labels and the theme colours.
        for r in &self.env.rows {
            let own = [
                r.name.read(cx).focus_handle(cx),
                r.short.read(cx).focus_handle(cx),
                r.color.read(cx).focus_handle(cx),
            ];
            if own.contains(&f) {
                return true;
            }
        }
        self.te
            .fields
            .iter()
            .any(|(_, e)| e.read(cx).focus_handle(cx) == f)
    }

    /// Key handling for search; `true` when the key was used.
    pub(super) fn search_key(
        &mut self,
        ev: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let ks = &ev.keystroke;
        let m = ks.modifiers;
        // Ctrl+F: the search field takes the keyboard from wherever it is (a field, a button),
        // and its text is selected so the next key starts a new search.
        if is_find_chord(&ks.key, m.control, m.alt, m.shift, m.platform) {
            self.search.read(cx).focus(window);
            self.search.update(cx, |f, cx| f.select_all(cx));
            return true;
        }
        let in_input = self.text_input_focused(window, cx);
        let typed = typed_char(ks.key_char.as_deref(), m.control, m.alt, m.platform);
        if !in_input && let Some(t) = typed {
            // Focus moves to the search field and the text the key carries is inserted here;
            // the key is consumed so the platform does not also deliver it (to nothing, or twice).
            self.search.update(cx, |f, cx| f.insert_text(&t, cx));
            self.search.read(cx).focus(window);
            return true;
        }
        if !self.results.is_empty() && !m.control && !m.alt {
            let d = match ks.key.as_str() {
                "up" => -1,
                "down" => 1,
                _ => return false,
            };
            self.sel = step_selection(self.sel, self.results.len(), d);
            self.scroll.scroll_to_item(result_child_index(self.sel));
            cx.notify();
            return true;
        }
        false
    }

    /// The query changed: look it up again.
    pub(super) fn search_changed(&mut self, cx: &mut Context<Self>) {
        let q = self.search.read(cx).text().to_string();
        if !q.is_empty() {
            self.clear_key_edit();
        }
        self.results = search_hits(&q);
        self.sel = 0;
        self.scroll.set_offset(gpui::point(px(0.0), px(0.0)));
        cx.notify();
    }

    pub(super) fn clear_search(&mut self, cx: &mut Context<Self>) {
        self.search.update(cx, |f, cx| f.clear(cx));
        self.results.clear();
        self.sel = 0;
    }

    /// Esc: clear the search first; with nothing to clear, close.
    pub(super) fn escape(&mut self, cx: &mut Context<Self>) {
        if self.search.read(cx).text().is_empty() {
            self.close(cx);
        } else {
            self.clear_search(cx);
            cx.notify();
        }
    }

    pub(super) fn open_selected_result(&mut self, cx: &mut Context<Self>) {
        if let Some(h) = self.results.get(self.sel).copied() {
            self.open_hit(h, cx);
        }
    }

    /// Show the page of a result, scroll to its row and highlight it for a moment.
    pub(super) fn open_hit(&mut self, hit: Hit, cx: &mut Context<Self>) {
        let Some(section) = hit.section() else {
            return;
        };
        self.show_row(section, hit.key(), cx);
    }

    pub(super) fn show_row(
        &mut self,
        section: SettingsSection,
        key: &'static str,
        cx: &mut Context<Self>,
    ) {
        self.go_to(section, cx);
        // A row under an Advanced fold: the fold opens so the row can be shown.
        self.folds.reveal_row(key);
        if let Some(id) = super::page_plan::extra_fold_for_hit(key) {
            self.folds.set_open(id, true);
        }
        self.folds_gen = self.folds_gen.wrapping_add(1);
        // A hit on a row that the current look does not draw (a picture row, the window effect)
        // shows it, for as long as the page stays.
        if [
            crate::bg_image::KEY,
            crate::bg_image::FIT_KEY,
            crate::bg_image::POSITION_KEY,
            crate::bg_image::DIM_KEY,
        ]
        .contains(&key)
        {
            self.bg.wanted.picture = true;
        }
        if key == crate::bg_effect::EFFECT_KEY {
            self.bg.wanted.effect = true;
        }
        if key == crate::bg_effect::TINT_KEY {
            self.bg.wanted.tint = true;
        }
        self.clear_search(cx);
        self.scroll.set_offset(gpui::point(px(0.0), px(0.0)));
        self.highlight = Some(key);
        self.scroll_to.set(Some(key));
        self.highlight_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(HIGHLIGHT).await;
            let _ = this.update(cx, |d, cx| {
                d.highlight = None;
                d.scroll_to.set(None);
                cx.notify();
            });
        }));
        cx.notify();
    }

    // ------------------------------------------------------- reset and revert

    /// Apply `w` to the local copy and write it with everything still waiting in the debounce
    /// queue, `w` last, in one store call, so a value typed a moment ago cannot overwrite it.
    ///
    /// `check` is tried on a copy first: when it refuses (the result would not be valid
    /// settings) nothing is changed and an error is shown, so the dialog and the store cannot
    /// diverge.
    fn apply_now(
        &mut self,
        w: Write,
        check: impl Fn(&mut AppSettings) -> bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let mut probe = self.s.clone();
        if !check(&mut probe) {
            self.toast(
                ToastLevel::Error,
                "That setting could not be changed: the value is not valid.",
                cx,
            );
            return false;
        }
        w(&mut self.s);
        self.flush_task = None;
        let mut writes: Vec<Write> = self.pending.drain().map(|(_, w)| w).collect();
        writes.push(w);
        self.write_all(writes, cx);
        cx.notify();
        true
    }

    pub(super) fn reset_setting(&mut self, key: &'static str, cx: &mut Context<Self>) {
        let Some(info) = registry::find(key).filter(|i| i.is_resettable()) else {
            return;
        };
        let prune_trust = key == nekoterm_store::toolbar::SETTING_KEY || key == "keybindings";
        let done = self.apply_now(
            Arc::new(move |s| {
                info.reset(s);
                if prune_trust {
                    crate::binding_trust::apply(s, &[]);
                }
            }),
            move |s| {
                let ok = info.reset(s);
                if ok && prune_trust {
                    crate::binding_trust::apply(s, &[]);
                }
                ok
            },
            cx,
        );
        if done {
            self.sync_widgets(&[key], cx);
        }
    }

    pub(super) fn reset_setting_group(
        &mut self,
        primary: &'static str,
        extra_keys: &'static [&'static str],
        cx: &mut Context<Self>,
    ) {
        let infos: Vec<&'static SettingInfo> = std::iter::once(primary)
            .chain(extra_keys.iter().copied())
            .filter_map(|k| registry::find(k).filter(|i| i.is_resettable()))
            .collect();
        if infos.is_empty() {
            return;
        }
        let keys: Vec<&'static str> = infos.iter().map(|i| i.key).collect();
        let infos2 = infos.clone();
        let done = self.apply_now(
            Arc::new(move |s| {
                for info in &infos {
                    info.reset(s);
                }
            }),
            move |s| {
                let mut any = false;
                for info in &infos2 {
                    if info.reset(s) {
                        any = true;
                    }
                }
                any
            },
            cx,
        );
        if done {
            self.sync_widgets(&keys, cx);
        }
    }

    /// Whether anything that can be reverted differs from what Settings opened with.
    pub(super) fn changed_since_opened(&self) -> Vec<&'static SettingInfo> {
        registry::changed_between(&self.snapshot, &self.s)
    }

    /// Put back what Settings opened with. Not reverted: keyboard shortcuts (the list has its own
    /// reset) and the secrets storage choice (changing it needs its own warning). The snapshot
    /// is the dialog's own state: the changed dot and this button compare against it. A change
    /// imported from the settings JSON file while Settings is open updates the dialog's state, so
    /// it counts as changed and a revert undoes it.
    pub(super) fn revert_since_opened(&mut self, cx: &mut Context<Self>) {
        let plan = self.changed_since_opened();
        if plan.is_empty() {
            return; // nothing changed: nothing is written
        }
        let keys: Vec<&'static str> = plan.iter().map(|i| i.key).collect();
        let prune_trust = keys
            .iter()
            .any(|k| *k == nekoterm_store::toolbar::SETTING_KEY || *k == "keybindings");
        let snap = self.snapshot.clone();
        let (plan2, snap2) = (plan.clone(), snap.clone());
        let done = self.apply_now(
            Arc::new(move |s| {
                registry::restore(&plan, &snap, s);
                if prune_trust {
                    crate::binding_trust::apply(s, &[]);
                }
            }),
            move |s| {
                let ok = registry::restore(&plan2, &snap2, s) == plan2.len();
                if ok && prune_trust {
                    crate::binding_trust::apply(s, &[]);
                }
                ok
            },
            cx,
        );
        if done {
            self.sync_widgets(&keys, cx);
        }
    }

    /// After a reset or revert: put the widgets that hold their own copy of a value back in step
    /// with the settings. (Setting a widget's value does not emit its change event, so nothing
    /// is written twice.)
    pub(super) fn sync_widgets(&mut self, keys: &[&str], cx: &mut Context<Self>) {
        // A reset or revert of a Look value ends what was asked to be shown for it.
        if keys.iter().any(|k| {
            [
                crate::bg_effect::OPACITY_KEY,
                crate::bg_effect::EFFECT_KEY,
                crate::bg_effect::TINT_KEY,
                crate::bg_image::KEY,
                crate::bg_image::FIT_KEY,
                crate::bg_image::POSITION_KEY,
                crate::bg_image::DIM_KEY,
            ]
            .contains(k)
        }) {
            self.bg.forget_shown();
        }
        for key in keys {
            match *key {
                "font_family" => {
                    let f = self.s.font_family.clone();
                    let field = self.font.read(cx).field().clone();
                    field.update(cx, |t, cx| t.set_text(&f, cx));
                    self.font_typed = false;
                    self.held_changed.remove("font_family");
                }
                "font_size" => {
                    let v = f64::from(self.s.font_size);
                    self.size.update(cx, |n, cx| n.set_value(v, cx));
                }
                "theme_id" => {
                    let id = self.s.theme_id.clone();
                    self.pick.follow(&id);
                    // The choice is the saved theme now: nothing is previewed.
                    cx.emit(AppRequest::ThemePreview(self.pick.preview(&id)));
                }
                "scrollback_lines" => {
                    let v = f64::from(self.s.scrollback_lines);
                    self.scrollback.update(cx, |n, cx| n.set_value(v, cx));
                }
                "history_max_connections" => {
                    let v = f64::from(self.s.history_max_connections);
                    self.hist_conn.update(cx, |n, cx| n.set_value(v, cx));
                }
                "history_max_quick_connect" => {
                    let v = f64::from(self.s.history_max_quick_connect);
                    self.hist_quick.update(cx, |n, cx| n.set_value(v, cx));
                }
                "auto_lock_minutes" => {
                    let v = f64::from(self.s.auto_lock_minutes);
                    self.auto_lock.update(cx, |n, cx| n.set_value(v, cx));
                }
                crate::connect::mapping::SSH_CONNECT_TIMEOUT_KEY => {
                    let v = crate::connect::mapping::ssh_connect_timeout_secs(&self.s) as f64;
                    self.ssh_connect_timeout
                        .update(cx, |n, cx| n.set_value(v, cx));
                }
                crate::connect::mapping::SSH_KEEPALIVE_KEY => {
                    let v = crate::connect::mapping::ssh_keepalive_secs(&self.s) as f64;
                    self.ssh_keepalive.update(cx, |n, cx| n.set_value(v, cx));
                }
                crate::visor::VISOR_HEIGHT_PCT_KEY => {
                    let v = f64::from(crate::visor::height_pct(&self.s));
                    self.visor_height.update(cx, |n, cx| n.set_value(v, cx));
                }
                "default_shell" | "default_shell_args" => {
                    self.refresh_shell_select(cx);
                }
                "session_log.directory" => {
                    self.log_ui.dir_msg = None;
                    self.recheck_log_dir_exposure(cx);
                }
                "session_log.rotate_mib" => {
                    let v = f64::from(self.s.session_log.rotate_mib);
                    self.log_ui.rotate.update(cx, |n, cx| n.set_value(v, cx));
                }
                "session_log.keep" => {
                    let v = f64::from(self.s.session_log.keep.max(1));
                    self.log_ui.keep.update(cx, |n, cx| n.set_value(v, cx));
                }
                crate::bg_image::KEY => {
                    self.bg.checks.next();
                    self.bg.preview_img.invalidate();
                    let t = crate::bg_image::spec_of(&self.s)
                        .map_or(String::new(), |sp| sp.path.display().to_string());
                    self.bg.path.update(cx, |f, cx| f.set_text(&t, cx));
                    self.bg.msg = None;
                }
                crate::sync_ui::SYNC_PATH_KEY => {
                    let t = crate::sync_ui::sync_path_of(&self.s);
                    self.sync_path.update(cx, |f, cx| f.set_text(&t, cx));
                    self.sync_msg = None;
                }
                nekoterm_store::env_label::SETTING_KEY => {
                    self.env_sync_from_settings(cx);
                }
                crate::i18n::SETTING_KEY => {
                    let loc = crate::i18n::from_settings(&self.s).as_setting_str();
                    self.locale_select
                        .update(cx, |sel, cx| sel.set_selected(Some(loc), cx));
                }
                crate::ai_panel::AI_ENDPOINT_KEY => {
                    let t = self
                        .s
                        .extra
                        .get(crate::ai_panel::AI_ENDPOINT_KEY)
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    self.ai_endpoint.update(cx, |f, cx| f.set_text(&t, cx));
                    self.ai_endpoint_err = if t.trim().is_empty() {
                        None
                    } else {
                        nekoterm_core::ai::validate_endpoint_url(&t)
                            .err()
                            .map(|e| e.to_string())
                    };
                }
                crate::ai_panel::AI_MODEL_KEY => {
                    let t = self
                        .s
                        .extra
                        .get(crate::ai_panel::AI_MODEL_KEY)
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    self.ai_model.update(cx, |f, cx| f.set_text(&t, cx));
                }
                crate::host_discovery_ui::KEY_AWS_PROFILE
                | crate::host_discovery_ui::KEY_AWS_REGION => {
                    self.refresh_aws_selects(cx);
                }
                crate::layouts_ui::STARTUP_LAYOUT_ID_KEY => {
                    let v = crate::layouts_ui::startup_layout_id(&self.s);
                    self.startup_layout
                        .update(cx, |sel, cx| sel.set_selected(v.as_deref(), cx));
                }
                _ => {}
            }
        }
        cx.notify();
    }

    // ----------------------------------------------------------------- render

    /// The search field with a magnifier on its left and, while it is empty, a "Ctrl+F" hint on
    /// its right. Both are drawn over the field's own padding; a click on either focuses it.
    fn search_box(&mut self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let empty = self.search.read(cx).text().is_empty();
        let icon = hsla(p.text_dim);
        let mut b = div()
            .relative()
            .flex_1()
            .min_w(px(0.0))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _e, window, cx| this.search.read(cx).focus(window)),
            )
            .child(self.search.clone())
            .child(
                div()
                    .absolute()
                    .left(px(8.0))
                    .top_0()
                    .bottom_0()
                    .flex_items_center()
                    .child(
                        canvas(
                            |_, _, _| (),
                            move |bounds, _, window, _| {
                                let o = bounds.origin;
                                let mut ring = PathBuilder::stroke(px(1.5));
                                ring.move_to(point(o.x + px(11.0), o.y + px(6.0)));
                                for to in [(1.0, 6.0), (11.0, 6.0)] {
                                    ring.arc_to(
                                        point(px(5.0), px(5.0)),
                                        px(0.0),
                                        false,
                                        true,
                                        point(o.x + px(to.0), o.y + px(to.1)),
                                    );
                                }
                                ring.close();
                                if let Ok(path) = ring.build() {
                                    window.paint_path(path, icon);
                                }
                                let mut handle = PathBuilder::stroke(px(1.8));
                                handle.move_to(point(o.x + px(9.6), o.y + px(9.6)));
                                handle.line_to(point(o.x + px(14.0), o.y + px(14.0)));
                                if let Ok(path) = handle.build() {
                                    window.paint_path(path, icon);
                                }
                            },
                        )
                        .w(px(15.0))
                        .h(px(15.0)),
                    ),
            );
        if empty {
            b = b.child(
                div()
                    .absolute()
                    .right(px(8.0))
                    .top_0()
                    .bottom_0()
                    .flex_items_center()
                    .child(
                        div()
                            .px(px(5.0))
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(p.text_dim))
                            .border_1()
                            .border_color(hsla(p.border))
                            .rounded(px(R_CONTROL))
                            .child(if cfg!(target_os = "macos") {
                                "Cmd+F"
                            } else {
                                "Ctrl+F"
                            }),
                    ),
            );
        }
        b
    }

    /// The search field, and the revert button while something has changed.
    pub(super) fn render_header(&mut self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let mut h = div()
            .hbox_center()
            .gap(px(8.0))
            .h(px(32.0))
            .mb(px(8.0))
            .flex_none()
            .child(self.search_box(p, cx));
        h = h.child(self.json_button(p, cx));
        h
    }

    /// "Revert changes made since Settings opened": in the dialog's footer, left of Close, so
    /// that it appearing does not take width from the search field above.
    pub(super) fn revert_button(&mut self, p: &Palette, cx: &mut Context<Self>) -> Option<Div> {
        if self.changed_since_opened().is_empty() {
            return None;
        }
        Some(
            div().child(
                Btn::secondary(
                    "settings-revert",
                    "Revert changes made since Settings opened",
                    p,
                )
                .on(cx.listener(|this, _e, _w, cx| this.revert_since_opened(cx))),
            ),
        )
    }

    /// The result rows (direct children of the scroll area, so the selection can be scrolled to).
    pub(super) fn render_results(
        &mut self,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        if self.results.is_empty() {
            return vec![message("No settings match.", p.text_dim).into_any_element()];
        }
        let mut out: Vec<AnyElement> = Vec::new();
        for (n, hit) in self.results.iter().copied().enumerate() {
            let on = n == self.sel;
            let (title, page, description, changed) = match hit {
                Hit::Setting(info) => (
                    info.title,
                    info.page.map_or("", |p| p.label()),
                    info.description,
                    info.is_resettable() && info.is_changed(&self.s),
                ),
                Hit::Page(h) => (h.title, section_label(h.section), h.description, false),
            };
            let (fg, dim) = if on {
                (p.selected_text, p.selected_text)
            } else {
                (p.text, p.text_dim)
            };
            let sub = if description.is_empty() {
                page.to_string()
            } else {
                format!("{page}: {description}")
            };
            let mut item = div()
                .id(ElementId::Name(format!("result-{}", hit.key()).into()))
                .hbox_center()
                .gap(px(8.0))
                .px(px(10.0))
                .py(px(5.0))
                .mb(px(2.0))
                .rounded(px(R_CONTROL))
                .cursor_pointer()
                .bg(hsla(if on { p.selected } else { p.raised }))
                .text_color(hsla(fg))
                .on_click(cx.listener(move |this, _e, _w, cx| this.open_hit(hit, cx)))
                .child(
                    div()
                        .vbox()
                        .flex_1()
                        .min_w(px(0.0))
                        .child(div().text_size(px(T_BODY)).child(title))
                        .child(
                            div()
                                .text_size(px(T_CAPTION))
                                .text_color(hsla(dim))
                                .child(sub),
                        ),
                );
            if changed {
                item = item.child(dot(p));
            }
            out.push(item.into_any_element());
        }
        out
    }

    /// One setting's row: `content` plus, when the value differs from its default, a dot and
    /// "Reset to default" in a column on the right. The row is also what search highlights and
    /// scrolls to. For a control that needs the whole width use [`Self::setting_row_stacked`].
    pub(super) fn setting_row(
        &self,
        key: &'static str,
        content: impl IntoElement,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        self.setting_row_in(key, &[], content, false, p, cx)
    }

    /// One row whose modal/sub-dialog edits a group of related registry keys (e.g. opt-in cloud
    /// and inventory discovery sources). Search highlights and scrolls to this row for any key in
    /// the group.
    pub(super) fn setting_row_group(
        &self,
        primary: &'static str,
        extra_keys: &'static [&'static str],
        content: impl IntoElement,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        self.setting_row_in(primary, extra_keys, content, false, p, cx)
    }

    /// A row that is only a check box: it sits in the control column, under the labels.
    pub(super) fn check_row(
        &self,
        key: &'static str,
        checkbox: impl IntoElement,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        self.setting_row(key, crate::ui::widgets::control_row(checkbox, p), p, cx)
    }

    /// [`Self::setting_row`] for content laid out as wide as the row (`form_row_stacked`, a
    /// control row with buttons): the "Reset to default" link goes on its own line under the
    /// content instead of in a column beside it, so it takes no width from the control and is not
    /// left far from it.
    pub(super) fn setting_row_stacked(
        &self,
        key: &'static str,
        content: impl IntoElement,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        self.setting_row_in(key, &[], content, true, p, cx)
    }

    fn reset_link(
        &self,
        key: &'static str,
        extra_keys: &'static [&'static str],
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let hover = hsla(p.hover);
        focus_ring(
            div()
                .id(ElementId::Name(format!("reset-{key}").into()))
                .flex()
                .flex_none()
                .flex_row()
                .items_center()
                .gap(px(5.0))
                .px(px(4.0))
                .py(px(1.0))
                .rounded(px(R_CONTROL))
                .border_1()
                .border_color(gpui::transparent_black())
                .text_size(px(T_CAPTION))
                .text_color(hsla(p.accent_fg))
                .cursor_pointer()
                .tab_index(0)
                .hover(move |s| s.bg(hover))
                .on_click(cx.listener(move |this, _e, _w, cx| {
                    if extra_keys.is_empty() {
                        this.reset_setting(key, cx);
                    } else {
                        this.reset_setting_group(key, extra_keys, cx);
                    }
                }))
                .child(dot(p))
                .child("Reset to default"),
            p,
        )
        .into_any_element()
    }

    fn setting_row_in(
        &self,
        key: &'static str,
        extra_keys: &'static [&'static str],
        content: impl IntoElement,
        stacked: bool,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let changed = std::iter::once(key)
            .chain(extra_keys.iter().copied())
            .any(|k| registry::find(k).is_some_and(|i| i.is_resettable() && i.is_changed(&self.s)));
        // The default profile sets this key: say so, so an edit here does not look ignored.
        let content: AnyElement = match self.row_layer_note(key, cx) {
            Some(note) => div()
                .vbox()
                .child(content)
                .child(profile_note(key, &note, p))
                .into_any_element(),
            None => content.into_any_element(),
        };
        let matched_key = self
            .highlight
            .filter(|h| *h == key || extra_keys.contains(h));
        let hl = matched_key.is_some();
        let mut row = div()
            .relative()
            .hbox()
            .items_start()
            .debug_selector(|| format!("setting-row:{key}"))
            .rounded(px(R_CONTROL))
            .border_1()
            .border_color(if hl {
                hsla(p.accent)
            } else {
                gpui::transparent_black()
            });
        for &ek in extra_keys {
            row = row.child(
                div()
                    .absolute()
                    .size_0()
                    .debug_selector(move || format!("setting-row:{ek}")),
            );
        }
        if stacked {
            let mut col = div().vbox().flex_1().min_w(px(0.0)).child(content);
            col = col.children(sync_tag_line(key, p));
            col = col.children(applies_line(key, p));
            if changed {
                col = col.child(
                    div()
                        .flex()
                        .pl(px(2.0))
                        .pb(px(4.0))
                        .child(self.reset_link(key, extra_keys, p, cx)),
                );
            }
            row = row.child(col);
        } else {
            row = row.child(div().flex_1().min_w(px(0.0)).child(content));
            let mut side = div()
                .vbox()
                .w(px(122.0))
                .flex_none()
                .pt(px(6.0))
                .pl(px(6.0))
                .gap(px(2.0))
                .children(sync_tag_line(key, p))
                .children(applies_line(key, p));
            if changed {
                side = side.child(self.reset_link(key, extra_keys, p, cx));
            }
            row = row.child(side);
        }
        if let Some(target_key) = matched_key
            && self.scroll_to.get() == Some(target_key)
        {
            let pending = self.scroll_to.clone();
            let handle = self.scroll.clone();
            row = row.child(
                canvas(
                    move |bounds, window, _cx| {
                        if pending.get() == Some(target_key) {
                            pending.set(None);
                            ensure_visible(&handle, bounds);
                            crate::ui::scroll::redraw_after_this_frame(window);
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            );
        }
        row
    }
}

/// The caption under a page header whose content is not rows (`sync_tag::page_tag`).
pub(super) fn page_sync_caption(page: super::sync_tag::SyncedPage, p: &Palette) -> Div {
    let tag = super::sync_tag::page_tag(page);
    div()
        .text_size(px(T_CAPTION))
        .text_color(hsla(p.text_dim))
        .child(tag.label())
}

/// A page header with its "Synced" caption on the same line: the caption adds no height, so the
/// rows below stay where the end-to-end scripts click.
pub(super) fn title_with_sync_caption(
    title: impl IntoElement,
    page: super::sync_tag::SyncedPage,
    p: &Palette,
) -> Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(10.0))
        .child(title)
        .child(page_sync_caption(page, p).whitespace_nowrap())
}

/// "New tabs only" under a row whose change does not reach what is already open.
fn applies_line(key: &str, p: &Palette) -> Option<Div> {
    let note = super::page_plan::applies_note(key)?;
    Some(
        div()
            .debug_selector(|| format!("applies-note:{key}"))
            .pl(px(2.0))
            .whitespace_nowrap()
            .text_size(px(T_CAPTION))
            .text_color(hsla(p.text_dim))
            .child(note),
    )
}

/// A section header that says the section's scope once ("Synced" / "This computer only", from
/// `page_plan::PLAN`), on the same line as the title so it adds no height. A section the plan
/// does not list gets a plain header.
pub(super) fn scoped_title(
    page: crate::app::SettingsSection,
    id: &str,
    title: impl Into<SharedString>,
    p: &Palette,
) -> Div {
    let title = section_title(title, p);
    match super::page_plan::section_scope_of(page, id) {
        Some(tag) => div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .child(title)
            .child(
                div()
                    .debug_selector(|| format!("scope-caption:{id}"))
                    .whitespace_nowrap()
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.text_dim))
                    .child(tag.label()),
            ),
        None => title,
    }
}

/// The "Synced" / "This computer only" tag of a row (`sync_tag`), small and dim. Only a row that
/// differs from its section says it (the section's header already does, `scoped_title`).
fn sync_tag_line(key: &str, p: &Palette) -> Option<Div> {
    let tag = super::sync_tag::sync_tag(key);
    if !super::sync_tag::row_tag_shown(tag, super::page_plan::row_scope(key)) {
        return None;
    }
    Some(
        div()
            .debug_selector(|| format!("sync-tag:{key}"))
            .pl(px(2.0))
            .whitespace_nowrap()
            .text_size(px(T_CAPTION))
            .text_color(hsla(p.text_dim))
            .child(tag.label()),
    )
}
fn dot(p: &Palette) -> Div {
    div()
        .w(px(6.0))
        .h(px(6.0))
        .flex_none()
        .rounded_full()
        .bg(hsla(p.accent))
}

/// The line under a row whose value the default profile overrides (`profiles::layer_note`).
fn profile_note(key: &str, note: &str, p: &Palette) -> Div {
    let selector = format!("profile-note:{key}");
    div()
        .debug_selector(move || selector)
        .pt(px(2.0))
        .pb(px(4.0))
        .text_size(px(T_CAPTION))
        .text_color(hsla(p.text_dim))
        .child(note.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_navigation_marks_the_page_of_the_selected_search_result() {
        // rc.4 on-screen follow-up: searching from General for a Terminal setting left General
        // marked in the navigation.
        let hit = Hit::Setting(registry::find("copy_on_select").expect("a Terminal setting"));
        assert_eq!(hit.section(), Some(SettingsSection::Terminal));
        assert_eq!(
            nav_marked(true, hit.section(), SettingsSection::Window),
            Some(SettingsSection::Terminal)
        );
        assert_eq!(
            nav_marked(true, None, SettingsSection::Window),
            None,
            "no results"
        );
        assert_eq!(
            nav_marked(false, hit.section(), SettingsSection::Window),
            Some(SettingsSection::Window)
        );
    }

    /// Every text, number or drop-down field the dialog declares, as `(name, count)`.
    fn declared_inputs(sources: &[&str]) -> Vec<(String, usize)> {
        let mut out: Vec<(String, usize)> = Vec::new();
        for src in sources {
            for line in src.lines() {
                let t = line.trim().trim_start_matches("pub ");
                let Some((name, ty)) = t.split_once(": Entity<") else {
                    continue;
                };
                let kind = ty.trim_end_matches(',').trim_end_matches('>');
                let plain = name.chars().all(|c| c.is_alphanumeric() || c == '_');
                if plain && ["TextField", "NumberField", "Select"].contains(&kind) {
                    match out.iter_mut().find(|(n, _)| n == name) {
                        Some(e) => e.1 += 1,
                        None => out.push((name.to_string(), 1)),
                    }
                }
            }
        }
        out
    }

    /// The names of inputs the handle list in `body` does not cover (each declared field must be
    /// read at least as often as it is declared).
    fn uncovered_inputs(declared: &[(String, usize)], body: &str) -> Vec<String> {
        declared
            .iter()
            .filter(|(n, c)| body.matches(&format!(".{n}.read(cx)")).count() < *c)
            .map(|(n, _)| n.clone())
            .collect()
    }

    #[test]
    fn the_input_list_covers_every_field_the_dialog_declares() {
        let sources = [
            include_str!("../settings_ui.rs"),
            include_str!("background.rs"),
            include_str!("env_labels.rs"),
            include_str!("logging.rs"),
            include_str!("profiles.rs"),
            include_str!("quick_commands.rs"),
            include_str!("theme_editor.rs"),
        ];
        let me = include_str!("search.rs");
        let from = me.find("fn text_input_focused").unwrap();
        let to = me.find("/// Key handling for search").unwrap();
        let body = &me[from..to];
        let declared = declared_inputs(&sources);
        assert!(declared.len() > 15, "the scan found {declared:?}");
        assert_eq!(
            uncovered_inputs(&declared, body),
            Vec::<String>::new(),
            "typing into these fields would be redirected to the search box"
        );
    }

    #[test]
    fn a_missing_field_is_reported() {
        let declared = vec![("path".to_string(), 1), ("name".to_string(), 2)];
        let body = "self.search.read(cx); a.name.read(cx); b.name.read(cx)";
        assert_eq!(uncovered_inputs(&declared, body), vec!["path".to_string()]);
    }

    #[test]
    fn only_plain_ctrl_f_is_the_find_chord() {
        assert!(is_find_chord("f", true, false, false, false));
        assert!(!is_find_chord("f", false, false, false, false));
        assert!(!is_find_chord("f", true, true, false, false));
        assert!(!is_find_chord("f", true, false, true, false));
        assert!(!is_find_chord("f", true, false, false, true));
        assert!(!is_find_chord("g", true, false, false, false));
        assert_eq!(
            is_find_chord("f", false, false, false, true),
            cfg!(target_os = "macos")
        );
    }

    #[test]
    fn every_registry_page_has_a_section_and_the_labels_agree() {
        for i in registry::all() {
            if let Some(p) = i.page {
                let s = section_of(p);
                let name = super::super::SECTIONS
                    .iter()
                    .find(|(sec, _)| *sec == s)
                    .map(|(_, n)| *n);
                assert_eq!(name, Some(p.label()), "{}", i.key);
            }
        }
    }

    #[test]
    fn search_finds_the_profiles_page_and_its_rows() {
        let keys =
            |q: &str| -> Vec<&'static str> { search_hits(q).iter().map(|h| h.key()).collect() };
        assert!(keys("profile").contains(&"profiles"));
        assert!(keys("profiles").contains(&"profiles.default"));
        assert!(keys("default profile").contains(&"profiles.default"));
        assert!(keys("use global value").contains(&"profiles.values"));
        assert!(keys("delete profile").contains(&"profiles.manage"));
        assert!(keys("inherited").contains(&"profiles.values"));
        // A word nothing has finds nothing; a blank query finds nothing.
        assert!(keys("zzzzqq").is_empty());
        assert!(search_hits("  ").is_empty());
        // Registry settings still come first.
        let h = search_hits("font size");
        assert!(matches!(h.first(), Some(Hit::Setting(i)) if i.key == "font_size"));
    }

    #[test]
    fn searching_reopen_finds_the_start_up_choice_only() {
        // The update setting is named for what it does, not "reopen my tabs": one name, one
        // meaning (B3-7).
        let keys =
            |q: &str| -> Vec<&'static str> { search_hits(q).iter().map(|h| h.key()).collect() };
        assert_eq!(keys("reopen"), vec!["ui.startup_restore"]);
        assert_eq!(keys("bring my tabs"), vec!["reopen_tabs_after_update"]);
    }

    #[test]
    fn search_finds_the_quick_commands_page() {
        let keys =
            |q: &str| -> Vec<&'static str> { search_hits(q).iter().map(|h| h.key()).collect() };
        assert!(keys("quick command").contains(&"quick_commands"));
        assert!(keys("quick commands").contains(&"quick_commands"));
        assert!(keys("snippet").contains(&"quick_commands"));
        assert!(keys("snippets").contains(&"quick_commands"));
        let hit = search_hits("snippet")
            .into_iter()
            .find(|h| h.key() == "quick_commands")
            .expect("quick_commands hit");
        assert_eq!(hit.section(), Some(SettingsSection::QuickCommands));
    }

    #[test]
    fn every_page_hit_opens_a_known_section_and_keys_are_unique() {
        let mut seen = std::collections::HashSet::new();
        for h in PAGE_HITS {
            assert!(
                matches!(
                    h.section,
                    SettingsSection::Profiles
                        | SettingsSection::QuickCommands
                        | SettingsSection::Secrets
                ),
                "{:?}",
                h.section
            );
            assert!(!section_label(h.section).is_empty(), "{}", h.key);
            assert!(seen.insert(h.key), "{}", h.key);
            assert!(
                registry::find(h.key).is_none(),
                "{} is a registry key",
                h.key
            );
        }
    }
    #[test]
    fn results_start_after_the_scrollbar_overlay() {
        assert_eq!(result_child_index(0), 1);
        assert_eq!(result_child_index(4), 5);
    }

    #[test]
    fn selection_clamps_without_wrapping() {
        assert_eq!(step_selection(0, 0, 1), 0);
        assert_eq!(step_selection(0, 3, -1), 0);
        assert_eq!(step_selection(0, 3, 1), 1);
        assert_eq!(step_selection(2, 3, 1), 2);
    }

    #[test]
    fn only_plain_letters_and_digits_go_to_the_search_field() {
        let t = |c, ctrl, alt| typed_char(c, ctrl, alt, false);
        assert_eq!(t(Some("a"), false, false), Some("a".into()));
        assert_eq!(t(Some("A"), false, false), Some("A".into()));
        assert_eq!(t(Some("7"), false, false), Some("7".into()));
        assert_eq!(t(None, false, false), None, "a key with no text");
        assert_eq!(t(Some("a"), true, false), None, "Ctrl");
        assert_eq!(t(Some("a"), false, true), None, "Alt");
        assert_eq!(typed_char(Some("a"), false, false, true), None);
        assert_eq!(t(Some(" "), false, false), None);
        assert_eq!(t(Some("	"), false, false), None);
        assert_eq!(t(Some("ab"), false, false), None);
    }

    #[test]
    fn discovery_group_keys_detect_changes_and_reset_together() {
        let primary = crate::host_discovery_ui::KEY_GCP;
        let extras = [
            crate::host_discovery_ui::KEY_GCP_PROJECT,
            crate::host_discovery_ui::KEY_GCP_ZONE,
            crate::host_discovery_ui::KEY_AZURE,
            crate::host_discovery_ui::KEY_AZURE_SUBSCRIPTION,
            crate::host_discovery_ui::KEY_AZURE_RESOURCE_GROUP,
            crate::host_discovery_ui::KEY_ANSIBLE,
            crate::host_discovery_ui::KEY_ANSIBLE_PATHS,
            crate::host_discovery_ui::KEY_PROXMOX,
            crate::host_discovery_ui::KEY_PROXMOX_URL,
            crate::host_discovery_ui::KEY_NETBOX,
            crate::host_discovery_ui::KEY_NETBOX_URL,
        ];
        let mut s = nekoterm_store::AppSettings::default();
        s.extra.insert(
            crate::host_discovery_ui::KEY_PROXMOX.into(),
            serde_json::json!(true),
        );
        s.extra.insert(
            crate::host_discovery_ui::KEY_NETBOX_URL.into(),
            serde_json::json!("https://netbox.example.com"),
        );

        let any_changed = std::iter::once(primary)
            .chain(extras.iter().copied())
            .any(|k| registry::find(k).is_some_and(|i| i.is_resettable() && i.is_changed(&s)));
        assert!(any_changed, "secondary key changes must mark group changed");

        for k in std::iter::once(primary).chain(extras.iter().copied()) {
            if let Some(info) = registry::find(k).filter(|i| i.is_resettable()) {
                info.reset(&mut s);
            }
        }
        let still_changed = std::iter::once(primary)
            .chain(extras.iter().copied())
            .any(|k| registry::find(k).is_some_and(|i| i.is_resettable() && i.is_changed(&s)));
        assert!(!still_changed, "group reset must restore all 12 keys");
    }
}
