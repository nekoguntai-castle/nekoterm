//! The "Profiles" section of Settings: the list (new, rename, duplicate, delete with a question,
//! reorder), the default profile, and the values of the selected profile.
//!
//! The list is never kept here: it is the app's `ProfilesGlobal`, which the root replaces after
//! every profile event and settings change, so a change made anywhere (an import, another
//! action here) shows up. Every action goes to the store; a refusal (name taken, invalid name, a
//! limit) is shown inline next to the control that caused it. The seven profile-scoped keys
//! (`Scope::Profile` in the settings registry) are shown with the registry's titles, kinds and
//! limits; a key the profile does not set shows the Settings value as "Inherited from Settings"
//! and "Use global value" removes the profile's own value.

use super::SettingsDialog;
use crate::app::{AppRequest, ConfirmSpec, DialogKind, ProfilesGlobal, with_store};
use crate::ui::display::display_text;
use crate::ui::number::{NumberEvent, NumberField};
use crate::ui::palette::{Palette, hsla};
use crate::ui::scale::{R_CONTROL, T_BODY, T_CAPTION};
use crate::ui::select::{Select, SelectEvent, SelectOption};
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::widgets::{
    ButtonKind, button, checkbox, focus_ring, focus_ring_edge, form_row, message, section_title,
    segment, segmented,
};
use gpui::{
    AnyElement, AppContext, Context, Div, ElementId, Entity, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, StatefulInteractiveElement, Styled, Subscription,
    Task, Window, canvas, div, px,
};
use nekoterm_store::Error as StoreError;
use nekoterm_store::profiles::{MAX_NAME_CHARS, MAX_PROFILES, Profile, Values};
use nekoterm_store::quick_commands::Move;
use nekoterm_store::settings::AppSettings;
use nekoterm_store::settings_registry::{self as registry, Kind, SettingInfo};
use serde_json::{Value, json};
use std::time::Duration;

/// The profile-scoped keys in the order the page shows them. A test keeps this equal to the
/// registry's `Scope::Profile` keys, so a key added there is noticed here.
pub const PROFILE_KEYS: &[&str] = &[
    "theme_id",
    "font_family",
    "font_size",
    "ui.font_ligatures",
    "cursor_style",
    "cursor_blink",
    "scrollback_lines",
    "copy_on_select",
    "ui.window_opacity",
    "ui.window_backdrop",
    "ui.bg_image",
    "ui.bg_image_fit",
    "ui.bg_image_position",
    "ui.bg_image_dim",
    "ui.min_contrast",
    "ui.tab_tint",
    "ui.env_label",
];

/// The value of the "no default profile" entry of the default selector.
const NO_DEFAULT: &str = "";

// ===================================================================== pure logic

/// Where a profile's value for one key stands.
#[derive(Clone, Debug, PartialEq)]
pub enum RowState {
    /// The profile sets it (a valid value).
    Set(Value),
    /// The profile does not set it; the Settings value applies (carried).
    Inherited(Value),
    /// The profile holds a value that is not valid here (written by another build, or edited
    /// by hand); the resolver skips it, so the Settings value applies (carried).
    Ignored(Value, String),
}

impl RowState {
    /// The value the tab gets.
    pub fn effective(&self) -> &Value {
        match self {
            RowState::Set(v) | RowState::Inherited(v) | RowState::Ignored(v, _) => v,
        }
    }

    /// Whether "Use global value" has something to remove.
    pub fn can_clear(&self) -> bool {
        !matches!(self, RowState::Inherited(_))
    }
}

/// A blank font family or theme means "not set here", as the resolver reads it.
fn is_blank(key: &str, v: &Value) -> bool {
    matches!(key, "font_family" | "theme_id") && v.as_str().is_some_and(|s| s.trim().is_empty())
}

/// What a profile that sets nothing for `info` gets from Settings: the stored value, or the
/// setting's default when nothing is stored (an absent `ui.*` key). The opacity also counts a
/// see-through material stored by an earlier build.
fn inherited_value(info: &SettingInfo, global: &AppSettings) -> Value {
    if info.key == crate::bg_effect::OPACITY_KEY {
        return json!(crate::bg_effect::opacity(global));
    }
    let v = info.stored_value(global);
    if v.is_null() {
        info.default.effective_json()
    } else {
        v
    }
}

/// Whether a tab with this profile is solid (opacity 100%), which turns the effect choice off.
pub fn profile_is_solid(profile: &Profile, global: &AppSettings) -> bool {
    crate::bg_effect::opacity(
        &nekoterm_store::profiles::resolve(global, Some(profile), &Default::default()).values,
    ) >= crate::bg_effect::SOLID
}

/// Where the profile's value for `info` stands. Whether a value is used is the store's decision
/// (`nekoterm_store::profiles::skipped_in_profile`, the list the resolver's skipping comes from),
/// so this page cannot show a value as set that the resolver ignores.
pub fn row_state(info: &SettingInfo, profile: &Profile, global: &AppSettings) -> RowState {
    row_state_in(
        info,
        profile,
        global,
        &nekoterm_store::profiles::skipped_in_profile(profile),
    )
}

/// [`row_state`] with the profile's skipped list already in hand: ask the store once per draw,
/// not once per row.
pub fn row_state_in(
    info: &SettingInfo,
    profile: &Profile,
    global: &AppSettings,
    skipped: &[nekoterm_store::profiles::SkippedValue],
) -> RowState {
    let inherited = inherited_value(info, global);
    match profile.values.get(info.key) {
        None | Some(Value::Null) => RowState::Inherited(inherited),
        Some(v) if is_blank(info.key, v) => RowState::Inherited(inherited),
        Some(v) => match skipped.iter().find(|s| s.key == info.key) {
            Some(s) => RowState::Ignored(inherited, s.reason.clone()),
            None => RowState::Set(v.clone()),
        },
    }
}

/// Which layer a Settings page row stands for, as tabs see it. Settings rows always edit the
/// global value; for a profile-scoped key the default profile (what local tabs and bookmarks
/// without a profile of their own use) can set its own value on top, and then an edit here does
/// not change what those tabs get.
#[derive(Clone, Debug, PartialEq)]
pub enum EditLayer {
    /// Nothing between this row and a new local tab: an edit here is what those tabs get.
    Global,
    /// The default profile sets this key (`value`, valid, in force), so it overrides the edit.
    UnderDefaultProfile { profile: String, value: Value },
}

/// [`DefaultLayer::edit_layer`] from a settings value and profile list (tests).
#[cfg(test)]
fn edit_layer(key: &str, global: &AppSettings, profiles: &[Profile]) -> EditLayer {
    DefaultLayer::of(global, profiles).map_or(EditLayer::Global, |d| d.edit_layer(key, global))
}

/// The default profile with the resolver's skip list for it, worked out once per draw of the
/// Settings window so each row only looks up its key.
#[derive(Clone, Debug)]
pub struct DefaultLayer {
    profile: Profile,
    skipped: Vec<nekoterm_store::profiles::SkippedValue>,
}

impl DefaultLayer {
    /// `None` when there is no default profile, or it is not in `profiles` (deleted).
    pub fn of(global: &AppSettings, profiles: &[Profile]) -> Option<Self> {
        let id = global.default_profile_id.as_deref()?;
        let profile = profiles.iter().find(|p| p.id == id)?.clone();
        let skipped = nekoterm_store::profiles::skipped_in_profile(&profile);
        Some(Self { profile, skipped })
    }

    /// The [`EditLayer`] of the Settings row for `key`. Uses the registry's `Scope::Profile` and
    /// [`row_state_in`] (the resolver's own skip list), so a value the resolver ignores is not
    /// reported as overriding.
    pub fn edit_layer(&self, key: &str, global: &AppSettings) -> EditLayer {
        let Some(info) = registry::find(key) else {
            return EditLayer::Global;
        };
        if !info.scopes.contains(&registry::Scope::Profile) {
            return EditLayer::Global;
        }
        match row_state_in(info, &self.profile, global, &self.skipped) {
            RowState::Set(value) => EditLayer::UnderDefaultProfile {
                profile: self.profile.name.clone(),
                value,
            },
            RowState::Inherited(_) | RowState::Ignored(..) => EditLayer::Global,
        }
    }

    /// The default profile's name when it sets the opacity, the effect or the picture for local
    /// tabs: the Style tiles and the rows under them then edit only the Settings value.
    pub fn sets_look(&self, global: &AppSettings) -> Option<String> {
        [
            crate::bg_effect::OPACITY_KEY,
            crate::bg_effect::EFFECT_KEY,
            crate::bg_image::KEY,
        ]
        .into_iter()
        .any(|k| {
            matches!(
                self.edit_layer(k, global),
                EditLayer::UnderDefaultProfile { .. }
            )
        })
        .then(|| self.profile.name.clone())
    }
}

/// The line a Settings row shows for [`EditLayer::UnderDefaultProfile`]; `shown` is the
/// profile's value as a person reads it ([`describe_value`]).
pub fn layer_note(layer: &EditLayer, shown: &str) -> Option<String> {
    match layer {
        EditLayer::Global => None,
        EditLayer::UnderDefaultProfile { profile, .. } => Some(format!(
            "The default profile \"{}\" sets this ({shown}) for local tabs and bookmarks without a profile of their own. A change here edits the Settings value, used only where no profile sets it.",
            display_text(profile, 40)
        )),
    }
}

/// The line under the Style tiles when the default profile sets the look for local tabs.
pub fn look_note(profile: &str) -> String {
    format!(
        "The default profile \"{}\" sets the look (opacity, effect or picture) for local tabs and bookmarks without a profile of their own. The tiles and rows here change the Settings value, used only where no profile sets it.",
        display_text(profile, 40)
    )
}
fn number_text(f: f64) -> String {
    if f.fract() == 0.0 && f.abs() < 1e15 {
        format!("{}", f as i64)
    } else {
        format!("{f}")
    }
}

/// A value as a person reads it ("14 pt", "Beam", "On", a theme's name).
pub fn describe_value(
    info: &SettingInfo,
    v: &Value,
    theme_name: &dyn Fn(&str) -> Result<String, String>,
    env_label_name: &dyn Fn(&str) -> Option<String>,
) -> String {
    let text = match (info.kind, v) {
        (Kind::Bool, Value::Bool(b)) => (if *b { "On" } else { "Off" }).to_string(),
        (Kind::Choice(choices), Value::String(s)) => choices
            .iter()
            .find(|c| c.value == s)
            .map_or_else(|| s.clone(), |c| c.label.to_string()),
        (Kind::Int { .. } | Kind::Float { .. }, Value::Number(n)) => {
            let t = number_text(n.as_f64().unwrap_or(0.0));
            match info.key {
                "font_size" => format!("{t} pt"),
                "scrollback_lines" => format!("{t} lines"),
                "ui.window_opacity" | "ui.bg_image_dim" => format!("{t}%"),
                _ => t,
            }
        }
        (_, Value::String(s)) => match info.key {
            "theme_id" => match theme_name(s) {
                Ok(n) => n,
                Err(fallback) => format!("Theme not found (uses {fallback})"),
            },
            "ui.bg_image" | "ui.tab_tint" | "ui.env_label" if s.trim().is_empty() => {
                "none".to_string()
            }
            "ui.env_label" => env_label_name(s)
                .or_else(|| {
                    nekoterm_store::env_label::builtins()
                        .into_iter()
                        .find(|l| l.id == *s)
                        .map(|l| l.name)
                })
                .unwrap_or_else(|| format!("Unknown label ({s})")),
            "font_family" if s.trim().is_empty() || s == "monospace" => {
                "automatic (best installed monospace)".to_string()
            }
            _ => s.clone(),
        },
        (_, other) => other.to_string(),
    };
    display_text(&text, 60)
}

/// The line under a row.
pub fn status_text(
    info: &SettingInfo,
    state: &RowState,
    theme_name: &dyn Fn(&str) -> Result<String, String>,
    env_label_name: &dyn Fn(&str) -> Option<String>,
) -> String {
    let shown = describe_value(info, state.effective(), theme_name, env_label_name);
    match state {
        RowState::Set(v) => {
            let missing =
                info.key == "theme_id" && v.as_str().is_some_and(|id| theme_name(id).is_err());
            if missing {
                format!("Set by this profile. {shown}")
            } else {
                "Set by this profile".to_string()
            }
        }
        RowState::Inherited(_) => format!("Inherited from Settings: {shown}"),
        RowState::Ignored(_, reason) => format!(
            "Not in force: the stored value is not valid here ({reason}) and is ignored. Uses Settings: {shown}"
        ),
    }
}

/// Smallest and largest number a field takes, from the registry (the range the window offers,
/// else the storage range).
pub fn number_bounds(info: &SettingInfo) -> (f64, f64) {
    if let Some(r) = info.ui_range {
        return r;
    }
    match info.kind {
        Kind::Int { min, max } => (min as f64, max as f64),
        Kind::Float { min, max } => (min, max),
        _ => (0.0, 0.0),
    }
}

/// The ids in the order after moving `id` one place; `None` when it is not in the list or is
/// already at that end.
pub fn move_in_order(ids: &[String], id: &str, dir: Move) -> Option<Vec<String>> {
    let i = ids.iter().position(|x| x == id)?;
    let j = match dir {
        Move::Up => i.checked_sub(1)?,
        Move::Down => (i + 1 < ids.len()).then_some(i + 1)?,
        Move::Top => (i > 0).then_some(0)?,
        Move::Bottom => (i + 1 < ids.len()).then_some(ids.len() - 1)?,
    };
    let mut out = ids.to_vec();
    let moved = out.remove(i);
    out.insert(j, moved);
    Some(out)
}

/// The question before a profile is deleted. `users` is how many bookmarks name it (`None`: it
/// could not be counted).
pub fn delete_message(name: &str, users: Option<usize>, is_default: bool) -> String {
    let who = match users {
        Some(0) => "No bookmark uses it.".to_string(),
        Some(1) => "1 bookmark uses it and will use the default profile (or the Settings values when there is none) instead.".to_string(),
        Some(n) => format!("{n} bookmarks use it and will use the default profile (or the Settings values when there is none) instead."),
        None => "Bookmarks that use it will use the default profile (or the Settings values) instead; they could not be counted.".to_string(),
    };
    let mut m = format!("Delete the profile \"{name}\"? {who}");
    if is_default {
        m.push_str(" It is the default profile, so local tabs go back to the Settings values.");
    }
    m
}

/// A free name for a copy: "Name (copy)", then "Name (copy 2)" ... Trimmed so the result fits
/// the name limit.
pub fn copy_name(name: &str, taken: &[&str]) -> String {
    let is_taken = |n: &str| taken.iter().any(|t| t.to_lowercase() == n.to_lowercase());
    let build = |suffix: String| {
        let room = MAX_NAME_CHARS.saturating_sub(suffix.chars().count());
        let base: String = name.chars().take(room).collect();
        format!("{}{suffix}", base.trim_end())
    };
    let first = build(" (copy)".to_string());
    if !is_taken(&first) {
        return first;
    }
    for n in 2.. {
        let c = build(format!(" (copy {n})"));
        if !is_taken(&c) {
            return c;
        }
    }
    first
}

/// The values a copy of a profile starts with: the same layer checks a write applies, so a
/// value the original keeps but that is not valid here (written by another build) is left out
/// and cannot make the copy fail.
pub fn copy_values(src: &Values) -> Values {
    let mut v = src.clone();
    let mut warnings = Vec::new();
    nekoterm_store::profiles::sanitize_layer(
        nekoterm_store::settings_registry::Scope::Profile,
        &mut v,
        "profile",
        &mut warnings,
    );
    v
}

/// Text for a store error on a profile action: names the limit or the clash.
pub fn error_text(e: &StoreError) -> String {
    match e {
        StoreError::AlreadyExists {
            kind: "profile", ..
        } => "A profile with that name already exists (names are compared without regard to case)."
            .to_string(),
        StoreError::Invalid(m) => {
            let mut s = m.clone();
            if let Some(c) = s.get_mut(0..1) {
                c.make_ascii_uppercase();
            }
            s
        }
        other => crate::app::describe_store_error(other),
    }
}

/// Shown when the profile being renamed or duplicated was deleted elsewhere.
const PROFILE_DELETED_MSG: &str = "That profile was deleted.";

/// What the name box is for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NameEdit {
    New,
    Rename(String),
    Duplicate(String),
}

/// Whether an active inline name edit still has its target profile in `list` (`None` and
/// `NameEdit::New` have no target profile, so they stay valid).
fn edit_target_exists(editing: Option<&NameEdit>, list: &[Profile]) -> bool {
    match editing {
        Some(NameEdit::Rename(id) | NameEdit::Duplicate(id)) => list.iter().any(|p| p.id == *id),
        Some(NameEdit::New) | None => true,
    }
}

/// Copyable values of the source profile for `NameEdit::Duplicate`, or an error when it was
/// deleted before Save ran.
fn duplicate_source_values(list: &[Profile], id: &str) -> Result<Values, String> {
    list.iter()
        .find(|p| p.id == id)
        .map(|p| copy_values(&p.values))
        .ok_or_else(|| PROFILE_DELETED_MSG.into())
}

/// The selection after the list changed: kept when it still exists, else the first.
pub fn selection_after_reload(cur: Option<&str>, list: &[Profile]) -> Option<String> {
    cur.filter(|c| list.iter().any(|p| p.id == *c))
        .map(str::to_string)
        .or_else(|| list.first().map(|p| p.id.clone()))
}

/// Resolve the active selection when `ProfilesGlobal` updates: promote `pending_select` as soon
/// as the list contains it, otherwise keep waiting for it while ensuring `selected` stays valid.
pub fn resolve_selection_on_list_change(
    selected: Option<&str>,
    pending_select: &mut Option<String>,
    list: &[Profile],
) -> Option<String> {
    if let Some(pending) = pending_select.as_deref()
        && list.iter().any(|p| p.id == pending)
    {
        return pending_select.take();
    }
    selection_after_reload(selected, list)
}

/// The registry entries of the page, in page order.
pub fn profile_infos() -> Vec<&'static SettingInfo> {
    PROFILE_KEYS
        .iter()
        .filter_map(|k| registry::find(k))
        .collect()
}

// ======================================================================== state
/// Typed values not written yet, for one profile. A batch belongs to the profile it was typed
/// for: a value for another profile starts a new batch and hands back the old one.
#[derive(Default, Debug)]
pub struct Pending {
    for_id: Option<String>,
    writes: Vec<(&'static str, Option<Value>)>,
}

pub type Batch = (String, Vec<(&'static str, Option<Value>)>);

impl Pending {
    pub fn has(&self, key: &str) -> bool {
        self.writes.iter().any(|(k, _)| *k == key)
    }

    /// Add a write (`None` removes the key). Returns the batch that was waiting for another
    /// profile, which the caller must write first.
    pub fn add(&mut self, id: &str, key: &'static str, value: Option<Value>) -> Option<Batch> {
        let old = if self.for_id.as_deref() != Some(id) {
            self.take()
        } else {
            None
        };
        self.for_id = Some(id.to_string());
        self.writes.retain(|(k, _)| *k != key);
        self.writes.push((key, value));
        old
    }

    /// Everything waiting, leaving nothing behind (`None` when nothing waits).
    pub fn take(&mut self) -> Option<Batch> {
        let id = self.for_id.take();
        let writes = std::mem::take(&mut self.writes);
        match id {
            Some(id) if !writes.is_empty() => Some((id, writes)),
            _ => None,
        }
    }

    /// Forget what waits for this profile (it was deleted: writing would only fail).
    pub fn discard_for(&mut self, id: &str) {
        if self.for_id.as_deref() == Some(id) {
            self.for_id = None;
            self.writes.clear();
        }
    }
}

/// May a widget be refilled from the stored value? Always when forced (the selection changed,
/// or the store refused a write); otherwise never while it has the keyboard or holds text that
/// does not parse yet (the user is on the way to a valid number), and never while a typed value
/// for it waits to be written.
pub fn may_refill(force: bool, focused: bool, parses: bool, waiting: bool) -> bool {
    force || (!focused && parses && !waiting)
}

/// An on/off value of profile `id` right now: a click not yet in the profile list, else what the
/// list says (`listed`), else off.
fn bool_now(
    clicked: &std::collections::HashMap<(String, &'static str), bool>,
    id: &str,
    key: &'static str,
    listed: impl FnOnce() -> Option<bool>,
) -> bool {
    clicked
        .get(&(id.to_string(), key))
        .copied()
        .or_else(listed)
        .unwrap_or(false)
}

/// The store refused a write: the clicks made so far are not what is stored.
fn forget_clicks(clicked: &mut std::collections::HashMap<(String, &'static str), bool>) {
    clicked.clear();
}

pub struct ProfilesUi {
    pub selected: Option<String>,
    /// Newly created/duplicated profile ID waiting for `ProfilesGlobal` to include it.
    pub pending_select: Option<String>,
    /// On/off values clicked here and not yet in the profile list (the list follows the store
    /// write by an event): a second click flips this value, not the one the row was drawn with.
    /// Cleared when the list changes.
    pub bool_clicked: std::collections::HashMap<(String, &'static str), bool>,
    pub editing: Option<NameEdit>,
    pub edit_err: Option<String>,
    pub msg: Option<(bool, String)>,
    pub name: Entity<TextField>,
    pub default_sel: Entity<Select>,
    pub font: Entity<Select>,
    pub theme: Entity<Select>,
    pub size: Entity<NumberField>,
    pub scrollback: Entity<NumberField>,
    /// Which profile the value widgets were last filled for (they are refilled when it changes).
    synced_for: Option<String>,
    /// The (id, name) pairs the default selector was built from.
    default_opts: Vec<(String, String)>,
    pending: Pending,
    /// The (id, name) pairs the theme choice was built from.
    theme_opts: Vec<(String, String)>,
    flush_task: Option<Task<()>>,
    /// Guards profile create/rename/duplicate store writes against duplicate submissions.
    pub saving_name: crate::ui::in_flight::InFlight,
    /// Numbers name-editor sessions so a save completing after Cancel/reopen cannot corrupt a newer edit.
    pub edit_checks: crate::bg_image::Latest,
    /// Numbers profile picture picker/check requests so stale results cannot apply to another
    /// profile or overwrite a newer choice.
    pub image_checks: crate::bg_image::Latest,
    pub _subs: Vec<Subscription>,
}

fn select_opts(items: impl Iterator<Item = (String, String)>) -> Vec<SelectOption> {
    items.map(|(v, l)| SelectOption::new(v, l)).collect()
}

/// The value the Settings page stores for "choose the best installed monospace font".
const AUTO_FONT: &str = "monospace";

/// The installed families, after an "Automatic" entry for the default value, so a row that
/// inherits it shows a choice and not an empty box.
pub fn font_options(fonts: &[String]) -> Vec<SelectOption> {
    std::iter::once(SelectOption::new(
        AUTO_FONT,
        "Automatic (best installed monospace)",
    ))
    .chain(
        fonts
            .iter()
            .filter(|f| f.as_str() != AUTO_FONT)
            .map(|f| SelectOption::new(f.clone(), f.clone())),
    )
    .collect()
}

impl ProfilesUi {
    pub fn new(
        s: &AppSettings,
        fonts: &[String],
        p: Palette,
        window: &Window,
        cx: &mut Context<SettingsDialog>,
    ) -> ProfilesUi {
        let name = cx.new(|cx| {
            TextField::new("profile-name", cx)
                .placeholder("a short name")
                .with_max_chars(MAX_NAME_CHARS)
        });
        let default_sel = cx.new(|cx| {
            let mut sel = Select::new(
                select_opts(
                    [(NO_DEFAULT.to_string(), "No default profile".to_string())].into_iter(),
                ),
                Some(NO_DEFAULT.to_string()),
                p,
                cx,
            );
            sel.set_width(px(260.0));
            sel
        });
        let font =
            cx.new(|cx| Select::new(font_options(fonts), Some(s.font_family.clone()), p, cx));
        let theme = cx.new(|cx| {
            Select::new(
                select_opts(
                    crate::app::themes(cx)
                        .iter()
                        .map(|t| (t.id.clone(), t.name.clone())),
                ),
                Some(s.theme_id.clone()),
                p,
                cx,
            )
        });
        let bounds = |k: &str| registry::find(k).map_or((0.0, 0.0), number_bounds);
        let (smin, smax) = bounds("font_size");
        let (bmin, bmax) = bounds("scrollback_lines");
        let size = cx.new(|cx| {
            NumberField::new(
                "profile-size",
                f64::from(s.font_size),
                smin,
                smax,
                1.0,
                true,
                cx,
            )
        });
        let scrollback = cx.new(|cx| {
            NumberField::new(
                "profile-scrollback",
                f64::from(s.scrollback_lines),
                bmin,
                bmax,
                1000.0,
                true,
                cx,
            )
        });

        let mut subs: Vec<Subscription> = Vec::new();
        subs.push(cx.subscribe(
            &name,
            |this: &mut SettingsDialog, _f, ev: &FieldEvent, cx| match ev {
                FieldEvent::Submit => this.pf_save_name(cx),
                FieldEvent::Cancel => this.pf_cancel_edit(cx),
                FieldEvent::Changed => {
                    this.pf.edit_err = None;
                    cx.notify();
                }
            },
        ));
        subs.push(cx.subscribe(
            &default_sel,
            |this: &mut SettingsDialog, _s, ev: &SelectEvent, cx| {
                let SelectEvent::Changed(id) = ev;
                this.pf_set_default((!id.is_empty()).then(|| id.clone()), cx);
            },
        ));
        subs.push(cx.subscribe(
            &font,
            |this: &mut SettingsDialog, _s, ev: &SelectEvent, cx| {
                let SelectEvent::Changed(v) = ev;
                this.pf_queue("font_family", Some(json!(v)), true, cx);
            },
        ));
        subs.push(cx.subscribe(
            &theme,
            |this: &mut SettingsDialog, _s, ev: &SelectEvent, cx| {
                let SelectEvent::Changed(v) = ev;
                this.pf_queue("theme_id", Some(json!(v)), true, cx);
            },
        ));
        for (field, key) in [(&size, "font_size"), (&scrollback, "scrollback_lines")] {
            subs.push(cx.subscribe(
                field,
                move |this: &mut SettingsDialog, n, ev: &NumberEvent, cx| match ev {
                    NumberEvent::Changed => {
                        if let Some(v) = n.read(cx).value(cx) {
                            let json = if key == "font_size" {
                                json!(v)
                            } else {
                                json!(v as i64)
                            };
                            this.pf_queue(key, Some(json), false, cx);
                        }
                    }
                    NumberEvent::Submit => this.pf_flush(cx),
                    NumberEvent::Cancel => this.close(cx),
                },
            ));
        }
        // The list is the app's snapshot: when it is replaced, the page follows.
        subs.push(cx.observe_global_in::<ProfilesGlobal>(
            window,
            |this: &mut SettingsDialog, window, cx| this.pf_list_changed(window, cx),
        ));

        ProfilesUi {
            selected: None,
            pending_select: None,
            bool_clicked: Default::default(),
            editing: None,
            edit_err: None,
            msg: None,
            name,
            default_sel,
            font,
            theme,
            size,
            scrollback,
            synced_for: None,
            default_opts: Vec::new(),
            pending: Pending::default(),
            theme_opts: Vec::new(),
            flush_task: None,
            saving_name: Default::default(),
            edit_checks: Default::default(),
            image_checks: Default::default(),
            _subs: subs,
        }
    }

    pub fn push_palette(&self, p: Palette, cx: &mut Context<SettingsDialog>) {
        self.name.update(cx, |f, _| f.set_palette(p));
        for s in [&self.default_sel, &self.font, &self.theme] {
            s.update(cx, |s, _| s.set_palette(p));
        }
        for n in [&self.size, &self.scrollback] {
            n.update(cx, |n, cx| n.set_palette(p, cx));
        }
    }
}

// ===================================================================== behaviour

impl SettingsDialog {
    fn pf_list(&self, cx: &gpui::App) -> std::sync::Arc<Vec<Profile>> {
        crate::app::profiles(cx)
    }

    /// Work out the default profile and its skip list once for this draw (rows only look up keys).
    pub(super) fn refresh_default_layer(&mut self, cx: &gpui::App) {
        self.default_layer = DefaultLayer::of(&self.s, &self.pf_list(cx));
    }

    /// The note a Settings page row for `key` shows when the default profile overrides it
    /// (`default_layer`, refreshed at the start of each draw by [`Self::refresh_default_layer`]).
    pub(super) fn row_layer_note(&self, key: &str, cx: &gpui::App) -> Option<String> {
        let layer = self.default_layer.as_ref()?.edit_layer(key, &self.s);
        let EditLayer::UnderDefaultProfile { value, .. } = &layer else {
            return None;
        };
        let info = registry::find(key)?;
        let names = Self::pf_theme_name(cx);
        let labels = nekoterm_store::env_label::labels(
            self.s.extra.get(nekoterm_store::env_label::SETTING_KEY),
        );
        let env_names =
            |id: &str| nekoterm_store::env_label::find(&labels, id).map(|l| l.name.clone());
        layer_note(&layer, &describe_value(info, value, &names, &env_names))
    }

    fn pf_selected_profile(&self, cx: &gpui::App) -> Option<Profile> {
        let id = self.pf.selected.as_deref()?;
        self.pf_list(cx).iter().find(|p| p.id == id).cloned()
    }

    /// The on/off value of `info` in the selected profile right now: a click made here that the
    /// list has not caught up with, else what the list says.
    fn pf_bool_now(&self, info: &'static SettingInfo, cx: &gpui::App) -> bool {
        let Some(id) = self.pf.selected.as_deref() else {
            return false;
        };
        let listed = || {
            let profile = self.pf_selected_profile(cx)?;
            let global = crate::app::settings(cx);
            let skipped = nekoterm_store::profiles::skipped_in_profile(&profile);
            row_state_in(info, &profile, &global, &skipped)
                .effective()
                .as_bool()
        };
        bool_now(&self.pf.bool_clicked, id, info.key, listed)
    }

    fn pf_theme_name(cx: &gpui::App) -> impl Fn(&str) -> Result<String, String> {
        let themes = crate::app::themes(cx);
        move |id: &str| match themes.iter().find(|t| t.id == id) {
            Some(t) => Ok(t.name.clone()),
            None => Err(crate::appearance::find_theme(&themes, id).name.clone()),
        }
    }

    /// Keep the selection valid and the value widgets in step with the list.
    pub(super) fn pf_list_changed(&mut self, window: &Window, cx: &mut Context<Self>) {
        let list = self.pf_list(cx);
        self.pf.bool_clicked.clear();
        let next = resolve_selection_on_list_change(
            self.pf.selected.as_deref(),
            &mut self.pf.pending_select,
            &list,
        );
        if next != self.pf.selected {
            self.pf.image_checks.next();
            self.pf.selected = next;
            self.pf.synced_for = None;
        }
        if !edit_target_exists(self.pf.editing.as_ref(), &list) {
            self.pf.editing = None;
            self.pf.edit_err = None;
            self.pf.edit_checks.next();
            self.pf.msg = Some((false, PROFILE_DELETED_MSG.into()));
        }
        self.pf_sync_widgets(false, Some(window), cx);
        cx.notify();
    }

    /// Fill the value widgets from the selected profile (the Settings value where it sets none).
    /// With `force` all of them. Otherwise a widget is refilled only when it may be
    /// ([`may_refill`]): not while it has the keyboard, holds text that does not parse yet, or has
    /// a typed value waiting to be written.
    fn pf_sync_widgets(&mut self, force: bool, window: Option<&Window>, cx: &mut Context<Self>) {
        let Some(profile) = self.pf_selected_profile(cx) else {
            self.pf.synced_for = None;
            return;
        };
        let force = force || self.pf.synced_for.as_deref() != Some(profile.id.as_str());
        self.pf.synced_for = Some(profile.id.clone());
        let global = crate::app::settings(cx);
        let skipped = nekoterm_store::profiles::skipped_in_profile(&profile);
        for info in profile_infos() {
            let waiting = self.pf.pending.has(info.key);
            let state = row_state_in(info, &profile, &global, &skipped);
            let v = state.effective().clone();
            match info.key {
                "font_family" | "theme_id" => {
                    let t = v.as_str().unwrap_or_default().to_string();
                    let sel = if info.key == "font_family" {
                        &self.pf.font
                    } else {
                        &self.pf.theme
                    };
                    if !may_refill(force, false, true, waiting) {
                        continue;
                    }
                    sel.update(cx, |s, cx| {
                        if s.selected() != Some(t.as_str()) {
                            s.set_selected(Some(&t), cx)
                        }
                    });
                }
                "font_size" | "scrollback_lines" => {
                    let Some(f) = v.as_f64() else { continue };
                    let field = if info.key == "font_size" {
                        self.pf.size.clone()
                    } else {
                        self.pf.scrollback.clone()
                    };
                    let focused = window
                        .is_some_and(|w| field.read(cx).focus_handle(cx).contains_focused(w, &*cx));
                    let parses = field.read(cx).value(cx).is_some();
                    if !may_refill(force, focused, parses, waiting) {
                        continue;
                    }
                    field.update(cx, |n, cx| {
                        if n.value(cx) != Some(f) {
                            n.set_value(f, cx)
                        }
                    });
                }
                _ => {}
            }
        }
    }

    fn pf_error(&mut self, text: String, cx: &mut Context<Self>) {
        self.pf.msg = Some((false, text));
        cx.notify();
    }

    /// A value for the selected profile from a background control: sliders wait a moment (a drag
    /// is many values), everything else is written now.
    pub(super) fn pf_set_value(
        &mut self,
        key: &'static str,
        v: Option<Value>,
        cx: &mut Context<Self>,
    ) {
        let slider = matches!(key, "ui.window_opacity" | "ui.bg_image_dim");
        self.pf_queue(key, v, !slider, cx);
    }

    pub(super) fn pf_show_error(&mut self, text: String, cx: &mut Context<Self>) {
        self.pf_error(text, cx);
    }

    // ---------------------------------------------------------------- selection

    /// Select a profile. A name edit in progress is for the profile that was selected, so it ends.
    fn pf_select(&mut self, id: Option<String>, cx: &mut Context<Self>) {
        self.pf_flush(cx);
        if self.pf.selected != id {
            self.pf.image_checks.next();
        }
        if self.pf.editing.take().is_some() {
            self.pf.edit_checks.next();
        }
        self.pf.pending_select = None;
        self.pf.selected = id;
        self.pf.edit_err = None;
        self.pf.msg = None;
        self.pf.synced_for = None;
        self.pf_sync_widgets(true, None, cx);
        cx.notify();
    }

    // ------------------------------------------------------------------ values

    /// A value for the selected profile: `immediate` writes now, else after a short pause (typing).
    fn pf_queue(
        &mut self,
        key: &'static str,
        value: Option<Value>,
        immediate: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = self.pf.selected.clone() else {
            return;
        };
        if let Some(old) = self.pf.pending.add(&id, key, value) {
            self.pf_write(old, cx);
        }
        self.pf.msg = None;
        if immediate {
            self.pf_flush(cx);
        } else {
            self.pf.flush_task = Some(cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(300))
                    .await;
                let _ = this.update(cx, |d, cx| d.pf_flush(cx));
            }));
        }
        cx.notify();
    }

    /// Write what is waiting, as one store call (one change event). Called when the dialog
    /// closes, so a value typed a moment before is not lost.
    pub(super) fn pf_flush(&mut self, cx: &mut Context<Self>) {
        self.pf.flush_task = None;
        if let Some(batch) = self.pf.pending.take() {
            self.pf_write(batch, cx);
        }
    }

    fn pf_write(&mut self, (id, writes): Batch, cx: &mut Context<Self>) {
        with_store(
            cx,
            move |svc| {
                svc.store()
                    .update_profile_values(&id, |m: &mut Values| {
                        for (k, v) in &writes {
                            match v {
                                Some(v) => {
                                    m.insert((*k).to_string(), v.clone());
                                }
                                None => {
                                    m.remove(*k);
                                }
                            }
                        }
                    })
                    .map(|_| ())
                    .map_err(|e| error_text(&e))
            },
            |this, r, cx| {
                if let Some(Err(e)) = r {
                    // The store refused (a limit, a value out of range): show why and put the
                    // widgets back to what is stored.
                    // What was clicked is not what is stored: the next click flips the stored one.
                    forget_clicks(&mut this.pf.bool_clicked);
                    this.pf_error(e, cx);
                    this.pf_sync_widgets(true, None, cx);
                }
            },
        );
    }

    /// "Use global value": remove the profile's own value.
    fn pf_use_global(&mut self, key: &'static str, cx: &mut Context<Self>) {
        if key == crate::bg_image::KEY {
            self.pf.image_checks.next();
        }
        self.pf_queue(key, None, true, cx);
        // Show the Settings value in the widget now (the list follows with the event).
        let Some(profile) = self.pf_selected_profile(cx) else {
            return;
        };
        let global = crate::app::settings(cx);
        let mut copy = profile;
        copy.values.remove(key);
        if let Some(info) = registry::find(key) {
            let v = row_state(info, &copy, &global).effective().clone();
            match key {
                "font_family" => {
                    let t = v.as_str().unwrap_or_default().to_string();
                    self.pf
                        .font
                        .update(cx, |s, cx| s.set_selected(Some(&t), cx));
                }
                "theme_id" => {
                    let t = v.as_str().unwrap_or_default().to_string();
                    self.pf
                        .theme
                        .update(cx, |s, cx| s.set_selected(Some(&t), cx));
                }
                "font_size" => {
                    if let Some(f) = v.as_f64() {
                        self.pf.size.update(cx, |n, cx| n.set_value(f, cx));
                    }
                }
                "scrollback_lines" => {
                    if let Some(f) = v.as_f64() {
                        self.pf.scrollback.update(cx, |n, cx| n.set_value(f, cx));
                    }
                }
                _ => {}
            }
        }
    }

    // ------------------------------------------------------------------ default

    fn pf_set_default(&mut self, id: Option<String>, cx: &mut Context<Self>) {
        with_store(
            cx,
            move |svc| {
                svc.store()
                    .set_default_profile(id.as_deref())
                    .map_err(|e| error_text(&e))
            },
            |this, r, cx| match r {
                Some(Ok(())) => {
                    this.pf.msg = Some((true, "Default profile changed.".into()));
                    cx.notify();
                }
                Some(Err(e)) => this.pf_error(e, cx),
                None => {}
            },
        );
    }

    // -------------------------------------------------------------- name editor

    fn pf_begin_edit(&mut self, what: NameEdit, window: &mut Window, cx: &mut Context<Self>) {
        let list = self.pf_list(cx);
        let text = match &what {
            NameEdit::New => String::new(),
            NameEdit::Rename(id) => list
                .iter()
                .find(|p| p.id == *id)
                .map(|p| p.name.clone())
                .unwrap_or_default(),
            NameEdit::Duplicate(id) => {
                let taken: Vec<&str> = list.iter().map(|p| p.name.as_str()).collect();
                list.iter()
                    .find(|p| p.id == *id)
                    .map(|p| copy_name(&p.name, &taken))
                    .unwrap_or_default()
            }
        };
        self.pf.name.update(cx, |f, cx| {
            f.set_text(&text, cx);
            f.select_all(cx);
        });
        self.pf.edit_checks.next();
        self.pf.editing = Some(what);
        self.pf.edit_err = None;
        self.pf.msg = None;
        self.pf.name.update(cx, |f, _| f.focus(window));
        cx.notify();
    }

    pub(super) fn pf_cancel_edit(&mut self, cx: &mut Context<Self>) {
        if self.pf.editing.take().is_some() {
            self.pf.edit_checks.next();
            self.pf.edit_err = None;
            cx.notify();
        }
    }

    pub(super) fn pf_escape(&mut self, cx: &mut Context<Self>) -> bool {
        if self.pf.editing.is_some() {
            self.pf_cancel_edit(cx);
            return true;
        }
        false
    }

    fn pf_save_name(&mut self, cx: &mut Context<Self>) {
        if self.pf.saving_name.is_running() {
            return;
        }
        let Some(what) = self.pf.editing.clone() else {
            return;
        };
        if !self.pf.saving_name.begin() {
            return;
        }
        cx.notify();
        let edit_tok = self.pf.edit_checks.current();
        let name = self.pf.name.read(cx).text().to_string();
        let list = self.pf_list(cx);
        let source_values = match &what {
            NameEdit::Duplicate(id) => Some(duplicate_source_values(&list, id)),
            _ => None,
        };
        with_store(
            cx,
            move |svc| {
                let s = svc.store();
                match &what {
                    NameEdit::New => s
                        .create_profile(&name, Values::new())
                        .map_err(|e| error_text(&e)),
                    NameEdit::Rename(id) => s.rename_profile(id, &name).map_err(|e| error_text(&e)),
                    NameEdit::Duplicate(_) => match source_values {
                        Some(Ok(values)) => {
                            s.create_profile(&name, values).map_err(|e| error_text(&e))
                        }
                        Some(Err(e)) => Err(e),
                        None => Err(PROFILE_DELETED_MSG.into()),
                    },
                }
            },
            move |this, r, cx| {
                this.pf.saving_name.finish();
                let same_edit = this.pf.edit_checks.is_current(edit_tok);
                match r {
                    Some(Ok(p)) => {
                        if same_edit {
                            this.pf.editing = None;
                            this.pf.edit_err = None;
                            let id = p.id.clone();
                            this.pf_select(Some(id.clone()), cx);
                            if !this.pf_list(cx).iter().any(|x| x.id == id) {
                                this.pf.pending_select = Some(id);
                            }
                            this.pf.msg = Some((true, "Saved.".into()));
                            cx.notify();
                        } else {
                            cx.notify();
                        }
                    }
                    Some(Err(e)) => {
                        if same_edit && this.pf.editing.is_some() {
                            this.pf.edit_err = Some(e);
                        } else {
                            this.toast(
                                crate::ui::toast::ToastLevel::Error,
                                format!("Could not save profile: {e}"),
                                cx,
                            );
                        }
                        cx.notify();
                    }
                    None => cx.notify(),
                }
            },
        );
    }

    // ------------------------------------------------------------ move, delete

    fn pf_move(&mut self, dir: Move, cx: &mut Context<Self>) {
        let Some(id) = self.pf.selected.clone() else {
            return;
        };
        let ids: Vec<String> = self.pf_list(cx).iter().map(|p| p.id.clone()).collect();
        let Some(order) = move_in_order(&ids, &id, dir) else {
            return;
        };
        with_store(
            cx,
            move |svc| {
                svc.store()
                    .reorder_profiles(&order)
                    .map_err(|e| error_text(&e))
            },
            |this, r, cx| {
                if let Some(Err(e)) = r {
                    this.pf_error(e, cx);
                }
            },
        );
    }

    /// Count the bookmarks that name the profile, then ask.
    fn pf_ask_delete(&mut self, cx: &mut Context<Self>) {
        let Some(p) = self.pf_selected_profile(cx) else {
            return;
        };
        let (id, name) = (p.id.clone(), display_text(&p.name, 60));
        let is_default =
            crate::app::settings(cx).default_profile_id.as_deref() == Some(p.id.as_str());
        let id2 = id.clone();
        with_store(
            cx,
            move |svc| {
                svc.store().list_bookmarks().ok().map(|l| {
                    l.iter()
                        .filter(|b| b.profile_id.as_deref() == Some(id2.as_str()))
                        .count()
                })
            },
            move |this, r, cx| {
                let Some(users) = r else { return };
                let ids: Vec<String> = this.pf_list(cx).iter().map(|p| p.id.clone()).collect();
                let me = cx.entity();
                let id = id.clone();
                cx.emit(AppRequest::Open(DialogKind::Confirm(ConfirmSpec {
                    title: "Delete profile".into(),
                    message: delete_message(&name, users, is_default),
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
                        let (id, ids) = (id.clone(), ids.clone());
                        me.update(cx, |d, cx| d.pf_delete(id, ids, cx));
                    }),
                })));
            },
        );
    }

    fn pf_delete(&mut self, id: String, ids: Vec<String>, cx: &mut Context<Self>) {
        let next = super::quick_commands::selection_after_delete(&ids, &id);
        let id2 = id.clone();
        with_store(
            cx,
            move |svc| svc.store().delete_profile(&id2).map_err(|e| error_text(&e)),
            move |this, r, cx| match r {
                Some(Ok(rep)) => {
                    // Whatever was typed for it can only fail now, selected or not.
                    this.pf.pending.discard_for(&id);
                    if this.pf.selected.as_deref() == Some(id.as_str()) {
                        this.pf_select(next, cx);
                    }
                    this.pf.msg = Some((
                        true,
                        format!(
                            "Deleted. {} bookmark(s) no longer name a profile.",
                            rep.bookmarks_cleared
                        ),
                    ));
                    cx.notify();
                }
                Some(Err(e)) => this.pf_error(e, cx),
                None => {}
            },
        );
    }

    /// Keys on the list: Up / Down select, Alt+Up / Alt+Down move, Enter renames, Delete asks.
    fn pf_list_key(
        &mut self,
        ev: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let m = ev.keystroke.modifiers;
        if m.control || m.platform || m.shift {
            return false;
        }
        let key = ev.keystroke.key.as_str();
        match (key, m.alt) {
            ("up", true) => self.pf_move(Move::Up, cx),
            ("down", true) => self.pf_move(Move::Down, cx),
            ("up", false) | ("down", false) => {
                let list = self.pf_list(cx);
                let i = self
                    .pf
                    .selected
                    .as_deref()
                    .and_then(|s| list.iter().position(|p| p.id == s))
                    .unwrap_or(0);
                let j = if key == "up" {
                    i.saturating_sub(1)
                } else {
                    (i + 1).min(list.len().saturating_sub(1))
                };
                let id = list.get(j).map(|p| p.id.clone());
                self.pf_select(id, cx);
            }
            ("enter", false) => {
                if let Some(id) = self.pf.selected.clone() {
                    self.pf_begin_edit(NameEdit::Rename(id), window, cx);
                }
            }
            ("delete", false) => self.pf_ask_delete(cx),
            _ => return false,
        }
        true
    }

    // ===================================================================== render

    /// A row of this page that search can open: highlighted for a moment and scrolled into view.
    fn pf_hl_row(&self, key: &'static str, content: impl IntoElement, p: &Palette) -> Div {
        let hl = self.highlight == Some(key);
        let mut row = div()
            .relative()
            .rounded(px(R_CONTROL))
            .border_1()
            .border_color(if hl {
                hsla(p.accent)
            } else {
                gpui::transparent_black()
            })
            .child(content);
        if hl && self.scroll_to.get() == Some(key) {
            let pending = self.scroll_to.clone();
            let handle = self.scroll.clone();
            row = row.child(
                canvas(
                    move |bounds, window, _cx| {
                        if pending.get() == Some(key) {
                            pending.set(None);
                            crate::ui::scroll::ensure_visible(&handle, bounds);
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

    pub(super) fn render_profiles(&mut self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let list = self.pf_list(cx);
        // The selection follows the list (the first render, or after a change elsewhere), while
        // preserving `pending_select` across async `ProfilesGlobal` updates.
        let sel = resolve_selection_on_list_change(
            self.pf.selected.as_deref(),
            &mut self.pf.pending_select,
            &list,
        );
        if sel != self.pf.selected {
            self.pf.image_checks.next();
            self.pf.selected = sel;
            self.pf.synced_for = None;
        }
        if self.pf.synced_for.is_none() && self.pf.selected.is_some() {
            self.pf_sync_widgets(true, None, cx);
        }
        self.pf_refresh_default_select(&list, cx);
        self.pf_refresh_theme_select(cx);
        // A pack picture in the selected profile says whether it is downloaded: look once.
        if !self.bg.pack.probed
            && list.iter().any(|p| {
                self.pf.selected.as_deref() == Some(p.id.as_str())
                    && p.values
                        .get(crate::bg_image::KEY)
                        .and_then(|v| v.as_str())
                        .is_some_and(|v| crate::bg_pack::id_of(v).is_some())
            })
        {
            self.bg_pack_probe(None, cx);
        }

        let global = crate::app::settings(cx);
        let default_id = global.default_profile_id.clone();
        let n = list.len();
        let pos = self
            .pf
            .selected
            .as_deref()
            .and_then(|s| list.iter().position(|x| x.id == s));
        let has_sel = pos.is_some();

        // ---- the list
        let mut rows = div().flex().flex_col().gap(px(1.0));
        if list.is_empty() {
            rows = rows.child(
                div()
                    .py(px(8.0))
                    .text_size(px(T_BODY))
                    .text_color(hsla(p.text_dim))
                    .child("No profiles yet. Create one, then pick it in a bookmark's Profile field or make it the default."),
            );
        }
        for pr in list.iter() {
            let id = pr.id.clone();
            let on = self.pf.selected.as_deref() == Some(pr.id.as_str());
            let is_default = default_id.as_deref() == Some(pr.id.as_str());
            let mut row = div()
                .id(ElementId::Name(format!("profile-{}", pr.id).into()))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .px(px(8.0))
                .py(px(4.0))
                .rounded(px(R_CONTROL))
                .border_1()
                .border_color(hsla(p.raised))
                .bg(hsla(if on { p.selected } else { p.raised }))
                .text_color(hsla(if on { p.selected_text } else { p.text }))
                .tab_index(0)
                .cursor_pointer()
                .on_click(cx.listener(move |this, _e, _w, cx| this.pf_select(Some(id.clone()), cx)))
                .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                    if this.pf_list_key(ev, window, cx) {
                        cx.stop_propagation();
                    }
                }))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .text_size(px(T_BODY))
                        .child(display_text(&pr.name, 80)),
                );
            if is_default {
                row = row.child(
                    div()
                        .text_size(px(T_CAPTION))
                        .text_color(hsla(if on { p.selected_text } else { p.accent_fg }))
                        .child("default"),
                );
            }
            rows = rows.child(focus_ring_edge(row, p));
        }

        let buttons = div()
            .flex()
            .flex_wrap()
            .gap(px(8.0))
            .py(px(6.0))
            .child(button(
                "profile-new",
                "New",
                ButtonKind::Primary,
                n < MAX_PROFILES,
                p,
                cx.listener(|this, _e, window, cx| this.pf_begin_edit(NameEdit::New, window, cx)),
            ))
            .child(button(
                "profile-rename",
                "Rename",
                ButtonKind::Secondary,
                has_sel,
                p,
                cx.listener(|this, _e, window, cx| {
                    if let Some(id) = this.pf.selected.clone() {
                        this.pf_begin_edit(NameEdit::Rename(id), window, cx);
                    }
                }),
            ))
            .child(button(
                "profile-duplicate",
                "Duplicate",
                ButtonKind::Secondary,
                has_sel && n < MAX_PROFILES,
                p,
                cx.listener(|this, _e, window, cx| {
                    if let Some(id) = this.pf.selected.clone() {
                        this.pf_begin_edit(NameEdit::Duplicate(id), window, cx);
                    }
                }),
            ))
            .child(button(
                "profile-up",
                "Move up",
                ButtonKind::Secondary,
                pos.is_some_and(|i| i > 0),
                p,
                cx.listener(|this, _e, _w, cx| this.pf_move(Move::Up, cx)),
            ))
            .child(button(
                "profile-down",
                "Move down",
                ButtonKind::Secondary,
                pos.is_some_and(|i| i + 1 < n),
                p,
                cx.listener(|this, _e, _w, cx| this.pf_move(Move::Down, cx)),
            ))
            .child(button(
                "profile-delete",
                "Delete",
                ButtonKind::Danger,
                has_sel,
                p,
                cx.listener(|this, _e, _w, cx| this.pf_ask_delete(cx)),
            ));

        let mut c = div()
            .flex()
            .flex_col()
            .child(self.pf_hl_row(
                "profiles",
                super::search::title_with_sync_caption(
                    section_title("Profiles", p),
                    super::sync_tag::SyncedPage::Profiles,
                    p,
                ),
                p,
            ))
            .child(
                div()
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.text_dim))
                    .pb(px(6.0))
                    .child("A profile is a named set of terminal settings. A bookmark can use one (Profile field in its editor); local tabs and bookmarks that name none use the default profile. A setting a profile does not set follows Settings. Up / Down select, Alt+Up / Alt+Down move, Enter renames, Delete deletes."),
            )
            .child(self.pf_hl_row("profiles.manage", div().flex().flex_col().child(rows).child(buttons), p));

        if self.pf.editing.is_some() {
            c = c.child(self.pf_render_name_editor(p, cx));
        }
        if let Some((ok, m)) = &self.pf.msg {
            c = c.child(message(m.clone(), if *ok { p.ok } else { p.danger }));
        }

        // ---- the default
        c = c.child(self.pf_hl_row(
            "profiles.default",
            form_row(
                "Default profile",
                Some("local tabs, and bookmarks with no profile".into()),
                self.pf.default_sel.clone(),
                p,
            ),
            p,
        ));

        // ---- the values of the selected profile
        let mut values = div().flex().flex_col();
        match self.pf_selected_profile(cx) {
            None => {
                values = values.child(message(
                    "Select or create a profile to edit its settings.",
                    p.text_dim,
                ));
            }
            Some(profile) => {
                values = values.child(section_title(
                    format!("Settings in \"{}\"", display_text(&profile.name, 40)),
                    p,
                ));
                let skipped = nekoterm_store::profiles::skipped_in_profile(&profile);
                for info in profile_infos() {
                    values =
                        values.child(self.pf_value_row(info, &profile, &global, &skipped, p, cx));
                }
            }
        }
        c.child(self.pf_hl_row("profiles.values", values, p))
    }

    /// Keep the theme choice's options in step with the installed themes (a theme added,
    /// renamed or deleted on the Appearance page).
    fn pf_refresh_theme_select(&mut self, cx: &mut Context<Self>) {
        let opts: Vec<(String, String)> = crate::app::themes(cx)
            .iter()
            .map(|t| (t.id.clone(), t.name.clone()))
            .collect();
        if opts == self.pf.theme_opts {
            return;
        }
        let o = select_opts(opts.iter().cloned());
        self.pf.theme.update(cx, |s, cx| s.set_options(o, cx));
        self.pf.theme_opts = opts;
        // The kept choice may have just become valid (or invalid): show what the profile holds.
        self.pf.synced_for = None;
        self.pf_sync_widgets(true, None, cx);
    }
    /// Keep the default selector's options and choice in step with the list and the settings.
    fn pf_refresh_default_select(&mut self, list: &[Profile], cx: &mut Context<Self>) {
        let opts: Vec<(String, String)> = list
            .iter()
            .map(|p| (p.id.clone(), display_text(&p.name, 60)))
            .collect();
        if opts != self.pf.default_opts {
            let items = [(NO_DEFAULT.to_string(), "No default profile".to_string())]
                .into_iter()
                .chain(opts.iter().cloned());
            let o = select_opts(items);
            self.pf.default_sel.update(cx, |s, cx| s.set_options(o, cx));
            self.pf.default_opts = opts;
        }
        let want = crate::app::settings(cx)
            .default_profile_id
            .clone()
            .filter(|id| list.iter().any(|p| p.id == *id))
            .unwrap_or_else(|| NO_DEFAULT.to_string());
        self.pf.default_sel.update(cx, |s, cx| {
            if s.selected() != Some(want.as_str()) {
                s.set_selected(Some(&want), cx)
            }
        });
    }

    fn pf_render_name_editor(&mut self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let title = match &self.pf.editing {
            Some(NameEdit::Rename(_)) => "Rename profile",
            Some(NameEdit::Duplicate(_)) => "Duplicate profile",
            _ => "New profile",
        };
        let mut c = div()
            .flex()
            .flex_col()
            .child(form_row(title, None, self.pf.name.clone(), p));
        if let Some(e) = &self.pf.edit_err {
            c = c.child(message(e.clone(), p.danger));
        }
        c.child(
            div()
                .flex()
                .gap(px(8.0))
                .py(px(6.0))
                .child(button(
                    "profile-name-save",
                    "Save",
                    ButtonKind::Primary,
                    !self.pf.saving_name.is_running(),
                    p,
                    cx.listener(|this, _e, _w, cx| this.pf_save_name(cx)),
                ))
                .child(button(
                    "profile-name-cancel",
                    "Cancel",
                    ButtonKind::Secondary,
                    true,
                    p,
                    cx.listener(|this, _e, _w, cx| this.pf_cancel_edit(cx)),
                )),
        )
    }

    /// One value row, built from the registry entry: its title, the control its kind needs, the
    /// "inherited" or "set" line and "Use global value".
    fn pf_value_row(
        &self,
        info: &'static SettingInfo,
        profile: &Profile,
        global: &AppSettings,
        skipped: &[nekoterm_store::profiles::SkippedValue],
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let state = row_state_in(info, profile, global, skipped);
        let key = info.key;
        let control: AnyElement = match (key, info.kind) {
            (k, _) if super::background::is_profile_bg_key(k) => self
                .pf_bg_control(info, &state, profile_is_solid(profile, global), p, cx)
                .unwrap_or_else(|| div().into_any_element()),
            ("font_family", _) => self.pf.font.clone().into_any_element(),
            ("theme_id", _) => self.pf.theme.clone().into_any_element(),
            ("font_size", _) => self.pf.size.clone().into_any_element(),
            ("scrollback_lines", _) => self.pf.scrollback.clone().into_any_element(),
            (_, Kind::Choice(choices)) => {
                let cur = state.effective().as_str().unwrap_or_default().to_string();
                let segs: Vec<crate::ui::widgets::Seg> = choices
                    .iter()
                    .map(|c| {
                        let value = c.value;
                        segment(
                            ElementId::Name(format!("pf-{key}-{value}").into()),
                            c.label,
                            cur == value,
                            p,
                            cx.listener(move |this, _e, _w, cx| {
                                this.pf_queue(key, Some(json!(value)), true, cx)
                            }),
                        )
                    })
                    .collect();
                segmented(ElementId::Name(format!("pf-{key}").into()), p, segs).into_any_element()
            }
            (_, Kind::Bool) => {
                let on = state.effective().as_bool().unwrap_or(false);
                checkbox(
                    ElementId::Name(format!("pf-{key}").into()),
                    if on { "On" } else { "Off" },
                    on,
                    true,
                    p,
                    cx.listener(move |this, _e, _w, cx| {
                        let Some(id) = this.pf.selected.clone() else {
                            return;
                        };
                        let next = !this.pf_bool_now(info, cx);
                        this.pf.bool_clicked.insert((id, key), next);
                        this.pf_queue(key, Some(json!(next)), true, cx)
                    }),
                )
                .into_any_element()
            }
            _ => div().into_any_element(),
        };
        let names = Self::pf_theme_name(cx);
        let labels = nekoterm_store::env_label::labels(
            global.extra.get(nekoterm_store::env_label::SETTING_KEY),
        );
        let env_names =
            |id: &str| nekoterm_store::env_label::find(&labels, id).map(|l| l.name.clone());
        let status = status_text(info, &state, &names, &env_names);
        let mut col = div().flex().flex_col().gap(px(3.0)).child(control);
        let mut line = div().flex().flex_row().items_center().gap(px(8.0)).child(
            div()
                .text_size(px(T_CAPTION))
                .text_color(hsla(match state {
                    RowState::Set(_) => p.accent_fg,
                    RowState::Inherited(_) => p.text_dim,
                    RowState::Ignored(..) => p.warn,
                }))
                .child(status),
        );
        if state.can_clear() {
            line = line.child(focus_ring(
                div()
                    .id(ElementId::Name(format!("pf-clear-{key}").into()))
                    .px(px(6.0))
                    .py(px(1.0))
                    .rounded(px(R_CONTROL))
                    .border_1()
                    .border_color(gpui::transparent_black())
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.accent_fg))
                    .cursor_pointer()
                    .tab_index(0)
                    .on_click(cx.listener(move |this, _e, _w, cx| this.pf_use_global(key, cx)))
                    .child("Use global value"),
                p,
            ));
        }
        col = col.child(line);
        form_row(info.title, None, col, p)
    }
}

// ======================================================================== tests

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_store::settings_registry::Scope;

    fn profile(values: Value) -> Profile {
        Profile {
            id: "p".into(),
            name: "P".into(),
            sort_order: 0,
            values: values.as_object().cloned().unwrap_or_default(),
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn a_refused_write_does_not_leave_a_stale_click_behind() {
        use std::collections::HashMap;
        let mut clicked: HashMap<(String, &'static str), bool> = HashMap::new();
        // One click as the dialog makes it: flip what is there now, remember it.
        let click = |c: &mut HashMap<(String, &'static str), bool>, listed: bool| {
            let next = !bool_now(c, "p", "k", || Some(listed));
            c.insert(("p".to_string(), "k"), next);
            next
        };
        // Stored and drawn: off. Two quick clicks before the list follows: on, then off.
        assert!(click(&mut clicked, false));
        assert!(!click(&mut clicked, false));
        // The first write is refused; the box still shows what is stored (off). The next click
        // must turn it on, the opposite of what is drawn.
        assert!(click(&mut clicked, false));
        forget_clicks(&mut clicked);
        assert!(click(&mut clicked, false), "the click after a refusal");
    }

    fn info(k: &str) -> &'static SettingInfo {
        registry::find(k).expect("registry key")
    }

    fn no_themes(_: &str) -> Result<String, String> {
        Err("NekoTerm Dark".to_string())
    }

    fn no_env_labels(_: &str) -> Option<String> {
        None
    }

    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_default_profile_is_named_when_it_sets_the_look() {
        let sets = profile(json!({"ui.window_opacity": 60}));
        let other = profile(json!({"copy_on_select": true}));
        let with_default = AppSettings {
            default_profile_id: Some("p".into()),
            ..AppSettings::default()
        };
        let of = |p: &Profile, g: &AppSettings| {
            DefaultLayer::of(g, std::slice::from_ref(p)).and_then(|d| d.sets_look(g))
        };
        assert_eq!(of(&sets, &with_default).as_deref(), Some("P"));
        assert_eq!(of(&other, &with_default), None);
        assert_eq!(of(&sets, &AppSettings::default()), None);
        assert!(look_note("P").contains("\"P\"") && look_note("P").contains("Settings value"));
    }

    #[test]
    fn settings_rows_report_a_default_profile_override_and_only_then() {
        let p = profile(json!({"copy_on_select": true, "font_size": 99999.0}));
        let others = Profile {
            id: "q".into(),
            name: "Q".into(),
            values: json!({"copy_on_select": false})
                .as_object()
                .cloned()
                .unwrap_or_default(),
            ..p.clone()
        };
        let list = vec![others, p];
        let with_default = AppSettings {
            default_profile_id: Some("p".into()),
            ..AppSettings::default()
        };
        // The default profile sets copy_on_select: the Settings checkbox does not reach local tabs.
        assert_eq!(
            edit_layer("copy_on_select", &with_default, &list),
            EditLayer::UnderDefaultProfile {
                profile: "P".into(),
                value: json!(true)
            }
        );
        // Right-click is global only: the Mouse preset half that is never overridden.
        assert_eq!(
            edit_layer("ui.right_click", &with_default, &list),
            EditLayer::Global
        );
        // A value the resolver skips is not in force, so it does not override.
        assert_eq!(
            edit_layer("font_size", &with_default, &list),
            EditLayer::Global
        );
        // A key the default profile leaves alone, no default profile, a default that is gone.
        assert_eq!(
            edit_layer("cursor_style", &with_default, &list),
            EditLayer::Global
        );
        assert_eq!(
            edit_layer("copy_on_select", &AppSettings::default(), &list),
            EditLayer::Global
        );
        let gone = AppSettings {
            default_profile_id: Some("deleted".into()),
            ..AppSettings::default()
        };
        assert_eq!(
            edit_layer("copy_on_select", &gone, &list),
            EditLayer::Global
        );

        let note = layer_note(&edit_layer("copy_on_select", &with_default, &list), "On")
            .expect("an overridden row says so");
        assert!(
            note.contains("\"P\"") && note.contains("On") && note.contains("Settings value"),
            "{note}"
        );
        assert_eq!(layer_note(&EditLayer::Global, "On"), None);
    }

    #[test]
    fn the_page_shows_exactly_the_profile_scoped_keys() {
        let mut want: Vec<&str> = registry::all()
            .iter()
            .filter(|i| i.scopes.contains(&Scope::Profile))
            .map(|i| i.key)
            .collect();
        want.sort_unstable();
        let mut have: Vec<&str> = PROFILE_KEYS.to_vec();
        have.sort_unstable();
        assert_eq!(have, want);
        assert_eq!(profile_infos().len(), PROFILE_KEYS.len());
    }

    #[test]
    fn a_key_the_profile_does_not_set_is_inherited() {
        let g = AppSettings {
            font_size: 17.0,
            ..AppSettings::default()
        };
        let s = row_state(info("font_size"), &profile(json!({})), &g);
        assert_eq!(s, RowState::Inherited(json!(17.0)));
        assert!(!s.can_clear());
        assert_eq!(s.effective(), &json!(17.0));
    }

    #[test]
    fn a_key_the_profile_sets_is_set_and_can_be_cleared() {
        let g = AppSettings::default();
        let s = row_state(info("font_size"), &profile(json!({"font_size": 20.0})), &g);
        assert_eq!(s, RowState::Set(json!(20.0)));
        assert!(s.can_clear());
        assert_eq!(s.effective(), &json!(20.0));
    }

    #[test]
    fn a_blank_family_or_null_counts_as_not_set() {
        let g = AppSettings::default();
        let blank = row_state(
            info("font_family"),
            &profile(json!({"font_family": "  "})),
            &g,
        );
        assert!(matches!(blank, RowState::Inherited(_)));
        let null = row_state(info("font_size"), &profile(json!({"font_size": null})), &g);
        assert!(matches!(null, RowState::Inherited(_)));
    }

    #[test]
    fn a_value_that_is_not_valid_here_is_ignored_and_can_be_cleared() {
        let g = AppSettings::default();
        let s = row_state(
            info("font_size"),
            &profile(json!({"font_size": 99999.0})),
            &g,
        );
        assert!(matches!(s, RowState::Ignored(..)));
        assert!(s.can_clear());
        assert_eq!(s.effective(), &info("font_size").stored_value(&g));
        let wrong = row_state(
            info("cursor_style"),
            &profile(json!({"cursor_style": "star"})),
            &g,
        );
        assert!(matches!(wrong, RowState::Ignored(..)));
    }

    #[test]
    fn status_lines_name_the_source() {
        let g = AppSettings {
            font_size: 17.0,
            ..AppSettings::default()
        };
        let i = info("font_size");
        let inh = row_state(i, &profile(json!({})), &g);
        assert_eq!(
            status_text(i, &inh, &no_themes, &no_env_labels),
            "Inherited from Settings: 17 pt"
        );
        let set = row_state(i, &profile(json!({"font_size": 20.0})), &g);
        assert_eq!(
            status_text(i, &set, &no_themes, &no_env_labels),
            "Set by this profile"
        );
        let bad = row_state(i, &profile(json!({"font_size": 1e9})), &g);
        let line = status_text(i, &bad, &no_themes, &no_env_labels);
        assert!(
            line.contains("not valid here") && line.contains("it must be from"),
            "{line}"
        );
    }

    #[test]
    fn a_value_the_resolver_skips_is_never_shown_as_set() {
        // Passes the registry's type and range check but is too long for the resolver.
        let g = AppSettings::default();
        let long = "x".repeat(600);
        let p = profile(json!({"font_family": long}));
        let s = row_state(info("font_family"), &p, &g);
        assert!(matches!(s, RowState::Ignored(..)), "{s:?}");
        let skipped = nekoterm_store::profiles::skipped_in_profile(&p);
        assert!(skipped.iter().any(|k| k.key == "font_family"));
        assert!(!status_text(info("font_family"), &s, &no_themes, &no_env_labels).contains("xxxx"));
    }

    #[test]
    fn values_read_as_a_person_would() {
        let d = |k: &str, v: Value| describe_value(info(k), &v, &no_themes, &no_env_labels);
        assert_eq!(d("cursor_style", json!("beam")), "Beam");
        assert_eq!(d("cursor_blink", json!(true)), "On");
        assert_eq!(d("copy_on_select", json!(false)), "Off");
        assert_eq!(d("scrollback_lines", json!(10000)), "10000 lines");
        assert_eq!(d("font_size", json!(13.5)), "13.5 pt");
        assert_eq!(
            d("font_family", json!("monospace")),
            "automatic (best installed monospace)"
        );
        assert_eq!(d("font_family", json!("Fira Code")), "Fira Code");
        let names = |id: &str| {
            if id == "t1" {
                Ok("Nord".to_string())
            } else {
                Err("Dark".to_string())
            }
        };
        assert_eq!(
            describe_value(info("theme_id"), &json!("t1"), &names, &no_env_labels),
            "Nord"
        );
        assert_eq!(
            describe_value(info("theme_id"), &json!("gone"), &names, &no_env_labels),
            "Theme not found (uses Dark)",
            "an unknown theme says so and names the fallback"
        );
    }

    #[test]
    fn custom_env_label_names_resolve_instead_of_generic_text() {
        let labels = nekoterm_store::env_label::labels(Some(&json!([
            {"id": "c-qa", "name": "QA Cluster", "short": "QA", "color": "#22c55e", "badge": true}
        ])));
        let env_names =
            |id: &str| nekoterm_store::env_label::find(&labels, id).map(|l| l.name.clone());
        assert_eq!(
            describe_value(info("ui.env_label"), &json!("c-qa"), &no_themes, &env_names),
            "QA Cluster"
        );
        assert_eq!(
            describe_value(
                info("ui.env_label"),
                &json!("production"),
                &no_themes,
                &env_names
            ),
            "Production"
        );
        assert_eq!(
            describe_value(info("ui.env_label"), &json!(""), &no_themes, &env_names),
            "none"
        );
        let unknown = describe_value(
            info("ui.env_label"),
            &json!("c-missing"),
            &no_themes,
            &env_names,
        );
        assert_ne!(unknown, "one of your own labels");
        assert!(unknown.contains("c-missing"), "{unknown}");

        let mut g = AppSettings::default();
        g.extra.insert(
            nekoterm_store::env_label::SETTING_KEY.into(),
            json!([
                {"id": "c-qa", "name": "QA Cluster", "short": "QA", "color": "#22c55e", "badge": true}
            ]),
        );
        g.extra.insert("ui.env_label".into(), json!("c-qa"));
        let inh = row_state(info("ui.env_label"), &profile(json!({})), &g);
        assert_eq!(
            status_text(info("ui.env_label"), &inh, &no_themes, &env_names),
            "Inherited from Settings: QA Cluster"
        );
    }

    #[test]
    fn number_fields_take_the_registry_limits() {
        // Whatever the registry says (not a copy of its numbers): the window's range when it
        // has one, else the storage range.
        for k in ["font_size", "scrollback_lines"] {
            let i = info(k);
            let (lo, hi) = number_bounds(i);
            match (i.ui_range, i.kind) {
                (Some(r), _) => assert_eq!((lo, hi), r, "{k}"),
                (None, Kind::Int { min, max }) => assert_eq!((lo, hi), (min as f64, max as f64)),
                (None, Kind::Float { min, max }) => assert_eq!((lo, hi), (min, max)),
                _ => panic!("{k} is not a number"),
            }
            assert!(lo < hi, "{k}");
        }
    }

    #[test]
    fn typed_values_wait_per_profile_and_are_drained_by_the_flush() {
        let mut p = Pending::default();
        assert!(p.take().is_none(), "nothing waits");
        assert!(p.add("a", "font_size", Some(json!(18.0))).is_none());
        assert!(p.has("font_size") && !p.has("theme_id"));
        // A newer value for the same key replaces the older one.
        assert!(p.add("a", "font_size", Some(json!(19.0))).is_none());
        // A value for another profile hands back what waited for the first.
        let old = p.add("b", "theme_id", Some(json!("t")));
        assert_eq!(
            old,
            Some(("a".to_string(), vec![("font_size", Some(json!(19.0)))]))
        );
        // This is what closing the dialog writes: everything, once.
        let all = p.take();
        assert_eq!(
            all,
            Some(("b".to_string(), vec![("theme_id", Some(json!("t")))]))
        );
        assert!(p.take().is_none());
    }

    #[test]
    fn a_deleted_profile_loses_its_waiting_values_whatever_is_selected() {
        let mut p = Pending::default();
        p.add("a", "font_size", Some(json!(18.0)));
        p.discard_for("other");
        assert!(
            p.has("font_size"),
            "another profile's delete changes nothing"
        );
        p.discard_for("a");
        assert!(!p.has("font_size"));
        assert!(p.take().is_none());
    }

    #[test]
    fn a_widget_is_never_refilled_under_the_user() {
        // force, focused, parses, waiting
        assert!(
            may_refill(true, true, false, true),
            "a forced refill always happens"
        );
        assert!(may_refill(false, false, true, false));
        assert!(!may_refill(false, true, true, false), "it has the keyboard");
        assert!(
            !may_refill(false, false, false, false),
            "\"1\" on the way to \"18\""
        );
        assert!(!may_refill(false, false, true, true), "a typed value waits");
    }

    #[test]
    fn a_copy_leaves_out_values_that_are_not_valid_here() {
        let src =
            profile(json!({"font_size": 99999.0, "cursor_style": "beam", "theme_id": "x"})).values;
        let c = copy_values(&src);
        assert!(!c.contains_key("font_size"));
        assert_eq!(c.get("cursor_style"), Some(&json!("beam")));
        assert_eq!(c.get("theme_id"), Some(&json!("x")));
    }

    #[test]
    fn the_font_choice_starts_with_automatic_and_lists_each_family_once() {
        let o = font_options(&ids(&["Fira Code", "monospace"]));
        let values: Vec<&str> = o.iter().map(|x| x.value.as_str()).collect();
        assert_eq!(values, ["monospace", "Fira Code"]);
        assert!(o[0].label.starts_with("Automatic"));
    }

    #[test]
    fn a_theme_that_is_gone_says_so() {
        let i = info("theme_id");
        let g = AppSettings::default();
        let set = row_state(i, &profile(json!({"theme_id": "gone"})), &g);
        let s = status_text(i, &set, &no_themes, &no_env_labels);
        assert!(s.starts_with("Set by this profile."), "{s}");
        assert!(s.contains("Theme not found (uses NekoTerm Dark)"), "{s}");
        let inh = row_state(
            i,
            &profile(json!({})),
            &AppSettings {
                theme_id: "gone".into(),
                ..AppSettings::default()
            },
        );
        assert!(status_text(i, &inh, &no_themes, &no_env_labels).contains("Theme not found"));
    }
    #[test]
    fn moving_a_profile_swaps_it_with_its_neighbour() {
        let l = ids(&["a", "b", "c"]);
        assert_eq!(
            move_in_order(&l, "b", Move::Up),
            Some(ids(&["b", "a", "c"]))
        );
        assert_eq!(
            move_in_order(&l, "b", Move::Down),
            Some(ids(&["a", "c", "b"]))
        );
        assert_eq!(
            move_in_order(&l, "c", Move::Top),
            Some(ids(&["c", "a", "b"]))
        );
        assert_eq!(
            move_in_order(&l, "a", Move::Bottom),
            Some(ids(&["b", "c", "a"]))
        );
        assert_eq!(move_in_order(&l, "a", Move::Top), None);
        assert_eq!(move_in_order(&l, "a", Move::Up), None);
        assert_eq!(move_in_order(&l, "c", Move::Down), None);
        assert_eq!(move_in_order(&l, "zzz", Move::Up), None);
        assert_eq!(move_in_order(&[], "a", Move::Down), None);
    }

    #[test]
    fn the_delete_question_says_how_many_bookmarks_use_it() {
        let m = |u, d| delete_message("Work", u, d);
        assert!(m(Some(0), false).contains("No bookmark uses it."));
        assert!(m(Some(1), false).contains("1 bookmark uses it"));
        assert!(m(Some(7), false).contains("7 bookmarks use it"));
        assert!(m(None, false).contains("could not be counted"));
        assert!(!m(Some(2), false).contains("default profile, so"));
        assert!(m(Some(2), true).contains("It is the default profile"));
        assert!(m(Some(2), false).starts_with("Delete the profile \"Work\"?"));
    }

    #[test]
    fn a_copy_gets_a_free_name_within_the_limit() {
        assert_eq!(copy_name("Work", &[]), "Work (copy)");
        assert_eq!(copy_name("Work", &["work (copy)"]), "Work (copy 2)");
        assert_eq!(
            copy_name("Work", &["Work (copy)", "Work (copy 2)"]),
            "Work (copy 3)"
        );
        let long = "x".repeat(MAX_NAME_CHARS);
        let c = copy_name(&long, &[]);
        assert_eq!(c.chars().count(), MAX_NAME_CHARS);
        assert!(c.ends_with(" (copy)"));
    }

    #[test]
    fn store_errors_become_inline_text() {
        let clash = StoreError::AlreadyExists {
            kind: "profile",
            id: "x".into(),
        };
        assert!(error_text(&clash).contains("already exists"));
        let invalid = StoreError::Invalid("a profile needs a name".into());
        assert_eq!(error_text(&invalid), "A profile needs a name");
    }

    #[test]
    fn a_profile_at_full_opacity_is_solid_for_the_effect_pills() {
        let g = AppSettings::default();
        assert!(profile_is_solid(&profile(json!({})), &g));
        assert!(profile_is_solid(
            &profile(json!({"ui.window_opacity": 100})),
            &g
        ));
        assert!(!profile_is_solid(
            &profile(json!({"ui.window_opacity": 70})),
            &g
        ));
        // A profile that only picks an effect is still solid.
        assert!(profile_is_solid(
            &profile(json!({"ui.window_backdrop": "acrylic"})),
            &g
        ));
        let mut seen = AppSettings::default();
        seen.extra.insert("ui.window_opacity".into(), json!(60));
        assert!(!profile_is_solid(&profile(json!({})), &seen));
        assert!(profile_is_solid(
            &profile(json!({"ui.window_opacity": 100})),
            &seen
        ));
    }

    #[test]
    fn the_selection_survives_a_reload_or_falls_back_to_the_first() {
        let l = vec![profile(json!({})), {
            let mut q = profile(json!({}));
            q.id = "q".into();
            q
        }];
        assert_eq!(selection_after_reload(Some("q"), &l).as_deref(), Some("q"));
        assert_eq!(
            selection_after_reload(Some("gone"), &l).as_deref(),
            Some("p")
        );
        assert_eq!(selection_after_reload(None, &l).as_deref(), Some("p"));
        assert_eq!(selection_after_reload(Some("p"), &[]), None);
    }

    #[test]
    fn pending_select_waits_for_profiles_global_and_promotes_once_present() {
        let mut p1 = profile(json!({}));
        p1.id = "p1".into();
        let mut p2 = profile(json!({}));
        p2.id = "p2".into();

        let mut pending = Some("p2".to_string());
        // An earlier ProfilesGlobal update does not yet include p2: pending_select stays alive.
        let sel =
            resolve_selection_on_list_change(Some("p2"), &mut pending, std::slice::from_ref(&p1));
        assert_eq!(sel.as_deref(), Some("p1"));
        assert_eq!(pending.as_deref(), Some("p2"));

        // Once ProfilesGlobal includes p2, pending_select promotes and clears.
        let sel = resolve_selection_on_list_change(sel.as_deref(), &mut pending, &[p1, p2]);
        assert_eq!(sel.as_deref(), Some("p2"));
        assert_eq!(pending, None);
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn pf_save_name_preserves_saved_message_and_promotes_new_profile_across_global_race(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::super::{SettingsDialog, SettingsSection};
        use gpui::{VisualTestContext, size};

        let store = nekoterm_store::Store::open_in_memory().unwrap();
        let p1 = store.create_profile("Existing", Values::new()).unwrap();
        let svc = crate::app::Services::new(store);
        cx.update(|app| {
            app.set_global(svc.clone());
            app.set_global(ProfilesGlobal(std::sync::Arc::new(vec![p1.clone()])));
        });

        let (dialog, cx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            SettingsDialog::new(SettingsSection::Profiles, window, cx)
        });
        cx.simulate_resize(size(px(1000.0), px(640.0)));
        cx.run_until_parked();

        // Start creating a new profile and save it (before ProfilesGlobal includes it).
        cx.update(|window, app| {
            dialog.update(app, |d, cx| {
                d.pf_begin_edit(NameEdit::New, window, cx);
                d.pf.name.update(cx, |f, cx| f.set_text("Fresh", cx));
                d.pf_save_name(cx);
            });
        });
        cx.run_until_parked();

        let created = svc
            .store()
            .list_profiles()
            .unwrap()
            .into_iter()
            .find(|p| p.name == "Fresh")
            .expect("created profile");

        dialog.read_with(cx, |d, _| {
            assert_eq!(d.pf.msg, Some((true, "Saved.".into())));
            assert_eq!(d.pf.pending_select.as_deref(), Some(created.id.as_str()));
        });

        // Stale ProfilesGlobal without `created` arrives first.
        cx.update(|_, app| {
            app.set_global(ProfilesGlobal(std::sync::Arc::new(vec![p1.clone()])));
        });
        cx.run_until_parked();
        dialog.read_with(cx, |d, _| {
            assert_eq!(d.pf.pending_select.as_deref(), Some(created.id.as_str()));
            assert_eq!(d.pf.msg, Some((true, "Saved.".into())));
        });

        // Fresh ProfilesGlobal including `created` arrives next: selection promotes and sticks!
        cx.update(|_, app| {
            app.set_global(ProfilesGlobal(std::sync::Arc::new(vec![
                p1,
                created.clone(),
            ])));
        });
        cx.run_until_parked();
        dialog.read_with(cx, |d, _| {
            assert_eq!(d.pf.selected.as_deref(), Some(created.id.as_str()));
            assert_eq!(d.pf.pending_select, None);
            assert_eq!(d.pf.msg, Some((true, "Saved.".into())));
        });
    }

    #[test]
    fn duplicate_source_values_and_edit_target_exists_guard_against_deleted_profiles() {
        let p1 = profile(json!({"cursor_style": "beam"}));
        let list = vec![p1.clone()];

        assert!(edit_target_exists(None, &list));
        assert!(edit_target_exists(Some(&NameEdit::New), &list));
        assert!(edit_target_exists(
            Some(&NameEdit::Rename("p".into())),
            &list
        ));
        assert!(edit_target_exists(
            Some(&NameEdit::Duplicate("p".into())),
            &list
        ));
        assert!(!edit_target_exists(
            Some(&NameEdit::Rename("gone".into())),
            &list
        ));
        assert!(!edit_target_exists(
            Some(&NameEdit::Duplicate("gone".into())),
            &list
        ));

        let copied = duplicate_source_values(&list, "p").expect("existing source copies values");
        assert_eq!(copied.get("cursor_style"), Some(&json!("beam")));
        assert_eq!(
            duplicate_source_values(&list, "gone"),
            Err(PROFILE_DELETED_MSG.to_string())
        );
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn pf_list_changed_invalidates_editing_and_duplicate_refuses_missing_source(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::super::{SettingsDialog, SettingsSection};
        use gpui::{VisualTestContext, size};

        let store = nekoterm_store::Store::open_in_memory().unwrap();
        let p1 = store.create_profile("Keep", Values::new()).unwrap();
        let p2 = store.create_profile("Doomed", Values::new()).unwrap();
        let svc = crate::app::Services::new(store);
        cx.update(|app| {
            app.set_global(svc.clone());
            app.set_global(ProfilesGlobal(std::sync::Arc::new(vec![
                p1.clone(),
                p2.clone(),
            ])));
        });

        let (dialog, cx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            SettingsDialog::new(SettingsSection::Profiles, window, cx)
        });
        cx.simulate_resize(size(px(1000.0), px(640.0)));
        cx.run_until_parked();

        // Start renaming p2, then remove p2 externally via ProfilesGlobal.
        let tok_before = cx.update(|window, app| {
            dialog.update(app, |d, cx| {
                d.pf_begin_edit(NameEdit::Rename(p2.id.clone()), window, cx);
                d.pf.edit_checks.current()
            })
        });
        cx.update(|_, app| {
            app.set_global(ProfilesGlobal(std::sync::Arc::new(vec![p1.clone()])));
        });
        cx.run_until_parked();
        dialog.read_with(cx, |d, _| {
            assert_eq!(d.pf.editing, None);
            assert!(!d.pf.edit_checks.is_current(tok_before));
            assert_eq!(d.pf.msg, Some((false, PROFILE_DELETED_MSG.into())));
        });

        // If Duplicate somehow runs against a missing source id, pf_save_name must fail without
        // creating an empty profile.
        let count_before = svc.store().list_profiles().unwrap().len();
        cx.update(|window, app| {
            dialog.update(app, |d, cx| {
                d.pf_begin_edit(NameEdit::Duplicate("missing-id".into()), window, cx);
                d.pf.name.update(cx, |f, cx| f.set_text("Ghost Copy", cx));
                d.pf_save_name(cx);
            });
        });
        cx.run_until_parked();
        assert_eq!(
            svc.store().list_profiles().unwrap().len(),
            count_before,
            "missing source profile must not silently create an empty duplicate"
        );
        dialog.read_with(cx, |d, _| {
            assert_eq!(d.pf.edit_err.as_deref(), Some(PROFILE_DELETED_MSG));
        });
    }
}
