//! Window opacity and the effect behind a see-through window, as one decision.
//!
//! The owner's rule: opacity switches the effect on and off. At 100% the window is solid and the
//! chosen effect is only remembered; below 100% the chosen effect applies, or the next one that
//! this machine can provide. Everything here is pure (the platform answers arrive as a closure),
//! so the rules are tested without a window. Putting the result on the window is
//! `backdrop_setting`.
//!
//! Names: the interface says Solid, Translucent and Image for the look, and Blur or Wallpaper tint
//! for what shows behind a see-through window (Blur, Wallpaper tint or None). The system names
//! (Acrylic, Mica) appear only in tooltips. None (see-through, no material; `Effect::Clear`
//! inside) is not a look of its own: it is the third option of that choice, and what a
//! see-through window falls back to on a machine that can provide neither material.

use nekoterm_core::platform::backdrop::{Backdrop, TRANSPARENCY_OFF};
use nekoterm_store::Color;
use nekoterm_store::settings::AppSettings;

pub const OPACITY_KEY: &str = "ui.window_opacity";
/// The opacity of the sidebar, tabs, toolbar and status bar, apart from the terminal area (global).
pub const CHROME_OPACITY_KEY: &str = "ui.chrome_opacity";
pub const EFFECT_KEY: &str = crate::backdrop_setting::KEY;

pub const MIN_OPACITY: u8 = 10;
/// The lowest opacity of the sidebar, tabs, toolbar and status bar, apart from the window's.
/// Settings warns below the theme's `chrome_text_floor`, where their text can be hard to read
/// over a bright window.
pub const MIN_CHROME_OPACITY: u8 = 10;
pub const SOLID: u8 = 100;
/// Opacity a preset starts at when the window was solid.
pub const PRESET_OPACITY: u8 = 80;
/// What a material setting without an opacity (stored by an earlier build) meant: the terminal
/// fill was drawn at 85%.
pub const LEGACY_OPACITY: u8 = 85;
/// Set once the start-up migration has looked at the global settings.
pub const MIGRATED_KEY: &str = "appearance.migrated";

/// What shows below 100% opacity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    /// Blur of what is behind the window (Windows: Acrylic). The default.
    Blur,
    /// A soft tint from the desktop wallpaper (Windows: Mica).
    Tint,
    /// See-through with no material (shown as "None"). Also the fallback when neither material
    /// is supported.
    Clear,
}

impl Effect {
    /// The ones that can be picked, in display order.
    pub const PICKABLE: [Effect; 3] = [Effect::Blur, Effect::Tint, Effect::Clear];

    pub fn label(self) -> &'static str {
        match self {
            Effect::Blur => "Blur",
            Effect::Tint => "Wallpaper tint",
            Effect::Clear => "None",
        }
    }

    /// One line for the tooltip; the system names live here and nowhere else.
    pub fn tip(self) -> &'static str {
        match self {
            Effect::Blur => "Blurred view of what's behind the window (Acrylic).",
            Effect::Tint => {
                "Soft tint from your desktop wallpaper; doesn't show what's behind (Mica)."
            }
            Effect::Clear => "Plain see-through: no blur and no tint.",
        }
    }

    pub fn stored(self) -> &'static str {
        match self {
            Effect::Blur => "acrylic",
            Effect::Tint => "mica",
            Effect::Clear => "clear",
        }
    }

    /// The system material, when there is one.
    pub fn material(self) -> Option<Backdrop> {
        match self {
            Effect::Blur => Some(Backdrop::Acrylic),
            Effect::Tint => Some(Backdrop::Mica),
            Effect::Clear => None,
        }
    }

    /// The effects to try, best first: the wanted one, then the closest others.
    pub fn fallbacks(self) -> [Effect; 3] {
        match self {
            Effect::Blur => [Effect::Blur, Effect::Tint, Effect::Clear],
            Effect::Tint => [Effect::Tint, Effect::Blur, Effect::Clear],
            Effect::Clear => [Effect::Clear, Effect::Blur, Effect::Tint],
        }
    }
}

/// The stored text as an effect. Older values: `mica_alt` is Wallpaper tint; `none` (the old
/// "opaque") and anything unknown mean the default, Blur.
pub fn parse_effect(s: &str) -> Effect {
    match s {
        "mica" | "mica_alt" => Effect::Tint,
        "clear" => Effect::Clear,
        _ => Effect::Blur,
    }
}

pub fn chosen_effect(s: &AppSettings) -> Effect {
    s.extra
        .get(EFFECT_KEY)
        .and_then(|v| v.as_str())
        .map_or(Effect::Blur, parse_effect)
}

/// The window opacity in percent, 10 to 100: the stored value, else 100 (solid). This is read
/// from the resolved settings of a tab, so a profile that only picks an effect stays solid.
pub fn opacity(s: &AppSettings) -> u8 {
    percent(s, OPACITY_KEY, MIN_OPACITY)
}

/// The chrome opacity in percent, 10 to 100: the stored value (a lower one reads as 10), else 100
/// (solid).
pub fn chrome_opacity(s: &AppSettings) -> u8 {
    percent(s, CHROME_OPACITY_KEY, MIN_CHROME_OPACITY)
}

fn percent(s: &AppSettings, key: &str, min: u8) -> u8 {
    s.extra
        .get(key)
        .and_then(|v| v.as_i64())
        .map_or(SOLID, |v| v.clamp(i64::from(min), i64::from(SOLID)) as u8)
}

/// The lowest value the slider for this opacity key goes to.
pub fn min_for(key: &str) -> u8 {
    if key == CHROME_OPACITY_KEY {
        MIN_CHROME_OPACITY
    } else {
        MIN_OPACITY
    }
}

/// One-time start-up migration, on the GLOBAL settings only. An earlier build made the window
/// see-through at 85% whenever a material was stored without an opacity. So that nobody's window
/// turns solid (or their text colours change) after an update, such a setup gets that 85%
/// written down, and the minimum contrast it never had is kept off. Returns true when it changed
/// something (the caller writes the settings back). Runs once: the marker stays, so resetting the
/// opacity later means solid, as it does for everyone else.
pub fn migrate_legacy(s: &mut AppSettings) -> bool {
    if s.extra.contains_key(MIGRATED_KEY) {
        return false;
    }
    let had_material = matches!(
        s.extra.get(EFFECT_KEY).and_then(|v| v.as_str()),
        Some("mica" | "mica_alt" | "acrylic")
    );
    if had_material && !s.extra.contains_key(OPACITY_KEY) {
        s.extra
            .insert(OPACITY_KEY.into(), serde_json::json!(LEGACY_OPACITY));
        s.extra
            .entry(crate::readable::KEY.to_string())
            .or_insert_with(|| serde_json::json!("off"));
    }
    s.extra.insert(MIGRATED_KEY.into(), serde_json::json!(true));
    true
}
/// The same migration for an import. A file written by an earlier build can bring a material
/// without an opacity; the marker is already set here, so `migrate_legacy` would do nothing and
/// the window would turn solid. `before` is what the settings were before the import. Only a
/// material the import itself changed is touched. Returns true when it changed something.
pub fn migrate_imported(before: &AppSettings, after: &mut AppSettings) -> bool {
    let material = |s: &AppSettings| {
        s.extra
            .get(EFFECT_KEY)
            .and_then(|v| v.as_str())
            .filter(|v| matches!(*v, "mica" | "mica_alt" | "acrylic"))
            .map(str::to_owned)
    };
    let brought = material(after);
    if brought.is_none() || brought == material(before) || after.extra.contains_key(OPACITY_KEY) {
        return false;
    }
    after
        .extra
        .insert(OPACITY_KEY.into(), serde_json::json!(LEGACY_OPACITY));
    after
        .extra
        .entry(crate::readable::KEY.to_string())
        .or_insert_with(|| serde_json::json!("off"));
    true
}

/// How the window looks to the system.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Solid,
    /// See-through without a material.
    Clear,
    Material(Backdrop),
}

/// What the window should be: the mode, the opacity, and which effect is really used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan {
    pub mode: Mode,
    pub opacity: u8,
    pub wanted: Effect,
    /// The effect in use below 100%; `None` while solid.
    pub used: Option<Effect>,
}

impl Plan {
    /// Opacity of the terminal's background fill (1.0 when solid).
    pub fn alpha(&self) -> f32 {
        f32::from(self.opacity) / 100.0
    }

    #[cfg(test)]
    pub fn see_through(&self) -> bool {
        self.mode != Mode::Solid
    }

    /// True when the wanted effect could not be provided and another is used.
    pub fn substituted(&self) -> bool {
        self.used.is_some_and(|u| u != self.wanted)
    }
}

/// Decide the window. `support` says whether the system can provide a material (the platform
/// seam's `supported`); Clear needs nothing.
pub fn plan(opacity: u8, wanted: Effect, support: &dyn Fn(Backdrop) -> Result<(), String>) -> Plan {
    let opacity = opacity.clamp(MIN_OPACITY, SOLID);
    if opacity >= SOLID {
        return Plan {
            mode: Mode::Solid,
            opacity: SOLID,
            wanted,
            used: None,
        };
    }
    // The system setting "Transparency effects" is off: it draws neither material. Respect it:
    // the window stays solid rather than falling back to plain see-through.
    if wanted
        .material()
        .is_some_and(|m| support(m).err().as_deref() == Some(TRANSPARENCY_OFF))
    {
        return Plan {
            mode: Mode::Solid,
            opacity: SOLID,
            wanted,
            used: None,
        };
    }
    let used = wanted
        .fallbacks()
        .into_iter()
        .find(|e| e.material().is_none_or(|m| support(m).is_ok()))
        .unwrap_or(Effect::Clear);
    Plan {
        mode: used.material().map_or(Mode::Clear, Mode::Material),
        opacity,
        wanted,
        used: Some(used),
    }
}

/// Each pickable effect with the reason this machine cannot provide it, if any (for the disabled
/// state).
pub fn availability(
    support: &dyn Fn(Backdrop) -> Result<(), String>,
) -> Vec<(Effect, Option<String>)> {
    Effect::PICKABLE
        .iter()
        .map(|e| (*e, e.material().and_then(|m| support(m).err())))
        .collect()
}

/// True when this machine can provide at least one material (Blur or Wallpaper tint; None needs
/// nothing and does not count). Without one, see-through is plain and there is nothing to choose.
pub fn any_material(support: &dyn Fn(Backdrop) -> Result<(), String>) -> bool {
    availability(support)
        .iter()
        .any(|(e, why)| e.material().is_some() && why.is_none())
}

/// Whether the "behind the window" row is worth showing: a material can be provided, or one
/// could be but the user turned Windows "Transparency effects" off (the row stays so its options
/// say why they are disabled).
pub fn choice_visible(support: &dyn Fn(Backdrop) -> Result<(), String>) -> bool {
    any_material(support)
        || availability(support)
            .iter()
            .any(|(_, why)| why.as_deref() == Some(TRANSPARENCY_OFF))
}

/// The system's answer, from the platform seam.
pub fn system_support(b: Backdrop) -> Result<(), String> {
    nekoterm_core::platform::backdrop::supported(b).map_err(|u| u.reason)
}

/// The plan for these (resolved) settings on this machine.
pub fn plan_for(s: &AppSettings) -> Plan {
    plan(opacity(s), chosen_effect(s), &system_support)
}

/// The window for a tab once the chrome is counted: the tab's own plan when its terminals are
/// see-through; otherwise, when the chrome is below 100%, see-through at the chrome's opacity
/// with the chosen effect (the terminals stay solid: each pane fills by its own plan).
pub fn window_plan(
    tab: Plan,
    chrome: u8,
    wanted: Effect,
    support: &dyn Fn(Backdrop) -> Result<(), String>,
) -> Plan {
    if tab.mode != Mode::Solid || chrome >= SOLID {
        return tab;
    }
    plan(chrome, wanted, support)
}

/// How opaque the chrome is drawn: its own opacity while the window is see-through, solid when
/// the window is not (nothing would show through, and a solid window under a faded chrome only
/// looks washed out).
pub fn chrome_alpha(window_see_through: bool, chrome: u8) -> f32 {
    if window_see_through {
        f32::from(chrome.clamp(MIN_CHROME_OPACITY, SOLID)) / 100.0
    } else {
        1.0
    }
}

// ---------------------------------------------------------------------------
// Presets
// ---------------------------------------------------------------------------

/// The plain-name looks. Picking one sets the values underneath.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Preset {
    Solid,
    /// See-through (the window opacity is below 100%), no picture.
    Translucent,
    /// A picture behind the text, with or without see-through.
    Image,
}

impl Preset {
    /// The ones that can be picked, in display order.
    pub const PICKABLE: [Preset; 3] = [Preset::Solid, Preset::Translucent, Preset::Image];

    pub fn label(self) -> &'static str {
        match self {
            Preset::Solid => "Solid",
            Preset::Translucent => "Translucent",
            Preset::Image => "Image",
        }
    }

    pub fn tip(self) -> &'static str {
        match self {
            Preset::Solid => "Opaque window. The cheapest to draw.",
            Preset::Translucent => "See-through, at the opacity below.",
            Preset::Image => "A picture behind the text, dimmed so it stays readable.",
        }
    }
}

/// The three values a preset is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Look {
    pub opacity: u8,
    pub effect: Effect,
    pub has_image: bool,
}

/// Which preset these values are. A preset keeps its meaning whatever the exact opacity
/// (Translucent at 60% is still Translucent); a picture is always Image.
pub fn preset_of(l: &Look) -> Preset {
    match (l.has_image, l.opacity < SOLID) {
        (true, _) => Preset::Image,
        (false, true) => Preset::Translucent,
        (false, false) => Preset::Solid,
    }
}

/// What picking a preset writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PresetChange {
    pub opacity: u8,
    /// `None` keeps the remembered effect.
    pub effect: Option<Effect>,
    pub clear_image: bool,
    /// The preset needs a picture and there is none yet: the page asks for one.
    pub needs_image: bool,
}

/// Which controls the Look section of Settings shows for a preset. The tiles pick the preset;
/// everything below them is only what that preset needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Controls {
    /// The opacity slider (every preset: below 100% an effect turns on by itself).
    pub opacity: bool,
    /// The "Behind the window" choice (see [`behind_choice_shown`]).
    pub effect: bool,
    /// The window tint (see [`tint_shown`]).
    pub tint: bool,
    /// The picture path, fit, position and dimming.
    pub picture: bool,
}

/// What the person asked to see beyond what the look itself needs (a search hit on a row that is
/// not drawn for the current look, the Image tile before a picture is accepted). It is dropped
/// when the page is left, when a tile is picked and when a Look value is reset or reverted, so
/// it never outlives the reason it was set.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Wanted {
    /// The picture controls, to finish choosing Image (the picker was cancelled, a path is being
    /// typed) or to reach a picture row.
    pub picture: bool,
    /// The "Behind the window" row (a search hit on it).
    pub effect: bool,
    /// The "Window tint" row (a search hit on it).
    pub tint: bool,
}

/// Whether the "Behind the window" choice (Blur, Wallpaper tint or None) is drawn: when anything is
/// see-through (the Translucent look, a picture with the window opacity below 100%, or the
/// chrome below 100% under any look) and this machine can provide a material. Without one,
/// see-through is plain clear and there is nothing to choose.
pub fn behind_choice_shown(p: Preset, opacity: u8, chrome: u8, any_material: bool) -> bool {
    any_material && (p == Preset::Translucent || opacity < SOLID || chrome < SOLID)
}

/// Whether the "Window tint" row is drawn: wherever "Behind the window" is, and for the
/// Translucent look even on a machine without a material (plain see-through still shows the
/// tint). Where the tint is not used now (only the chrome is see-through, or a picture is set)
/// the row says so ([`applied_tint`] decides what is drawn).
pub fn tint_shown(p: Preset, opacity: u8, chrome: u8, any_material: bool) -> bool {
    behind_choice_shown(p, opacity, chrome, any_material) || p == Preset::Translucent
}

pub fn controls_for(
    p: Preset,
    opacity: u8,
    chrome: u8,
    any_material: bool,
    wanted: Wanted,
    used_elsewhere: bool,
) -> Controls {
    Controls {
        opacity: true,
        // A search hit on the row shows it even where no material exists (its options are then
        // disabled with the reason), so the hit is not a dead end.
        effect: behind_choice_shown(p, opacity, chrome, any_material) || wanted.effect,
        // Tabs elsewhere (a see-through profile) use the tint although this look does not.
        // `used_elsewhere` needs no material: plain see-through shows the tint too (as for the
        // Translucent look in `tint_shown`).
        tint: tint_shown(p, opacity, chrome, any_material) || wanted.tint || used_elsewhere,
        picture: p == Preset::Image || wanted.picture,
    }
}

// ---------------------------------------------------------------------------
// Which layer a status comes from
// ---------------------------------------------------------------------------

/// The layer a status line (a picture that could not be shown, an effect that was substituted)
/// comes from. The window's status is worked out for the tab in front, whose look may come from
/// a profile or the bookmark; the Settings page draws it under the global rows only when it is
/// the global one, so a profile's failure is not read as the Settings picture's.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Layer {
    #[default]
    Global,
    /// The tab in front, whose look differs from the global one; the text names where it comes
    /// from ("profile P", "bookmark settings").
    Tab(String),
}

impl Layer {
    pub fn is_global(&self) -> bool {
        matches!(self, Layer::Global)
    }

    /// The sentence as the page words it: as is for the global layer, "In this tab (profile P):
    /// ..." for a tab's.
    pub fn worded(&self, sentence: &str) -> String {
        match self {
            Layer::Global => sentence.to_string(),
            Layer::Tab(from) => format!("In this tab ({from}): {sentence}"),
        }
    }
}

/// The layer of a tab's status. `differs` says whether the tab's resolved look differs from the
/// global one in what the status is about (then the status is the tab's own); `profile_differs`
/// whether the tab's profile alone (without the bookmark's overrides) already differs;
/// `profile` is its name.
pub fn layer_for(differs: bool, profile_differs: bool, profile: Option<&str>) -> Layer {
    if !differs {
        return Layer::Global;
    }
    match profile {
        Some(name) if profile_differs => Layer::Tab(format!("profile {name}")),
        _ => Layer::Tab("bookmark settings".to_string()),
    }
}

/// The status lines of the tab in front when its look is not the global one (a profile's or the
/// bookmark's): the effect that is replaced and the material that could not be applied, each
/// worded "In this tab (...)". Empty for the global layer, whose lines the global rows show.
pub fn tab_status_lines(
    status: Option<(&Layer, &Plan)>,
    backdrop_failure: Option<&str>,
) -> Vec<String> {
    let Some((layer, plan)) = status else {
        return Vec::new();
    };
    if layer.is_global() {
        return Vec::new();
    }
    let mut lines = Vec::new();
    if let Some(used) = plan.used.filter(|_| plan.substituted()) {
        lines.push(layer.worded(&format!(
            "{} is not available on this system, so {} is used.",
            plan.wanted.label(),
            used.label()
        )));
    }
    if let Some(why) = backdrop_failure {
        lines.push(layer.worded(&format!("Could not apply: {why}")));
    }
    lines
}

/// Whether two plans differ in what the effect statuses are about (the effect wanted and the one
/// used), not in the opacity: opacity alone does not make a status another layer's.
pub fn effect_differs(a: &Plan, b: &Plan) -> bool {
    (a.wanted, a.used) != (b.wanted, b.used)
}

/// Whether any profile makes its tabs see-through (its window opacity is below 100%): the
/// window tint is used there, whatever the global look is.
pub fn profile_see_through(profiles: &[nekoterm_store::profiles::Profile]) -> bool {
    profiles.iter().any(|p| {
        p.values
            .get(OPACITY_KEY)
            .and_then(|v| v.as_f64())
            .is_some_and(|o| o < f64::from(SOLID))
    })
}

/// The line under the window tint row that says where the tint is not drawn (it is remembered).
/// `profile_see_through`: a profile makes its tabs see-through (`profile_see_through`); a tint that
/// is merely stored keeps the row but not this wording.
pub fn tint_note(has_image: bool, opacity: u8, profile_see_through: bool) -> Option<&'static str> {
    if has_image {
        Some("Not used with a picture: its dimming uses the theme's colour.")
    } else if opacity >= SOLID {
        Some(if profile_see_through {
            "Used in see-through tabs only"
        } else {
            "Used when the window opacity is below 100%."
        })
    } else {
        None
    }
}
// ---------------------------------------------------------------------------
// Window tint
// ---------------------------------------------------------------------------

/// The colour of a see-through window (`#rrggbb`; absent or empty: the theme's background).
pub const TINT_KEY: &str = "ui.window_tint";

/// The stored tint. Anything that is not exactly `#rrggbb` (empty, a typo, a value from a newer
/// build) reads as no tint: the theme's colour.
pub fn tint(s: &AppSettings) -> Option<Color> {
    s.extra
        .get(TINT_KEY)
        .and_then(|v| v.as_str())
        .and_then(Color::parse_hex6)
}

/// The tint the terminal is filled with: only while it is see-through (`alpha` below 1) and has
/// no picture (the picture's dimming keeps the theme's colour). Solid, it is only remembered.
pub fn applied_tint(tint: Option<Color>, alpha: f32, has_image: bool) -> Option<Color> {
    if alpha < 1.0 && !has_image {
        tint
    } else {
        None
    }
}

/// Swatches offered under the picker (the theme's own colour is offered first by the page):
/// dark tints, then light ones.
pub const TINT_SWATCHES: [(&str, &str); 12] = [
    ("Black", "#000000"),
    ("Charcoal", "#1c1c1f"),
    ("Midnight", "#0f172a"),
    ("Indigo", "#1e1b4b"),
    ("Plum", "#2e1032"),
    ("Wine", "#3b0a14"),
    ("Forest", "#0b2a1a"),
    ("Deep teal", "#042f2e"),
    ("Paper", "#f5f5f4"),
    ("Cream", "#fdf6e3"),
    ("Sky", "#e0f2fe"),
    ("Mint", "#e7f8ef"),
];

pub fn preset_change(p: Preset, cur: &Look) -> PresetChange {
    match p {
        Preset::Solid => PresetChange {
            opacity: SOLID,
            effect: None,
            clear_image: true,
            needs_image: false,
        },
        Preset::Translucent => PresetChange {
            opacity: if cur.opacity < SOLID {
                cur.opacity
            } else {
                PRESET_OPACITY
            },
            // The remembered effect stays.
            effect: None,
            clear_image: true,
            needs_image: false,
        },
        // A picture already see-through keeps its opacity: the Image tile is lit for it too, and
        // clicking it again must not turn the window solid.
        Preset::Image => PresetChange {
            opacity: if cur.has_image { cur.opacity } else { SOLID },
            effect: None,
            clear_image: false,
            needs_image: !cur.has_image,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn all_ok(_: Backdrop) -> Result<(), String> {
        Ok(())
    }
    fn none_ok(_: Backdrop) -> Result<(), String> {
        Err("not here".into())
    }

    #[test]
    fn a_faded_chrome_makes_a_solid_tab_see_through_at_its_own_opacity() {
        let solid = plan(SOLID, Effect::Blur, &all_ok);
        let w = window_plan(solid, 60, Effect::Blur, &all_ok);
        assert_ne!(w.mode, Mode::Solid);
        assert_eq!(w.opacity, 60);
        // A solid chrome leaves the tab's plan alone.
        assert_eq!(window_plan(solid, SOLID, Effect::Blur, &all_ok), solid);
        // See-through terminals keep their own opacity whatever the chrome says.
        let tab = plan(80, Effect::Clear, &all_ok);
        assert_eq!(window_plan(tab, 40, Effect::Blur, &all_ok), tab);
        // No material on this machine: Clear is used, still see-through.
        assert_eq!(
            window_plan(solid, 50, Effect::Blur, &none_ok).mode,
            Mode::Clear
        );
    }

    #[test]
    fn the_chrome_fades_only_while_the_window_is_see_through() {
        assert_eq!(chrome_alpha(true, 70), 0.7);
        assert_eq!(chrome_alpha(false, 70), 1.0);
        assert_eq!(chrome_alpha(true, SOLID), 1.0);
        assert_eq!(chrome_alpha(true, 5), 0.1, "never below the chrome floor");
    }

    #[test]
    fn chrome_opacity_reads_the_stored_value_within_bounds() {
        let mut s = AppSettings::default();
        assert_eq!(chrome_opacity(&s), SOLID);
        s.extra.insert(CHROME_OPACITY_KEY.into(), json!(75));
        assert_eq!(chrome_opacity(&s), 75);
        s.extra.insert(CHROME_OPACITY_KEY.into(), json!(5));
        assert_eq!(chrome_opacity(&s), MIN_CHROME_OPACITY);
        // Separate from the terminal's opacity.
        assert_eq!(opacity(&s), SOLID);
    }
    fn only_acrylic(b: Backdrop) -> Result<(), String> {
        if b == Backdrop::Acrylic {
            Ok(())
        } else {
            Err("needs Windows 11".into())
        }
    }
    fn with(k: &str, v: serde_json::Value) -> AppSettings {
        let mut s = AppSettings::default();
        s.extra.insert(k.into(), v);
        s
    }

    #[test]
    fn solid_at_100_whatever_the_choice() {
        for e in Effect::PICKABLE {
            let p = plan(100, e, &all_ok);
            assert_eq!(p.mode, Mode::Solid);
            assert_eq!(p.used, None);
            assert_eq!(p.alpha(), 1.0);
            assert!(!p.see_through());
            // The choice is carried so it is still there when the opacity drops.
            assert_eq!(p.wanted, e);
        }
    }

    #[test]
    fn below_100_the_chosen_effect_turns_on() {
        let p = plan(80, Effect::Blur, &all_ok);
        assert_eq!(p.mode, Mode::Material(Backdrop::Acrylic));
        assert_eq!(p.used, Some(Effect::Blur));
        assert!((p.alpha() - 0.8).abs() < 1e-6);
        assert_eq!(
            plan(99, Effect::Tint, &all_ok).mode,
            Mode::Material(Backdrop::Mica)
        );
        assert_eq!(plan(30, Effect::Clear, &all_ok).mode, Mode::Clear);
    }

    #[test]
    fn the_remembered_choice_survives_a_trip_through_100() {
        let mut s = with(EFFECT_KEY, json!("mica"));
        s.extra.insert(OPACITY_KEY.into(), json!(100));
        assert_eq!(
            plan(opacity(&s), chosen_effect(&s), &all_ok).mode,
            Mode::Solid
        );
        s.extra.insert(OPACITY_KEY.into(), json!(70));
        assert_eq!(
            plan(opacity(&s), chosen_effect(&s), &all_ok).mode,
            Mode::Material(Backdrop::Mica)
        );
    }

    #[test]
    fn an_unavailable_effect_falls_back_to_the_next_working_one() {
        let p = plan(70, Effect::Tint, &only_acrylic);
        assert_eq!(p.used, Some(Effect::Blur));
        assert!(p.substituted());
        assert_eq!(p.wanted, Effect::Tint);
        // Nothing works: Clear, which needs no material.
        let p = plan(70, Effect::Blur, &none_ok);
        assert_eq!(p.mode, Mode::Clear);
        assert_eq!(p.used, Some(Effect::Clear));
        assert!(p.substituted());
        // Clear is never substituted.
        assert!(!plan(70, Effect::Clear, &none_ok).substituted());
    }

    #[test]
    fn availability_carries_the_reason() {
        let a = availability(&only_acrylic);
        assert_eq!(a.len(), 3);
        assert_eq!(a[0], (Effect::Blur, None));
        assert_eq!(a[1], (Effect::Tint, Some("needs Windows 11".to_string())));
        assert_eq!(a[2], (Effect::Clear, None), "None needs no material");
    }

    #[test]
    fn importing_an_older_file_with_a_material_and_no_opacity_keeps_it_see_through() {
        // The marker is set (the start-up migration ran long ago).
        let mut before = AppSettings::default();
        before.extra.insert(MIGRATED_KEY.into(), json!(true));
        let mut after = before.clone();
        after.extra.insert(EFFECT_KEY.into(), json!("mica"));
        assert!(
            !migrate_legacy(&mut after.clone()),
            "the start-up one does nothing now"
        );
        assert!(migrate_imported(&before, &mut after));
        assert_eq!(opacity(&after), LEGACY_OPACITY);
        assert_eq!(after.extra[crate::readable::KEY], json!("off"));
        // A file that brings its own opacity, a material that was already there, or no material.
        let mut a = before.clone();
        a.extra.insert(EFFECT_KEY.into(), json!("acrylic"));
        a.extra.insert(OPACITY_KEY.into(), json!(100));
        assert!(!migrate_imported(&before, &mut a));
        let mut had = before.clone();
        had.extra.insert(EFFECT_KEY.into(), json!("mica"));
        let mut a = had.clone();
        assert!(!migrate_imported(&had, &mut a), "not changed by the import");
        let mut a = before.clone();
        a.extra.insert(EFFECT_KEY.into(), json!("clear"));
        assert!(!migrate_imported(&before, &mut a));
    }

    #[test]
    fn opacity_is_clamped_and_defaults_to_solid() {
        assert_eq!(opacity(&AppSettings::default()), 100);
        assert_eq!(opacity(&with(OPACITY_KEY, json!(5))), 10);
        assert_eq!(opacity(&with(OPACITY_KEY, json!(500))), 100);
        assert_eq!(opacity(&with(OPACITY_KEY, json!(65))), 65);
        assert_eq!(opacity(&with(OPACITY_KEY, json!("x"))), 100);
        assert_eq!(plan(5, Effect::Clear, &all_ok).opacity, 10);
    }

    fn profile_with(v: serde_json::Value) -> nekoterm_store::profiles::Profile {
        nekoterm_store::profiles::Profile {
            id: "p".into(),
            name: "p".into(),
            sort_order: 0,
            values: v.as_object().cloned().unwrap_or_default(),
            created_at: 0,
            updated_at: 0,
        }
    }

    fn resolved(g: &AppSettings, p: Option<&nekoterm_store::profiles::Profile>) -> AppSettings {
        nekoterm_store::profiles::resolve(g, p, &Default::default()).values
    }

    #[test]
    fn a_profile_that_only_picks_an_effect_stays_solid() {
        let p = profile_with(json!({ "ui.window_backdrop": "acrylic" }));
        assert_eq!(opacity(&resolved(&AppSettings::default(), Some(&p))), 100);
        let p = profile_with(json!({ "ui.window_backdrop": "mica" }));
        assert_eq!(opacity(&resolved(&AppSettings::default(), Some(&p))), 100);
    }

    #[test]
    fn an_older_material_setting_keeps_its_see_through_look_after_the_migration() {
        for old in ["mica", "mica_alt", "acrylic"] {
            let mut g = with(EFFECT_KEY, json!(old));
            assert!(migrate_legacy(&mut g), "{old}");
            assert_eq!(opacity(&g), LEGACY_OPACITY, "{old}");
            // Text colours were never adjusted before: they stay that way.
            assert_eq!(g.extra.get("ui.min_contrast"), Some(&json!("off")), "{old}");
            // Through a profile that only changes the effect, the 85% is still the global one.
            let p = profile_with(json!({ "ui.window_backdrop": "clear" }));
            let r = resolved(&g, Some(&p));
            assert_eq!(opacity(&r), 85, "{old}");
            assert_eq!(chosen_effect(&r), Effect::Clear);
        }
    }

    #[test]
    fn the_migration_leaves_everything_else_alone_and_runs_once() {
        // No material: only the marker.
        let mut g = AppSettings::default();
        assert!(migrate_legacy(&mut g));
        assert_eq!(opacity(&g), 100);
        assert!(!g.extra.contains_key("ui.min_contrast"));
        assert!(!migrate_legacy(&mut g), "second run changes nothing");
        // "none" (the old opaque) stays solid.
        let mut g = with(EFFECT_KEY, json!("none"));
        migrate_legacy(&mut g);
        assert_eq!(opacity(&g), 100);
        // Values the person already set are kept.
        let mut g = with(EFFECT_KEY, json!("mica"));
        g.extra.insert(OPACITY_KEY.into(), json!(60));
        g.extra.insert("ui.min_contrast".into(), json!("7"));
        migrate_legacy(&mut g);
        assert_eq!(opacity(&g), 60);
        assert_eq!(g.extra.get("ui.min_contrast"), Some(&json!("7")));
        // Resetting the opacity afterwards means solid, and the next start does not undo it.
        let mut g = with(EFFECT_KEY, json!("acrylic"));
        migrate_legacy(&mut g);
        g.extra.remove(OPACITY_KEY);
        assert!(!migrate_legacy(&mut g));
        assert_eq!(opacity(&g), 100);
    }

    #[test]
    fn stored_effects_parse_and_unknown_means_blur() {
        for e in Effect::PICKABLE {
            assert_eq!(parse_effect(e.stored()), e);
        }
        assert_eq!(parse_effect("acrylic"), Effect::Blur);
        assert_eq!(parse_effect("mica"), Effect::Tint);
        assert_eq!(parse_effect("mica_alt"), Effect::Tint);
        assert_eq!(parse_effect("none"), Effect::Blur);
        assert_eq!(parse_effect("what"), Effect::Blur);
        assert_eq!(chosen_effect(&AppSettings::default()), Effect::Blur);
        assert_eq!(chosen_effect(&with(EFFECT_KEY, json!(3))), Effect::Blur);
    }

    #[test]
    fn a_stored_clear_stays_none_and_is_the_third_option() {
        assert_eq!(parse_effect("clear"), Effect::Clear);
        assert_eq!(
            chosen_effect(&with(EFFECT_KEY, json!("clear"))),
            Effect::Clear
        );
        assert_eq!(Effect::Clear.label(), "None");
        assert_eq!(
            Effect::PICKABLE,
            [Effect::Blur, Effect::Tint, Effect::Clear]
        );
        // None is last in the fallback order of Blur and Tint.
        assert_eq!(Effect::Blur.fallbacks()[2], Effect::Clear);
        assert_eq!(Effect::Tint.fallbacks()[2], Effect::Clear);
        // The fallback for a machine without a material is still there.
        assert_eq!(plan(70, Effect::Blur, &none_ok).mode, Mode::Clear);
    }

    #[test]
    fn both_opacities_go_down_to_10() {
        assert_eq!((MIN_OPACITY, MIN_CHROME_OPACITY), (10, 10));
        for key in [OPACITY_KEY, CHROME_OPACITY_KEY] {
            let read = |v: i64| percent(&with(key, json!(v)), key, min_for(key));
            // Values an earlier build allowed (30 to 59 for the chrome) keep their meaning.
            assert_eq!(read(30), 30, "{key}");
            assert_eq!(read(59), 59, "{key}");
            assert_eq!(read(10), 10, "{key}");
            assert_eq!(read(5), 10, "{key}: never fully clear");
            assert_eq!(read(0), 10, "{key}: never fully clear");
            assert_eq!(read(500), 100, "{key}");
            assert_eq!(min_for(key), 10);
            // The stored range, the slider and the reader agree, so a stored 10 to 29 (from this
            // build, an import or a sync) is accepted, not refused.
            use nekoterm_store::settings_registry::{Kind, find};
            let Kind::Int { min, max } = find(key).expect("registered").kind else {
                panic!("not a number")
            };
            assert_eq!(
                (min, max),
                (i64::from(min_for(key)), i64::from(SOLID)),
                "{key}"
            );
        }
        assert_eq!(chrome_opacity(&with(CHROME_OPACITY_KEY, json!(20))), 20);
        assert_eq!(opacity(&with(OPACITY_KEY, json!(20))), 20);
        assert_eq!(plan(20, Effect::Clear, &all_ok).opacity, 20);
    }

    #[test]
    fn labels_never_use_the_system_names_but_tips_do() {
        for e in Effect::PICKABLE {
            assert!(!["Mica", "Acrylic"].iter().any(|n| e.label().contains(n)));
        }
        for p in Preset::PICKABLE {
            assert!(!["Mica", "Acrylic"].iter().any(|n| p.label().contains(n)));
        }
        assert!(Effect::Blur.tip().contains("Acrylic"));
        assert!(Effect::Tint.tip().contains("Mica"));
        assert_eq!(Effect::Blur.label(), "Blur");
        assert_eq!(Effect::Tint.label(), "Wallpaper tint");
        assert_eq!(Effect::Clear.label(), "None");
        let labels: Vec<_> = Preset::PICKABLE.iter().map(|p| p.label()).collect();
        assert_eq!(labels, ["Solid", "Translucent", "Image"]);
    }

    #[test]
    fn the_look_section_shows_only_what_the_preset_needs() {
        let c = |p, opacity, w: bool| {
            controls_for(
                p,
                opacity,
                SOLID,
                true,
                Wanted {
                    picture: w,
                    effect: false,
                    tint: false,
                },
                false,
            )
        };
        assert_eq!(
            c(Preset::Solid, SOLID, false),
            Controls {
                opacity: true,
                effect: false,
                tint: false,
                picture: false
            },
            "the slider only"
        );
        assert_eq!(
            c(Preset::Translucent, 70, false),
            Controls {
                opacity: true,
                effect: true,
                tint: true,
                picture: false
            },
            "the slider and what is behind the window"
        );
        assert_eq!(
            c(Preset::Image, SOLID, false),
            Controls {
                opacity: true,
                effect: false,
                tint: false,
                picture: true
            }
        );
        assert_eq!(
            c(Preset::Image, 80, false),
            Controls {
                opacity: true,
                effect: true,
                tint: true,
                picture: true
            },
            "a see-through picture also needs the choice"
        );
    }

    #[test]
    fn what_was_asked_for_shows_its_controls_and_only_those() {
        let pic = Wanted {
            picture: true,
            effect: false,
            tint: false,
        };
        let eff = Wanted {
            picture: false,
            effect: true,
            tint: false,
        };
        assert!(controls_for(Preset::Solid, SOLID, SOLID, true, pic, false).picture);
        assert!(!controls_for(Preset::Solid, SOLID, SOLID, true, pic, false).effect);
        assert!(
            controls_for(Preset::Solid, SOLID, SOLID, true, eff, false).effect,
            "a search hit on the row"
        );
        assert!(!controls_for(Preset::Solid, SOLID, SOLID, true, eff, false).picture);
        assert!(
            controls_for(Preset::Solid, SOLID, SOLID, false, eff, false).effect,
            "a search hit is not a dead end, even without a material"
        );
        assert!(
            !controls_for(Preset::Solid, SOLID, SOLID, false, Wanted::default(), false).effect,
            "nothing to choose without a material"
        );
        assert!(!controls_for(Preset::Solid, SOLID, SOLID, true, Wanted::default(), false).picture);
    }

    fn transparency_off(b: Backdrop) -> Result<(), String> {
        let _ = b;
        Err(nekoterm_core::platform::backdrop::TRANSPARENCY_OFF.to_string())
    }

    /// Windows "Transparency effects" off: Blur and Wallpaper tint are not drawn by the system.
    /// The window stays solid (the OS setting is respected); it does not fall back to plain
    /// see-through, which would be MORE see-through than the user allowed (audit 4 review).
    #[test]
    fn transparency_off_makes_a_material_window_solid_not_clear() {
        for wanted in [Effect::Blur, Effect::Tint] {
            let p = plan(80, wanted, &transparency_off);
            assert_eq!(p.mode, Mode::Solid, "{wanted:?}");
            assert_eq!((p.opacity, p.used), (SOLID, None), "{wanted:?}");
            assert_eq!(p.wanted, wanted);
        }
        // A plain see-through window does not need the system's effects.
        let p = plan(80, Effect::Clear, &transparency_off);
        assert_eq!((p.mode, p.used), (Mode::Clear, Some(Effect::Clear)));
        // An old build still falls back as before.
        let old = |_: Backdrop| Err("needs Windows 11 22H2 (build 22621) or later".to_string());
        assert_eq!(plan(80, Effect::Blur, &old).mode, Mode::Clear);
        // The row that explains it stays visible; no support for another reason stays hidden.
        assert!(choice_visible(&transparency_off));
        assert!(!choice_visible(&none_ok));
        assert!(choice_visible(&all_ok));
    }

    #[test]
    fn behind_the_window_is_shown_whenever_something_is_see_through() {
        use Preset::*;
        // Translucent, a see-through picture, a faded chrome under any look: shown.
        assert!(behind_choice_shown(Translucent, 80, SOLID, true));
        assert!(behind_choice_shown(Image, 80, SOLID, true));
        assert!(behind_choice_shown(Image, SOLID, 60, true));
        assert!(behind_choice_shown(Solid, SOLID, 60, true));
        assert!(behind_choice_shown(Translucent, 80, 60, true));
        // Nothing see-through: hidden.
        assert!(!behind_choice_shown(Solid, SOLID, SOLID, true));
        assert!(!behind_choice_shown(Image, SOLID, SOLID, true));
        // No material on this machine: hidden in every case.
        for p in Preset::PICKABLE {
            assert!(!behind_choice_shown(p, 50, 60, false), "{p:?}");
        }
        assert!(any_material(&all_ok));
        assert!(any_material(&only_acrylic));
        assert!(!any_material(&none_ok));
    }

    #[test]
    fn the_effect_choices_match_the_registry_values() {
        use nekoterm_store::settings_registry::{Kind, find};
        let Kind::Choice(choices) = find(EFFECT_KEY).expect("registered").kind else {
            panic!("not a choice")
        };
        for e in Effect::PICKABLE {
            assert!(choices.iter().any(|c| c.value == e.stored()), "{e:?}");
        }
        assert_eq!(
            find(EFFECT_KEY).unwrap().default.effective_json(),
            json!(Effect::Blur.stored())
        );
        let Kind::Int { min, max } = find(OPACITY_KEY).expect("registered").kind else {
            panic!("not a number")
        };
        assert_eq!((min, max), (i64::from(MIN_OPACITY), i64::from(SOLID)));
    }

    // ---- presets ----

    fn look(opacity: u8, effect: Effect, has_image: bool) -> Look {
        Look {
            opacity,
            effect,
            has_image,
        }
    }

    #[test]
    fn values_name_a_preset() {
        use Effect::*;
        assert_eq!(preset_of(&look(100, Blur, false)), Preset::Solid);
        assert_eq!(preset_of(&look(100, Clear, false)), Preset::Solid);
        // See-through without a picture is Translucent, whatever the effect.
        assert_eq!(preset_of(&look(70, Blur, false)), Preset::Translucent);
        assert_eq!(preset_of(&look(99, Tint, false)), Preset::Translucent);
        assert_eq!(preset_of(&look(30, Clear, false)), Preset::Translucent);
        // A picture is Image, solid or see-through.
        assert_eq!(preset_of(&look(100, Blur, true)), Preset::Image);
        assert_eq!(preset_of(&look(80, Blur, true)), Preset::Image);
    }

    #[test]
    fn picking_a_preset_writes_values_that_name_it_back() {
        for start in [
            look(100, Effect::Blur, false),
            look(55, Effect::Clear, false),
            look(100, Effect::Tint, true),
            look(80, Effect::Tint, true),
        ] {
            for p in Preset::PICKABLE {
                let c = preset_change(p, &start);
                let after = Look {
                    opacity: c.opacity,
                    effect: c.effect.unwrap_or(start.effect),
                    has_image: if c.clear_image {
                        false
                    } else {
                        start.has_image || c.needs_image
                    },
                };
                assert_eq!(preset_of(&after), p, "{p:?} from {start:?}");
            }
        }
    }

    #[test]
    fn presets_set_the_underlying_values() {
        let solid = look(100, Effect::Tint, false);
        // Translucent keeps the remembered effect (never overwrites it).
        let c = preset_change(Preset::Translucent, &solid);
        assert_eq!(
            (c.opacity, c.effect, c.clear_image),
            (PRESET_OPACITY, None, true)
        );
        // Already see-through: the opacity stays where the person put it.
        let c = preset_change(Preset::Translucent, &look(45, Effect::Blur, false));
        assert_eq!((c.opacity, c.effect), (45, None));
        let c = preset_change(Preset::Solid, &look(45, Effect::Blur, true));
        assert_eq!((c.opacity, c.effect, c.clear_image), (100, None, true));
        // Image without a picture asks for one; with one it just keeps it.
        assert!(preset_change(Preset::Image, &solid).needs_image);
        let c = preset_change(Preset::Image, &look(60, Effect::Clear, true));
        assert!(!c.needs_image && !c.clear_image);
        // Review: clicking the lit Image tile again kept the picture but turned the window solid.
        assert_eq!(c.opacity, 60, "a see-through picture keeps its opacity");
        // Picking Image from Solid without a picture still starts solid.
        assert_eq!(preset_change(Preset::Image, &solid).opacity, 100);
    }

    // ---- window tint ----

    #[test]
    fn the_tint_row_is_shown_wherever_something_is_see_through() {
        use Preset::*;
        // Wherever "Behind the window" is shown, the tint is too.
        for p in Preset::PICKABLE {
            for opacity in [30, 80, SOLID] {
                for chrome in [60, SOLID] {
                    for m in [true, false] {
                        if behind_choice_shown(p, opacity, chrome, m) {
                            assert!(
                                tint_shown(p, opacity, chrome, m),
                                "{p:?} {opacity} {chrome}"
                            );
                        }
                    }
                }
            }
        }
        // Translucent shows it even without a material (plain see-through).
        assert!(tint_shown(Translucent, 70, SOLID, false));
        assert!(!behind_choice_shown(Translucent, 70, SOLID, false));
        // Nothing see-through: hidden.
        assert!(!tint_shown(Solid, SOLID, SOLID, true));
        assert!(!tint_shown(Image, SOLID, SOLID, true));
        assert!(!tint_shown(Solid, SOLID, SOLID, false));
        // controls_for uses the same rule, and a search hit shows it anywhere.
        let none = Wanted::default();
        assert!(controls_for(Translucent, 70, SOLID, false, none, false).tint);
        assert!(!controls_for(Solid, SOLID, SOLID, true, none, false).tint);
        let hit = Wanted {
            tint: true,
            ..Wanted::default()
        };
        assert!(controls_for(Solid, SOLID, SOLID, false, hit, false).tint);
        assert!(!controls_for(Solid, SOLID, SOLID, false, hit, false).effect);
    }

    // ---- status layers and the tint row for other tabs ----

    #[test]
    fn a_status_is_global_only_when_the_tab_looks_like_the_global_settings() {
        assert_eq!(layer_for(false, false, Some("Work")), Layer::Global);
        assert_eq!(layer_for(false, true, None), Layer::Global);
        assert_eq!(
            layer_for(true, true, Some("Work")),
            Layer::Tab("profile Work".into())
        );
        // The profile has the global look; the bookmark's own values make the difference.
        assert_eq!(
            layer_for(true, false, Some("Work")),
            Layer::Tab("bookmark settings".into())
        );
        assert_eq!(
            layer_for(true, false, None),
            Layer::Tab("bookmark settings".into())
        );
    }

    #[test]
    fn a_tab_status_is_worded_as_the_tabs() {
        assert_eq!(
            Layer::Global.worded("The picture is gone."),
            "The picture is gone."
        );
        assert_eq!(
            Layer::Tab("profile Work".into()).worded("The picture is gone."),
            "In this tab (profile Work): The picture is gone."
        );
    }

    #[test]
    fn tint_row_shown_when_a_profile_is_see_through() {
        use Preset::*;
        let none = Wanted::default();
        // The global look is solid: the row is hidden ...
        assert!(!controls_for(Solid, SOLID, SOLID, true, none, false).tint);
        // ... unless a tab elsewhere (a see-through profile, a stored tint) uses it.
        assert!(controls_for(Solid, SOLID, SOLID, true, none, true).tint);
        assert!(controls_for(Image, SOLID, SOLID, false, none, true).tint);
        assert!(profile_see_through(&[profile_with(
            json!({"ui.window_opacity": 70})
        )]));
        assert!(!profile_see_through(&[
            profile_with(json!({"ui.window_opacity": 100})),
            profile_with(json!({}))
        ]));
        assert!(!profile_see_through(&[]));
    }

    #[test]
    fn opacity_alone_does_not_make_an_effect_status_a_tabs() {
        let none = |_: Backdrop| Err("no".to_string());
        let a = plan(60, Effect::Blur, &none);
        let b = plan(80, Effect::Blur, &none);
        assert!(!effect_differs(&a, &b));
        assert!(effect_differs(&a, &plan(60, Effect::Clear, &none)));
        assert!(effect_differs(&a, &plan(SOLID, Effect::Blur, &none)));
    }

    #[test]
    fn the_tint_row_says_where_it_is_used() {
        assert_eq!(tint_note(false, 70, false), None);
        assert_eq!(tint_note(false, 70, true), None);
        assert_eq!(
            tint_note(false, SOLID, true),
            Some("Used in see-through tabs only")
        );
        assert_eq!(
            tint_note(false, SOLID, false),
            Some("Used when the window opacity is below 100%.")
        );
        assert!(
            tint_note(true, SOLID, true)
                .unwrap()
                .starts_with("Not used with a picture")
        );
    }

    #[test]
    fn a_tabs_effect_status_is_worded_as_the_tabs_and_never_as_the_global_one() {
        let plan = plan(60, Effect::Blur, &|_| Err("no".into()));
        assert!(plan.substituted());
        let g = Layer::Global;
        assert!(tab_status_lines(Some((&g, &plan)), Some("boom")).is_empty());
        assert!(tab_status_lines(None, Some("boom")).is_empty());
        let tab = Layer::Tab("profile Work".into());
        let lines = tab_status_lines(Some((&tab, &plan)), Some("boom"));
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("In this tab (profile Work): Blur is not available"));
        assert_eq!(
            lines[1],
            "In this tab (profile Work): Could not apply: boom"
        );
    }

    #[test]
    fn the_stored_tint_reads_only_an_exact_hex_colour() {
        assert_eq!(tint(&AppSettings::default()), None);
        assert_eq!(
            tint(&with(TINT_KEY, json!("#102030"))),
            Some(Color::new(0x10, 0x20, 0x30))
        );
        for bad in [
            json!(""),
            json!("102030"),
            json!("#abc"),
            json!("#zzzzzz"),
            json!("red"),
            json!(7),
            json!(null),
            json!({"r": 1}),
        ] {
            assert_eq!(tint(&with(TINT_KEY, bad.clone())), None, "{bad}");
        }
    }

    #[test]
    fn the_tint_is_drawn_only_while_see_through_and_without_a_picture() {
        let c = Some(Color::new(0xf5, 0xf5, 0xf4));
        assert_eq!(applied_tint(c, 0.8, false), c);
        assert_eq!(applied_tint(c, 1.0, false), None, "solid: only remembered");
        assert_eq!(
            applied_tint(c, 0.8, true),
            None,
            "a picture keeps the theme colour"
        );
        assert_eq!(applied_tint(None, 0.5, false), None);
    }

    #[test]
    fn every_swatch_is_a_valid_stored_value() {
        assert_eq!(TINT_KEY, nekoterm_store::settings_registry::WINDOW_TINT_KEY);
        let info = nekoterm_store::settings_registry::find(TINT_KEY).expect("registered");
        for (name, hex) in TINT_SWATCHES {
            assert!(Color::parse_hex6(hex).is_some(), "{name}");
            assert!(info.check_value(&json!(hex)), "{name}");
        }
        let mut names: Vec<_> = TINT_SWATCHES.iter().map(|(n, _)| *n).collect();
        names.dedup();
        assert_eq!(names.len(), TINT_SWATCHES.len());
    }
}
