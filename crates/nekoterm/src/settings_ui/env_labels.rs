//! "Environment labels" on the Connections page: the three built-in labels (only whether each shows
//! its badge) and the user's own (name, badge text, colour, badge), added and removed here. The
//! rows are written to `ui.env_labels` as they are typed; a row with a problem is marked and not
//! saved until it is fixed. What a label looks like on a tab is `tab_mark`; what the setting holds
//! and what makes an entry usable is `nekoterm_store::env_label`, the one place that decides.

use super::SettingsDialog;
use crate::app::{AppRequest, ConfirmSpec, DialogKind, with_store};
use crate::tab_mark;
use crate::ui::flex::LayoutExt;
use crate::ui::palette::{Palette, hsla};
use crate::ui::scale::T_SMALL;
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::widgets::{Btn, checkbox, section_title};
use gpui::{
    AppContext, Context, Div, Entity, Focusable, ParentElement, Styled, Subscription, Window, div,
    px,
};
use nekoterm_store::Color;
use nekoterm_store::env_label::{self, EnvLabel, MAX_CUSTOM, MAX_NAME, MAX_SHORT, SETTING_KEY};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

pub struct EnvRow {
    pub id: String,
    pub name: Entity<TextField>,
    pub short: Entity<TextField>,
    pub color: Entity<TextField>,
    pub badge: bool,
    pub was_stored: bool,
    pub _subs: Vec<Subscription>,
}

impl EnvRow {
    fn is_focused(&self, window: &Window, cx: &gpui::App) -> bool {
        self.name.read(cx).focus_handle(cx).is_focused(window)
            || self.short.read(cx).focus_handle(cx).is_focused(window)
            || self.color.read(cx).focus_handle(cx).is_focused(window)
    }

    fn input(&self, cx: &gpui::App) -> RowInput {
        RowInput {
            id: self.id.clone(),
            name: self.name.read(cx).text().to_string(),
            short: self.short.read(cx).text().to_string(),
            color: self.color.read(cx).text().to_string(),
            badge: self.badge,
        }
    }
}

#[derive(Default)]
pub struct EnvUi {
    /// Whether the rows were read from the settings yet (done when the page is first drawn).
    pub opened: bool,
    pub rows: Vec<EnvRow>,
    /// Labels whose row was deleted here, until the saved list no longer has them (so a read
    /// of the settings in between does not bring the row back).
    pub deleted: HashSet<String>,
    /// The badge choices made here for the built-ins, applied on top of the stored list at
    /// every write.
    pub badges: HashMap<String, bool>,
}

impl EnvUi {
    pub fn push_palette(&self, p: Palette, cx: &mut Context<SettingsDialog>) {
        for r in &self.rows {
            r.name.update(cx, |f, _| f.set_palette(p));
            r.short.update(cx, |f, _| f.set_palette(p));
            r.color.update(cx, |f, _| f.set_palette(p));
        }
    }
}

/// The stored entry for a row's texts, and whether it is usable (the store's own check).
fn entry(id: &str, name: &str, short: &str, color: &str, badge: bool) -> (Value, bool) {
    let v = json!({
        "id": id,
        "name": name.trim(),
        "short": short.trim(),
        "color": color.trim(),
        "badge": badge,
    });
    let ok = env_label::labels(Some(&json!([v]))).len() == 4;
    (v, ok)
}
/// What a row holds in its text fields.
#[derive(Clone, Debug)]
pub struct RowInput {
    pub id: String,
    pub name: String,
    pub short: String,
    pub color: String,
    pub badge: bool,
}

/// What is wrong with a row (nothing: both false).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RowCheck {
    pub bad_name: bool,
    pub bad_color: bool,
    /// The row would pass for a built-in label (`env_label::lookalike`): the reason is shown
    /// under the row. Looked up from the texts again when drawing; this only marks the field.
    pub lookalike: bool,
}

/// The own labels to store, and one check per input row.
#[derive(Debug)]
pub struct RowPlan {
    pub customs: Vec<EnvLabel>,
    pub checks: Vec<RowCheck>,
}

/// The stored entry for a row's texts when they make a usable label.
fn usable(r: &RowInput) -> Option<EnvLabel> {
    let (v, ok) = entry(&r.id, &r.name, &r.short, &r.color, r.badge);
    if !ok {
        return None;
    }
    env_label::labels(Some(&json!([v])))
        .into_iter()
        .find(|l| !l.builtin)
}

/// Why a row is refused for looking like a built-in label (its name or colour), if it is.
pub fn row_lookalike(r: &RowInput) -> Option<String> {
    let color = env_label::parse_color(r.color.trim())?;
    env_label::lookalike(&r.name, color)
}

/// The own labels to store for these rows. A usable row is stored as typed. A row with a
/// problem keeps the entry stored for it so far (it is marked, not deleted: a half-typed colour
/// must not delete a label that bookmarks use); a new row that was never usable stores nothing.
/// Stored labels that have no row (added elsewhere, such as by an import) are kept, unless
/// the row was just deleted (`deleted`).
pub fn plan_rows(stored: &[EnvLabel], rows: &[RowInput], deleted: &HashSet<String>) -> RowPlan {
    let mut customs: Vec<EnvLabel> = Vec::new();
    let mut checks = Vec::new();
    for r in rows {
        let ok = usable(r);
        let bad_color = env_label::parse_color(r.color.trim()).is_none();
        let lookalike = row_lookalike(r).is_some();
        checks.push(RowCheck {
            bad_name: ok.is_none() && !bad_color,
            bad_color,
            lookalike,
        });
        let keep = ok.or_else(|| stored.iter().find(|l| !l.builtin && l.id == r.id).cloned());
        customs.extend(keep);
    }
    for l in stored {
        if !l.builtin && !deleted.contains(&l.id) && !rows.iter().any(|r| r.id == l.id) {
            customs.push(l.clone());
        }
    }
    RowPlan { customs, checks }
}

/// The question before a label is deleted. `uses`: how many bookmarks, groups and profiles name
/// it (`None`: could not be counted).
pub fn delete_question(name: &str, uses: Option<usize>) -> String {
    match uses {
        Some(1) => format!(
            "Delete the label \"{name}\"? 1 bookmark, group or profile uses it and will show no mark."
        ),
        Some(n) => format!(
            "Delete the label \"{name}\"? {n} bookmarks, groups and profiles use it and will show no mark."
        ),
        None => format!(
            "Delete the label \"{name}\"? Bookmarks, groups or profiles that use it may show no mark."
        ),
    }
}

/// The list to store, worked out against the list the store holds when the write happens (not
/// the copy the page last saw): an import that landed meanwhile keeps its labels, a deleted row
/// stays deleted, the rows' texts and the built-ins' badge choices made here are applied on top.
pub fn plan_write(
    current: Option<&Value>,
    inputs: &[RowInput],
    deleted: &HashSet<String>,
    badges: &HashMap<String, bool>,
) -> (Value, Vec<RowCheck>) {
    let stored = env_label::labels(current);
    let mut all: Vec<EnvLabel> = stored.iter().filter(|l| l.builtin).cloned().collect();
    for l in &mut all {
        if let Some(b) = badges.get(&l.id) {
            l.badge = *b;
        }
    }
    let plan = plan_rows(&stored, inputs, deleted);
    all.extend(plan.customs);
    (env_label::to_setting(&all), plan.checks)
}

/// The badge choices made here are only "ours" until they are written. Once nothing of ours waits
/// (`waiting` false) the stored list is the truth, so an old choice is forgotten and cannot be
/// put back over a newer stored list (an import that changed the same badge).
pub fn settle_badges(waiting: bool, badges: &mut HashMap<String, bool>) {
    if !waiting {
        badges.clear();
    }
}

/// How an existing open row reconciles with a fresh stored list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowSyncAction {
    Keep,
    Update(EnvLabel),
    Remove,
}

fn row_matches_label(r: &RowInput, l: &EnvLabel) -> bool {
    r.name.trim() == l.name
        && r.short.trim() == l.short
        && env_label::parse_color(r.color.trim()) == Some(l.color)
        && r.badge == l.badge
}

/// Decide what to do with an existing open row when a fresh stored list arrives without
/// pending/in-flight writes from this dialog:
/// - Externally deleted stored rows (`was_stored && next_stored.is_none()`) are removed so
///   subsequent `env_save` calls do not resurrect them.
/// - Newly added unsaved local drafts (`!was_stored`) and currently focused rows are preserved.
/// - Unmodified stored rows whose stored definition changed externally are updated.
pub fn plan_row_sync(
    row: &RowInput,
    was_stored: bool,
    focused: bool,
    prev_stored: Option<&EnvLabel>,
    next_stored: Option<&EnvLabel>,
) -> RowSyncAction {
    match next_stored {
        None => {
            if was_stored {
                RowSyncAction::Remove
            } else {
                RowSyncAction::Keep
            }
        }
        Some(next) => {
            if focused {
                return RowSyncAction::Keep;
            }
            if let Some(prev) = prev_stored
                && row_matches_label(row, prev)
                && !row_matches_label(row, next)
            {
                return RowSyncAction::Update(next.clone());
            }
            RowSyncAction::Keep
        }
    }
}

/// Ids stored but with no row and not just deleted: the rows an open page is missing.
pub fn rows_to_add(
    row_ids: &[String],
    stored: &[EnvLabel],
    deleted: &HashSet<String>,
) -> Vec<String> {
    stored
        .iter()
        .filter(|l| !l.builtin && !deleted.contains(&l.id) && !row_ids.contains(&l.id))
        .map(|l| l.id.clone())
        .collect()
}

impl SettingsDialog {
    fn env_labels_now(&self) -> Vec<EnvLabel> {
        env_label::labels(self.s.extra.get(SETTING_KEY))
    }

    fn env_open(&mut self, cx: &mut Context<Self>) {
        if self.env.opened {
            return;
        }
        self.env.opened = true;
        let customs: Vec<EnvLabel> = self
            .env_labels_now()
            .into_iter()
            .filter(|l| !l.builtin)
            .collect();
        for l in customs {
            let row = self.env_row(
                l.id.clone(),
                &l.name,
                &l.short,
                &l.color.to_hex(),
                l.badge,
                true,
                cx,
            );
            self.env.rows.push(row);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn env_row(
        &mut self,
        id: String,
        name: &str,
        short: &str,
        color: &str,
        badge: bool,
        was_stored: bool,
        cx: &mut Context<Self>,
    ) -> EnvRow {
        let p = crate::ui::palette::current(cx);
        let mut subs = Vec::new();
        let mut make = |tag: &str, text: &str, max: usize, cx: &mut Context<Self>| {
            let f = cx.new(|cx| {
                TextField::new(format!("env-{tag}-{id}"), cx)
                    .with_text(text)
                    .with_max_chars(max)
            });
            f.update(cx, |f, _| f.set_palette(p));
            subs.push(cx.subscribe(&f, |this, _f, ev: &FieldEvent, cx| {
                if matches!(ev, FieldEvent::Changed) {
                    this.env_save(cx);
                }
            }));
            f
        };
        let name = make("name", name, MAX_NAME, cx);
        let short = make("short", short, MAX_SHORT, cx);
        let color = make("color", color, 7, cx);
        EnvRow {
            id,
            name,
            short,
            color,
            badge,
            was_stored,
            _subs: subs,
        }
    }

    /// Write the rows (a row with a problem is marked and keeps what was stored for it, see
    /// [`plan_rows`]), keeping the built-ins' badge choices as they are now and every stored label
    /// that has no row here.
    fn env_save(&mut self, cx: &mut Context<Self>) {
        let inputs: Vec<RowInput> = self
            .env
            .rows
            .iter()
            .map(|r| RowInput {
                id: r.id.clone(),
                name: r.name.read(cx).text().to_string(),
                short: r.short.read(cx).text().to_string(),
                color: r.color.read(cx).text().to_string(),
                badge: r.badge,
            })
            .collect();
        let current = self.s.extra.get(SETTING_KEY).cloned();
        let (_, checks) = plan_write(
            current.as_ref(),
            &inputs,
            &self.env.deleted,
            &self.env.badges,
        );
        for (row, c) in self.env.rows.iter().zip(&checks) {
            row.name.update(cx, |f, cx| f.set_invalid(c.bad_name, cx));
            row.color.update(cx, |f, cx| f.set_invalid(c.bad_color, cx));
        }
        let (deleted, badges) = (self.env.deleted.clone(), self.env.badges.clone());
        self.queue(
            SETTING_KEY,
            move |s| {
                let (v, _) = plan_write(s.extra.get(SETTING_KEY), &inputs, &deleted, &badges);
                if v.as_array().is_some_and(Vec::is_empty) {
                    s.extra.remove(SETTING_KEY);
                } else {
                    s.extra.insert(SETTING_KEY.to_string(), v);
                }
            },
            cx,
        );
    }

    /// The saved list changed under an open page (an import): take it over unless an edit of
    /// ours is still waiting to be written or in flight, reconciling deleted/edited unmodified rows
    /// and adding a row for each label that has none.
    pub(super) fn env_resync(&mut self, window: Option<&Window>, cx: &mut Context<Self>) {
        let waiting = self.pending.contains_key(SETTING_KEY) || self.writes.is_busy();
        settle_badges(waiting, &mut self.env.badges);
        if waiting {
            if self.writes.is_busy() {
                self.env_resync_deferred = true;
            }
            return;
        }
        self.env_resync_deferred = false;
        let fresh = crate::app::settings(cx).extra.get(SETTING_KEY).cloned();
        self.env_apply_stored(fresh, window, cx);
    }

    /// Settle built-in badge overrides and deleted-id tombstones once our own settings write has
    /// finished persisting, reconciling against the exact persisted snapshot returned by the store.
    pub(super) fn env_settle_after_write(
        &mut self,
        saved: &nekoterm_store::settings::AppSettings,
        cx: &mut Context<Self>,
    ) {
        let waiting = self.pending.contains_key(SETTING_KEY) || self.writes.is_busy();
        settle_badges(waiting, &mut self.env.badges);
        if waiting {
            return;
        }
        let fresh = saved.extra.get(SETTING_KEY).cloned();
        self.env_apply_stored(fresh, None, cx);
    }

    fn env_apply_stored(
        &mut self,
        fresh: Option<Value>,
        window: Option<&Window>,
        cx: &mut Context<Self>,
    ) {
        let prev_stored = self.env_labels_now();
        match &fresh {
            Some(v) => {
                self.s.extra.insert(SETTING_KEY.to_string(), v.clone());
            }
            None => {
                self.s.extra.remove(SETTING_KEY);
            }
        }
        let stored = env_label::labels(fresh.as_ref());
        self.env
            .deleted
            .retain(|id| stored.iter().any(|l| &l.id == id));
        if !self.env.opened {
            return;
        }
        let existing = std::mem::take(&mut self.env.rows);
        let mut reconciled = Vec::with_capacity(existing.len());
        for mut row in existing {
            let input = row.input(cx);
            let focused = window.is_some_and(|w| row.is_focused(w, cx));
            let prev = prev_stored.iter().find(|l| !l.builtin && l.id == row.id);
            let next = stored.iter().find(|l| !l.builtin && l.id == row.id);
            match plan_row_sync(&input, row.was_stored, focused, prev, next) {
                RowSyncAction::Remove => {}
                RowSyncAction::Update(l) => {
                    let hex = l.color.to_hex();
                    row.name.update(cx, |f, cx| {
                        f.set_text(&l.name, cx);
                        f.set_invalid(false, cx);
                    });
                    row.short.update(cx, |f, cx| f.set_text(&l.short, cx));
                    row.color.update(cx, |f, cx| {
                        f.set_text(&hex, cx);
                        f.set_invalid(false, cx);
                    });
                    row.badge = l.badge;
                    row.was_stored = true;
                    reconciled.push(row);
                }
                RowSyncAction::Keep => {
                    if next.is_some() {
                        row.was_stored = true;
                    }
                    reconciled.push(row);
                }
            }
        }
        self.env.rows = reconciled;
        let ids: Vec<String> = self.env.rows.iter().map(|r| r.id.clone()).collect();
        for id in rows_to_add(&ids, &stored, &self.env.deleted) {
            if let Some(l) = env_label::find(&stored, &id).cloned() {
                let row = self.env_row(
                    l.id.clone(),
                    &l.name,
                    &l.short,
                    &l.color.to_hex(),
                    l.badge,
                    true,
                    cx,
                );
                self.env.rows.push(row);
            }
        }
        cx.notify();
    }

    /// Reconcile the open rows completely against `self.s` (after reset, revert, JSON import, or
    /// write rollback): add missing rows, update changed rows, and drop removed rows.
    pub(super) fn env_sync_from_settings(&mut self, cx: &mut Context<Self>) {
        self.env.deleted.clear();
        self.env.badges.clear();
        if !self.env.opened {
            return;
        }
        let customs: Vec<EnvLabel> = self
            .env_labels_now()
            .into_iter()
            .filter(|l| !l.builtin)
            .collect();
        let mut existing: HashMap<String, EnvRow> =
            self.env.rows.drain(..).map(|r| (r.id.clone(), r)).collect();
        let mut next = Vec::with_capacity(customs.len());
        for l in customs {
            let hex = l.color.to_hex();
            if let Some(mut row) = existing.remove(&l.id) {
                row.name.update(cx, |f, cx| {
                    f.set_text(&l.name, cx);
                    f.set_invalid(false, cx);
                });
                row.short.update(cx, |f, cx| f.set_text(&l.short, cx));
                row.color.update(cx, |f, cx| {
                    f.set_text(&hex, cx);
                    f.set_invalid(false, cx);
                });
                row.badge = l.badge;
                row.was_stored = true;
                next.push(row);
            } else {
                next.push(self.env_row(l.id, &l.name, &l.short, &hex, l.badge, true, cx));
            }
        }
        self.env.rows = next;
    }

    /// Whether the built-in label `id` shows its badge right now: a choice made here and not yet
    /// settled, else the stored one. A click reads this, not the value the row was drawn with.
    fn env_badge_now(&self, id: &str) -> bool {
        self.env.badges.get(id).copied().unwrap_or_else(|| {
            self.env_labels_now()
                .iter()
                .find(|l| l.id == id)
                .is_some_and(|l| l.badge)
        })
    }

    fn env_toggle_builtin(&mut self, id: String, badge: bool, cx: &mut Context<Self>) {
        self.env.badges.insert(id, badge);
        self.env_save(cx);
    }
    fn env_add(&mut self, cx: &mut Context<Self>) {
        if self.env.rows.len() >= MAX_CUSTOM {
            return;
        }
        let row = self.env_row(
            env_label::new_custom_id(),
            "",
            "",
            crate::swatches::SWATCHES[6].1,
            true,
            false,
            cx,
        );
        self.env.rows.push(row);
        cx.notify();
    }

    /// Delete a row. A stored label that bookmarks, folders or profiles use is asked about first
    /// (they would show no mark); one nothing uses, or one that was never saved, goes at once.
    fn env_delete(&mut self, id: &str, cx: &mut Context<Self>) {
        let stored = self
            .env_labels_now()
            .into_iter()
            .any(|l| !l.builtin && l.id == id);
        if !stored {
            self.env_remove(id, cx);
            return;
        }
        let id = id.to_string();
        let lookup = id.clone();
        with_store(
            cx,
            move |svc| svc.store().env_label_uses(&lookup).ok(),
            move |this, r, cx| match r.flatten() {
                Some(0) => this.env_remove(&id, cx),
                // The count is not known: ask as if it were used.
                n => this.env_ask_delete(id, n, cx),
            },
        );
    }

    fn env_ask_delete(&mut self, id: String, uses: Option<usize>, cx: &mut Context<Self>) {
        let name = self
            .env_labels_now()
            .into_iter()
            .find(|l| l.id == id)
            .map(|l| crate::ui::display::display_text(&l.name, 40))
            .unwrap_or_default();
        let message = delete_question(&name, uses);
        let me = cx.entity();
        cx.emit(AppRequest::Open(DialogKind::Confirm(ConfirmSpec {
            title: "Delete label".into(),
            message,
            confirm_label: "Delete".into(),
            cancel_label: None,
            danger: true,
            starts_on_confirm: true,
            unattended: false,
            quiet_period: false,
            alt: None,
            details: Vec::new(),
            require_phrase: None,
            then: std::rc::Rc::new(move |_w, cx| {
                let id = id.clone();
                me.update(cx, |this, cx| this.env_remove(&id, cx));
            }),
        })));
    }

    fn env_remove(&mut self, id: &str, cx: &mut Context<Self>) {
        self.env.rows.retain(|r| r.id != id);
        self.env.deleted.insert(id.to_string());
        self.env_save(cx);
        cx.notify();
    }

    pub(super) fn render_env_labels(&mut self, p: &Palette, cx: &mut Context<Self>) -> Div {
        if !self.env.opened {
            self.env_open(cx);
        }
        let dim = |t: &str| {
            div()
                .text_size(px(T_SMALL))
                .text_color(hsla(p.text_dim))
                .child(t.to_string())
        };
        let mut col = div()
            .vbox()
            .gap(px(6.0))
            .child(super::search::title_with_sync_caption(
                section_title("Environment labels", p),
                super::sync_tag::SyncedPage::EnvLabels,
                p,
            ))
            .child(dim(
                "A label marks a tab with a bar (and a badge) so a production host is not mistaken for a test one. Set it on a bookmark, a group or a profile: a bookmark's label beats its group's, and a group's beats its profile's. The bar's shape also tells sessions apart without colour.",
            ));
        for l in self.env_labels_now().into_iter().filter(|l| l.builtin) {
            let (id, badge) = (l.id.clone(), l.badge);
            let m = tab_mark::visible(l.color, p);
            col = col.child(
                div()
                    .hbox_center()
                    .gap(px(8.0))
                    .child(div().w(px(3.0)).h(px(18.0)).bg(hsla(m)))
                    .child(div().w(px(110.0)).child(l.name.clone()))
                    .child(
                        div()
                            .w(px(50.0))
                            .text_color(hsla(p.text_dim))
                            .child(l.short.clone()),
                    )
                    .child(checkbox(
                        gpui::ElementId::Name(format!("env-badge-{}", l.id).into()),
                        "Show the badge",
                        badge,
                        true,
                        p,
                        cx.listener(move |this, _e, _w, cx| {
                            let now = this.env_badge_now(&id);
                            this.env_toggle_builtin(id.clone(), !now, cx)
                        }),
                    )),
            );
        }
        col = col.child(dim(
            "Your own labels: a name, badge text (up to 6 characters) and a colour.",
        ));
        #[allow(clippy::type_complexity)]
        let rows: Vec<(
            String,
            Entity<TextField>,
            Entity<TextField>,
            Entity<TextField>,
            bool,
        )> = self
            .env
            .rows
            .iter()
            .map(|r| {
                (
                    r.id.clone(),
                    r.name.clone(),
                    r.short.clone(),
                    r.color.clone(),
                    r.badge,
                )
            })
            .collect();
        for (id, name, short, color, badge) in rows {
            let swatch = env_label::parse_color(color.read(cx).text().trim())
                .map(|c| tab_mark::visible(c, p))
                .unwrap_or(Color::new(0x80, 0x80, 0x80));
            let (id_b, id_d) = (id.clone(), id.clone());
            let why = row_lookalike(&RowInput {
                id: id.clone(),
                name: name.read(cx).text().to_string(),
                short: String::new(),
                color: color.read(cx).text().to_string(),
                badge,
            });
            col = col.child(
                div()
                    .hbox_center()
                    .gap(px(8.0))
                    .child(div().w(px(3.0)).h(px(18.0)).bg(hsla(swatch)))
                    .child(div().w(px(110.0)).child(name))
                    .child(div().w(px(60.0)).child(short))
                    .child(crate::swatches::swatch_strip(
                        &format!("env-sw-{id}"),
                        &color,
                        false,
                        crate::swatches::STRIP_WIDTH,
                        p,
                        cx,
                    ))
                    .child(checkbox(
                        gpui::ElementId::Name(format!("env-rowbadge-{id}").into()),
                        "Badge",
                        badge,
                        true,
                        p,
                        cx.listener(move |this, _e, _w, cx| {
                            if let Some(r) = this.env.rows.iter_mut().find(|r| r.id == id_b) {
                                r.badge = !r.badge;
                            }
                            this.env_save(cx);
                            cx.notify();
                        }),
                    ))
                    .child(
                        Btn::secondary(
                            gpui::ElementId::Name(format!("env-del-{id}").into()),
                            "Delete",
                            p,
                        )
                        .on(cx.listener(move |this, _e, _w, cx| this.env_delete(&id_d, cx))),
                    ),
            );
            if let Some(why) = why {
                col = col.child(
                    div()
                        .text_size(px(T_SMALL))
                        .text_color(hsla(p.danger))
                        .child(why),
                );
            }
        }
        col.child(
            div().flex().child(
                Btn::secondary("env-add", "Add a label", p)
                    .enabled(self.env.rows.len() < MAX_CUSTOM)
                    .on(cx.listener(|this, _e, _w, cx| this.env_add(cx))),
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, name: &str, color: &str) -> RowInput {
        RowInput {
            id: id.into(),
            name: name.into(),
            short: "X".into(),
            color: color.into(),
            badge: true,
        }
    }

    fn stored(rows: &[RowInput]) -> Vec<EnvLabel> {
        plan_rows(&[], rows, &HashSet::new()).customs
    }

    #[test]
    fn an_invalid_row_keeps_its_last_valid_entry_and_is_marked() {
        let good = stored(&[row("c-a", "Lab", "#112233")]);
        assert_eq!(good.len(), 1);
        // The colour is half typed: still stored as it was, marked.
        let p = plan_rows(&good, &[row("c-a", "Lab", "#11223")], &HashSet::new());
        assert_eq!(p.customs, good, "the label is not deleted while invalid");
        assert!(p.checks[0].bad_color && !p.checks[0].bad_name);
        // An empty name: same.
        let p = plan_rows(&good, &[row("c-a", "", "#112233")], &HashSet::new());
        assert_eq!(p.customs, good);
        assert!(p.checks[0].bad_name && !p.checks[0].bad_color);
        // Fixed again: the new text is stored.
        let p = plan_rows(&good, &[row("c-a", "Lab 2", "#112233")], &HashSet::new());
        assert_eq!(p.customs[0].name, "Lab 2");
        assert_eq!(p.checks[0], RowCheck::default());
    }

    #[test]
    fn an_old_badge_choice_is_not_put_back_over_a_newer_stored_list() {
        let none = HashSet::new();
        let mut badges = HashMap::new();
        // The person switched Staging's badge off here; the write waits.
        badges.insert("staging".to_string(), false);
        settle_badges(true, &mut badges);
        assert_eq!(badges.len(), 1, "kept while the write is waiting");
        // It lands and nothing waits any more: the choice is forgotten.
        settle_badges(false, &mut badges);
        assert!(badges.is_empty());
        // An import then turned Staging's badge back on in the stored list; a later write
        // (another row edited) must keep what is stored.
        let stored = json!([{"id": "production", "badge": false}]);
        let (v, _) = plan_write(Some(&stored), &[], &none, &badges);
        let all = env_label::labels(Some(&v));
        assert!(env_label::find(&all, "staging").unwrap().badge);
        assert!(!env_label::find(&all, "production").unwrap().badge);
        // With the stale choice still in memory the old behaviour would have overridden it.
        let stale = HashMap::from([("production".to_string(), true)]);
        let (v, _) = plan_write(Some(&stored), &[], &none, &stale);
        assert!(
            env_label::find(&env_label::labels(Some(&v)), "production")
                .unwrap()
                .badge
        );
    }

    #[test]
    fn a_row_that_looks_like_a_built_in_label_is_refused_with_the_reason() {
        let r = row("c-a", "production", "#112233");
        assert!(row_lookalike(&r).is_some());
        let p = plan_rows(&[], &[r], &HashSet::new());
        assert!(p.customs.is_empty(), "not stored");
        assert!(p.checks[0].lookalike);
        let same_colour = row("c-b", "Mine", "#d63a3a");
        assert!(row_lookalike(&same_colour).unwrap().contains("Production"));
        assert!(
            plan_rows(&[], &[same_colour], &HashSet::new())
                .customs
                .is_empty()
        );
        assert_eq!(row_lookalike(&row("c-c", "Mine", "#112233")), None);
        // A half-typed colour is not a lookalike yet (it is just invalid).
        assert_eq!(row_lookalike(&row("c-d", "Mine", "#d63a3")), None);
    }

    #[test]
    fn a_write_is_worked_out_against_the_stored_list() {
        let none = HashSet::new();
        let nobadge = HashMap::new();
        // The page knows c-a only; an import added c-b while the write waited.
        let stored = env_label::to_setting(&stored(&[
            row("c-a", "A", "#112233"),
            row("c-b", "B", "#112233"),
        ]));
        let (v, _) = plan_write(
            Some(&stored),
            &[row("c-a", "A2", "#112233")],
            &none,
            &nobadge,
        );
        let all = env_label::labels(Some(&v));
        assert_eq!(env_label::find(&all, "c-a").unwrap().name, "A2");
        assert!(
            env_label::find(&all, "c-b").is_some(),
            "the import's label survives"
        );
        // A label deleted here stays deleted, even though the store still has it.
        let gone: HashSet<String> = ["c-b".to_string()].into();
        let (v, _) = plan_write(
            Some(&stored),
            &[row("c-a", "A", "#112233")],
            &gone,
            &nobadge,
        );
        assert!(env_label::find(&env_label::labels(Some(&v)), "c-b").is_none());
        // A badge choice for a built-in is applied on the store's list.
        let badges: HashMap<String, bool> = [("staging".to_string(), false)].into();
        let (v, _) = plan_write(Some(&stored), &[row("c-a", "A", "#112233")], &none, &badges);
        let all = env_label::labels(Some(&v));
        assert!(!env_label::find(&all, "staging").unwrap().badge);
        assert!(env_label::find(&all, "production").unwrap().badge);
        assert!(env_label::find(&all, "c-b").is_some());
        // Nothing stored yet.
        let (v, _) = plan_write(None, &[row("c-a", "A", "#112233")], &none, &nobadge);
        assert_eq!(env_label::labels(Some(&v)).len(), 4);
    }
    #[test]
    fn the_delete_question_gives_the_count() {
        assert!(delete_question("Lab", Some(1)).contains("1 bookmark, group or profile uses"));
        assert!(delete_question("Lab", Some(7)).contains("7 bookmarks, groups and profiles"));
        assert!(delete_question("Lab", None).contains("may show no mark"));
    }
    #[test]
    fn a_new_row_that_was_never_usable_stores_nothing() {
        let p = plan_rows(&[], &[row("c-a", "", "")], &HashSet::new());
        assert!(p.customs.is_empty());
    }

    #[test]
    fn stored_labels_without_a_row_are_kept_unless_just_deleted() {
        let both = stored(&[row("c-a", "A", "#112233"), row("c-b", "B", "#112233")]);
        // An import added c-b while the page only has the row for c-a.
        let rows = [row("c-a", "A", "#112233")];
        let none = HashSet::new();
        assert_eq!(plan_rows(&both, &rows, &none).customs.len(), 2);
        assert_eq!(
            rows_to_add(&["c-a".to_string()], &both, &none),
            ["c-b".to_string()]
        );
        // The user deleted c-b: it goes, and no row comes back for it.
        let gone: HashSet<String> = ["c-b".to_string()].into();
        assert_eq!(plan_rows(&both, &rows, &gone).customs.len(), 1);
        assert!(rows_to_add(&["c-a".to_string()], &both, &gone).is_empty());
    }

    #[test]
    fn plan_row_sync_removes_deleted_updates_unmodified_and_preserves_draft_or_focused() {
        let prev = stored(&[row("c-a", "A", "#112233"), row("c-b", "B", "#445566")]);
        let mut edited_a = prev[0].clone();
        edited_a.name = "A-ext".into();

        // c-b deleted externally -> Remove.
        assert_eq!(
            plan_row_sync(
                &row("c-b", "B", "#445566"),
                true,
                false,
                Some(&prev[1]),
                None
            ),
            RowSyncAction::Remove
        );

        // Unmodified, unfocused c-a edited externally -> Update.
        assert_eq!(
            plan_row_sync(
                &row("c-a", "A", "#112233"),
                true,
                false,
                Some(&prev[0]),
                Some(&edited_a)
            ),
            RowSyncAction::Update(edited_a.clone())
        );

        // Focused c-a edited externally -> Keep local focus/edits.
        assert_eq!(
            plan_row_sync(
                &row("c-a", "A", "#112233"),
                true,
                true,
                Some(&prev[0]),
                Some(&edited_a)
            ),
            RowSyncAction::Keep
        );

        // Locally modified invalid row -> Keep.
        assert_eq!(
            plan_row_sync(
                &row("c-a", "A", "#11"),
                true,
                false,
                Some(&prev[0]),
                Some(&edited_a)
            ),
            RowSyncAction::Keep
        );

        // Newly added unsaved local draft (!was_stored, not in fresh) -> Keep.
        assert_eq!(
            plan_row_sync(&row("c-draft", "", "#8b5cf6"), false, false, None, None),
            RowSyncAction::Keep
        );
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn env_apply_stored_drops_externally_deleted_rows_so_env_save_cannot_resurrect_them(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::super::{SettingsDialog, SettingsSection};
        use gpui::{VisualTestContext, size};

        let store = nekoterm_store::Store::open_in_memory().unwrap();
        let initial_val = env_label::to_setting(&stored(&[
            row("c-a", "Alpha", "#112233"),
            row("c-b", "Beta", "#445566"),
        ]));
        store
            .update_settings(|s| {
                s.extra.insert(SETTING_KEY.to_string(), initial_val.clone());
            })
            .unwrap();
        let initial_settings = store.settings().unwrap();
        let svc = crate::app::Services::new(store);
        cx.update(|app| {
            app.set_global(svc.clone());
            app.set_global(crate::app::SettingsGlobal(std::sync::Arc::new(
                initial_settings,
            )));
        });

        let (dialog, cx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            SettingsDialog::new(SettingsSection::Connections, window, cx)
        });
        cx.simulate_resize(size(px(1000.0), px(640.0)));
        cx.run_until_parked();

        dialog.update(cx, |d, cx| {
            d.env_open(cx);
            d.env_add(cx); // unsaved draft row
            assert_eq!(d.env.rows.len(), 3);
        });

        // External deletion of c-b and external rename of c-a.
        let updated_val = env_label::to_setting(&stored(&[row("c-a", "Alpha2", "#112233")]));
        svc.store()
            .update_settings(|s| {
                s.extra.insert(SETTING_KEY.to_string(), updated_val.clone());
            })
            .unwrap();
        let updated_settings = svc.store().settings().unwrap();
        cx.update(|_, app| {
            app.set_global(crate::app::SettingsGlobal(std::sync::Arc::new(
                updated_settings,
            )));
        });
        cx.run_until_parked();

        dialog.update(cx, |d, cx| {
            // c-b must be removed, c-a updated, and the unsaved draft preserved.
            assert_eq!(d.env.rows.len(), 2);
            assert!(d.env.rows.iter().all(|r| r.id != "c-b"));
            let a = d.env.rows.iter().find(|r| r.id == "c-a").unwrap();
            assert_eq!(a.name.read(cx).text(), "Alpha2");

            // Now save (e.g. toggle built-in badge): c-b must NOT be resurrected!
            d.env_toggle_builtin("staging".into(), false, cx);
            d.flush(cx);
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while dialog.read_with(cx, |d, _| d.writes.is_busy()) {
            assert!(std::time::Instant::now() < deadline);
            cx.run_until_parked();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        let persisted = svc.store().settings().unwrap();
        let labels = env_label::labels(persisted.extra.get(SETTING_KEY));
        assert!(
            env_label::find(&labels, "c-b").is_none(),
            "env_save must never resurrect externally deleted c-b"
        );
        assert_eq!(env_label::find(&labels, "c-a").unwrap().name, "Alpha2");
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn deferred_external_env_label_delete_during_in_flight_write_reconciles_on_settle(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::super::{SettingsDialog, SettingsSection};
        use gpui::{VisualTestContext, size};

        let store = nekoterm_store::Store::open_in_memory().unwrap();
        let initial_val = env_label::to_setting(&stored(&[
            row("c-a", "Alpha", "#112233"),
            row("c-b", "Beta", "#445566"),
        ]));
        store
            .update_settings(|s| {
                s.extra.insert(SETTING_KEY.to_string(), initial_val.clone());
            })
            .unwrap();
        let stale_saved = store.settings().unwrap();
        let svc = crate::app::Services::new(store);
        cx.update(|app| {
            app.set_global(svc.clone());
            app.set_global(crate::app::SettingsGlobal(std::sync::Arc::new(
                stale_saved.clone(),
            )));
        });

        let (dialog, cx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            SettingsDialog::new(SettingsSection::Connections, window, cx)
        });
        cx.simulate_resize(size(px(1000.0), px(640.0)));
        cx.run_until_parked();

        // Open env labels and add an unsaved local draft row, then begin an unrelated in-flight write.
        let seq = dialog.update(cx, |d, cx| {
            d.env_open(cx);
            d.env_add(cx);
            assert_eq!(d.env.rows.len(), 3);
            d.writes.begin()
        });

        // External deletion of c-b arrives while the write is in flight.
        let updated_val = env_label::to_setting(&stored(&[row("c-a", "Alpha", "#112233")]));
        svc.store()
            .update_settings(|s| {
                s.extra.insert(SETTING_KEY.to_string(), updated_val.clone());
            })
            .unwrap();
        let updated_settings = svc.store().settings().unwrap();
        cx.update(|_, app| {
            app.set_global(crate::app::SettingsGlobal(std::sync::Arc::new(
                updated_settings,
            )));
        });
        cx.run_until_parked();

        dialog.read_with(cx, |d, _| {
            assert!(
                d.env_resync_deferred,
                "external env_labels update during in-flight write must set env_resync_deferred"
            );
            assert_eq!(
                d.env.rows.len(),
                3,
                "rows stay untouched until the in-flight write settles"
            );
        });

        // The in-flight write finishes with its pre-deletion snapshot; the deferred resync must
        // read fresh settings from store, drop c-b, update self.s, and keep the local draft.
        dialog.update(cx, |d, cx| {
            d.finish_tracked_write(seq, false, Some(stale_saved), cx);
        });
        cx.run_until_parked();

        dialog.update(cx, |d, cx| {
            assert!(!d.env_resync_deferred);
            assert_eq!(d.env.rows.len(), 2, "c-b dropped, c-a and draft kept");
            assert!(d.env.rows.iter().all(|r| r.id != "c-b"));
            let stored_now = env_label::labels(d.s.extra.get(SETTING_KEY));
            assert!(env_label::find(&stored_now, "c-b").is_none());

            // Saving another env change afterwards must not resurrect c-b.
            d.env_toggle_builtin("staging".into(), false, cx);
            d.flush(cx);
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while dialog.read_with(cx, |d, _| d.writes.is_busy()) {
            assert!(std::time::Instant::now() < deadline);
            cx.run_until_parked();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        let persisted = svc.store().settings().unwrap();
        let labels = env_label::labels(persisted.extra.get(SETTING_KEY));
        assert!(
            env_label::find(&labels, "c-b").is_none(),
            "subsequent env_save must not resurrect externally deleted c-b"
        );

        // Failed write (WriteFinish::Reconcile) must also reconcile deferred external env_label
        // edits/deletes into self.env.rows before overwriting self.s.
        let seq2 = dialog.update(cx, |d, _| d.writes.begin());
        let renamed_val = env_label::to_setting(&stored(&[row("c-a", "Alpha2", "#112233")]));
        svc.store()
            .update_settings(|s| {
                s.extra.insert(SETTING_KEY.to_string(), renamed_val.clone());
            })
            .unwrap();
        let renamed_settings = svc.store().settings().unwrap();
        cx.update(|_, app| {
            app.set_global(crate::app::SettingsGlobal(std::sync::Arc::new(
                renamed_settings.clone(),
            )));
        });
        cx.run_until_parked();
        dialog.update(cx, |d, cx| {
            assert!(d.env_resync_deferred);
            d.finish_tracked_write(seq2, true, Some(renamed_settings), cx);
        });
        cx.run_until_parked();
        dialog.read_with(cx, |d, cx| {
            assert!(!d.env_resync_deferred);
            let ca = d.env.rows.iter().find(|r| r.id == "c-a").expect("c-a kept");
            assert_eq!(
                ca.name.read(cx).text(),
                "Alpha2",
                "reconcile after failed write must update unmodified env rows"
            );
        });
    }
}
