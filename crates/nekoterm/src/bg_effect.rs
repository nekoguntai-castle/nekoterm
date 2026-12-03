//! Window opacity and the effect behind a see-through window, as one decision.
//!
//! The owner's rule: opacity switches the effect on and off. At 100% the window is solid and the
//! chosen effect is only remembered; below 100% the chosen effect applies, or the next one that
//! this machine can provide. Everything here is pure (the platform answers arrive as a closure),
//! so the rules are tested without a window. Putting the result on the window is
//! `backdrop_setting`.
//!
//! Names: the interface says Frosted, Tinted and Clear. The system names (Acrylic, Mica) appear
//! only in tooltips.

use nekoterm_core::platform::backdrop::Backdrop;
use nekoterm_store::settings::AppSettings;

pub const OPACITY_KEY: &str = "ui.window_opacity";
/// The opacity of the sidebar, tabs, toolbar and status bar, apart from the terminal area (global).
pub const CHROME_OPACITY_KEY: &str = "ui.chrome_opacity";
pub const EFFECT_KEY: &str = crate::backdrop_setting::KEY;

pub const MIN_OPACITY: u8 = 30;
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
    /// Blur of what is behind the window (Windows: Acrylic).
    Frosted,
    /// A soft tint from the desktop wallpaper (Windows: Mica).
    Tinted,
    /// See-through, no blur.
    Clear,
}

impl Effect {
    pub const ALL: [Effect; 3] = [Effect::Frosted, Effect::Tinted, Effect::Clear];

    pub fn label(self) -> &'static str {
        match self {
            Effect::Frosted => "Frosted",
            Effect::Tinted => "Tinted",
            Effect::Clear => "Clear",
        }
    }

    /// One line for the tooltip; the system names live here and nowhere else.
    pub fn tip(self) -> &'static str {
        match self {
            Effect::Frosted => "Frosted blur of what's behind the window (Acrylic).",
            Effect::Tinted => {
                "Soft tint from your desktop wallpaper; doesn't show what's behind (Mica)."
            }
            Effect::Clear => "See-through without blur.",
        }
    }

    pub fn stored(self) -> &'static str {
        match self {
            Effect::Frosted => "acrylic",
            Effect::Tinted => "mica",
            Effect::Clear => "clear",
        }
    }

    /// The system material, when there is one.
    pub fn material(self) -> Option<Backdrop> {
        match self {
            Effect::Frosted => Some(Backdrop::Acrylic),
            Effect::Tinted => Some(Backdrop::Mica),
            Effect::Clear => None,
        }
    }

    /// The effects to try, best first: the wanted one, then the closest others.
    pub fn fallbacks(self) -> [Effect; 3] {
        match self {
            Effect::Frosted => [Effect::Frosted, Effect::Tinted, Effect::Clear],
            Effect::Tinted => [Effect::Tinted, Effect::Frosted, Effect::Clear],
            Effect::Clear => [Effect::Clear, Effect::Frosted, Effect::Tinted],
        }
    }
}

/// The stored text as an effect. Older values: `mica_alt` is Tinted; `none` (the old "opaque")
/// and anything unknown mean the default, Frosted.
pub fn parse_effect(s: &str) -> Effect {
    match s {
        "mica" | "mica_alt" => Effect::Tinted,
        "clear" => Effect::Clear,
        _ => Effect::Frosted,
    }
}

pub fn chosen_effect(s: &AppSettings) -> Effect {
    s.extra
        .get(EFFECT_KEY)
        .and_then(|v| v.as_str())
        .map_or(Effect::Frosted, parse_effect)
}

/// The window opacity in percent, 30 to 100: the stored value, else 100 (solid). This is read
/// from the resolved settings of a tab, so a profile that only picks an effect stays solid.
pub fn opacity(s: &AppSettings) -> u8 {
    percent(s, OPACITY_KEY)
}

/// The chrome opacity in percent, 30 to 100: the stored value, else 100 (solid).
pub fn chrome_opacity(s: &AppSettings) -> u8 {
    percent(s, CHROME_OPACITY_KEY)
}

fn percent(s: &AppSettings, key: &str) -> u8 {
    s.extra
        .get(key)
        .and_then(|v| v.as_i64())
        .map_or(SOLID, |v| {
            v.clamp(i64::from(MIN_OPACITY), i64::from(SOLID)) as u8
        })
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

/// Each effect with the reason this machine cannot provide it, if any (for the disabled state).
pub fn availability(
    support: &dyn Fn(Backdrop) -> Result<(), String>,
) -> Vec<(Effect, Option<String>)> {
    Effect::ALL
        .iter()
        .map(|e| (*e, e.material().and_then(|m| support(m).err())))
        .collect()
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
        f32::from(chrome.clamp(MIN_OPACITY, SOLID)) / 100.0
    } else {
        1.0
    }
}

// ---------------------------------------------------------------------------
// Presets
// ---------------------------------------------------------------------------

/// The plain-name looks. Picking one sets the values underneath; changing a value by hand that
/// no longer matches shows `Custom`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Preset {
    Solid,
    Frosted,
    Tinted,
    Clear,
    Image,
    Custom,
}

impl Preset {
    /// The ones that can be picked, in display order.
    pub const PICKABLE: [Preset; 5] = [
        Preset::Solid,
        Preset::Frosted,
        Preset::Tinted,
        Preset::Clear,
        Preset::Image,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Preset::Solid => "Solid",
            Preset::Frosted => "Frosted",
            Preset::Tinted => "Tinted",
            Preset::Clear => "Clear",
            Preset::Image => "Image",
            Preset::Custom => "Custom",
        }
    }

    pub fn tip(self) -> &'static str {
        match self {
            Preset::Solid => "Opaque window. The cheapest to draw.",
            Preset::Frosted => "See-through with a frosted blur of what's behind the window.",
            Preset::Tinted => "See-through with a soft tint from your desktop wallpaper.",
            Preset::Clear => "See-through without blur.",
            Preset::Image => "A picture behind the text, dimmed so it stays readable.",
            Preset::Custom => "Your own mix of the settings below.",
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

/// Which preset these values are. A preset keeps its meaning whatever the exact opacity (Frosted
/// at 60% is still Frosted); a mix that no preset means is `Custom`.
pub fn preset_of(l: &Look) -> Preset {
    let see_through = l.opacity < SOLID;
    match (see_through, l.has_image, l.effect) {
        (false, false, _) => Preset::Solid,
        (false, true, _) => Preset::Image,
        (true, false, Effect::Frosted) => Preset::Frosted,
        (true, false, Effect::Tinted) => Preset::Tinted,
        (true, false, Effect::Clear) => Preset::Clear,
        (true, true, _) => Preset::Custom,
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
    /// The window effect choice. The tiles already pick Frosted, Tinted and Clear, so it is only
    /// for a mix they cannot say: see-through with a picture (`Custom`).
    pub effect: bool,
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
    /// The window effect row (a search hit on it).
    pub effect: bool,
}

pub fn controls_for(p: Preset, wanted: Wanted) -> Controls {
    Controls {
        opacity: true,
        effect: p == Preset::Custom || wanted.effect,
        picture: matches!(p, Preset::Image | Preset::Custom) || wanted.picture,
    }
}

pub fn preset_change(p: Preset, cur: &Look) -> PresetChange {
    let keep_or_default = if cur.opacity < SOLID {
        cur.opacity
    } else {
        PRESET_OPACITY
    };
    match p {
        Preset::Solid => PresetChange {
            opacity: SOLID,
            effect: None,
            clear_image: true,
            needs_image: false,
        },
        Preset::Frosted | Preset::Tinted | Preset::Clear => PresetChange {
            opacity: keep_or_default,
            effect: Some(match p {
                Preset::Frosted => Effect::Frosted,
                Preset::Tinted => Effect::Tinted,
                _ => Effect::Clear,
            }),
            clear_image: true,
            needs_image: false,
        },
        Preset::Image => PresetChange {
            opacity: SOLID,
            effect: None,
            clear_image: false,
            needs_image: !cur.has_image,
        },
        Preset::Custom => PresetChange {
            opacity: cur.opacity,
            effect: None,
            clear_image: false,
            needs_image: false,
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
        let solid = plan(SOLID, Effect::Frosted, &all_ok);
        let w = window_plan(solid, 60, Effect::Frosted, &all_ok);
        assert_ne!(w.mode, Mode::Solid);
        assert_eq!(w.opacity, 60);
        // A solid chrome leaves the tab's plan alone.
        assert_eq!(window_plan(solid, SOLID, Effect::Frosted, &all_ok), solid);
        // See-through terminals keep their own opacity whatever the chrome says.
        let tab = plan(80, Effect::Clear, &all_ok);
        assert_eq!(window_plan(tab, 40, Effect::Frosted, &all_ok), tab);
        // No material on this machine: Clear is used, still see-through.
        assert_eq!(
            window_plan(solid, 50, Effect::Frosted, &none_ok).mode,
            Mode::Clear
        );
    }

    #[test]
    fn the_chrome_fades_only_while_the_window_is_see_through() {
        assert_eq!(chrome_alpha(true, 70), 0.7);
        assert_eq!(chrome_alpha(false, 70), 1.0);
        assert_eq!(chrome_alpha(true, SOLID), 1.0);
        assert_eq!(chrome_alpha(true, 5), 0.3);
    }

    #[test]
    fn chrome_opacity_reads_the_stored_value_within_bounds() {
        let mut s = AppSettings::default();
        assert_eq!(chrome_opacity(&s), SOLID);
        s.extra.insert(CHROME_OPACITY_KEY.into(), json!(45));
        assert_eq!(chrome_opacity(&s), 45);
        s.extra.insert(CHROME_OPACITY_KEY.into(), json!(5));
        assert_eq!(chrome_opacity(&s), MIN_OPACITY);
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
        for e in Effect::ALL {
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
        let p = plan(80, Effect::Frosted, &all_ok);
        assert_eq!(p.mode, Mode::Material(Backdrop::Acrylic));
        assert_eq!(p.used, Some(Effect::Frosted));
        assert!((p.alpha() - 0.8).abs() < 1e-6);
        assert_eq!(
            plan(99, Effect::Tinted, &all_ok).mode,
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
        let p = plan(70, Effect::Tinted, &only_acrylic);
        assert_eq!(p.used, Some(Effect::Frosted));
        assert!(p.substituted());
        assert_eq!(p.wanted, Effect::Tinted);
        // Nothing works: Clear, which needs no material.
        let p = plan(70, Effect::Frosted, &none_ok);
        assert_eq!(p.mode, Mode::Clear);
        assert_eq!(p.used, Some(Effect::Clear));
        assert!(p.substituted());
        // Clear is never substituted.
        assert!(!plan(70, Effect::Clear, &none_ok).substituted());
    }

    #[test]
    fn availability_carries_the_reason() {
        let a = availability(&only_acrylic);
        assert_eq!(a[0], (Effect::Frosted, None));
        assert_eq!(a[1], (Effect::Tinted, Some("needs Windows 11".to_string())));
        assert_eq!(a[2], (Effect::Clear, None));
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
        assert_eq!(opacity(&with(OPACITY_KEY, json!(10))), 30);
        assert_eq!(opacity(&with(OPACITY_KEY, json!(500))), 100);
        assert_eq!(opacity(&with(OPACITY_KEY, json!(65))), 65);
        assert_eq!(opacity(&with(OPACITY_KEY, json!("x"))), 100);
        assert_eq!(plan(5, Effect::Clear, &all_ok).opacity, 30);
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
    fn stored_effects_parse_and_unknown_means_frosted() {
        for e in Effect::ALL {
            assert_eq!(parse_effect(e.stored()), e);
        }
        assert_eq!(parse_effect("mica_alt"), Effect::Tinted);
        assert_eq!(parse_effect("none"), Effect::Frosted);
        assert_eq!(parse_effect("what"), Effect::Frosted);
        assert_eq!(chosen_effect(&AppSettings::default()), Effect::Frosted);
        assert_eq!(chosen_effect(&with(EFFECT_KEY, json!(3))), Effect::Frosted);
    }

    #[test]
    fn labels_never_use_the_system_names_but_tips_do() {
        for e in Effect::ALL {
            assert!(!["Mica", "Acrylic"].iter().any(|n| e.label().contains(n)));
        }
        for p in Preset::PICKABLE {
            assert!(!["Mica", "Acrylic"].iter().any(|n| p.label().contains(n)));
        }
        assert!(Effect::Frosted.tip().contains("Acrylic"));
        assert!(Effect::Tinted.tip().contains("Mica"));
    }

    #[test]
    fn the_look_section_shows_only_what_the_preset_needs() {
        let c = |p, w: bool| {
            controls_for(
                p,
                Wanted {
                    picture: w,
                    effect: false,
                },
            )
        };
        for p in [
            Preset::Solid,
            Preset::Frosted,
            Preset::Tinted,
            Preset::Clear,
        ] {
            assert_eq!(
                c(p, false),
                Controls {
                    opacity: true,
                    effect: false,
                    picture: false
                },
                "{p:?}: the slider only"
            );
        }
        assert_eq!(
            c(Preset::Image, false),
            Controls {
                opacity: true,
                effect: false,
                picture: true
            }
        );
        assert_eq!(
            c(Preset::Custom, false),
            Controls {
                opacity: true,
                effect: true,
                picture: true
            },
            "see-through with a picture: the tiles cannot say it, so the effect shows"
        );
    }

    #[test]
    fn what_was_asked_for_shows_its_controls_and_only_those() {
        let pic = Wanted {
            picture: true,
            effect: false,
        };
        let eff = Wanted {
            picture: false,
            effect: true,
        };
        assert!(controls_for(Preset::Solid, pic).picture);
        assert!(!controls_for(Preset::Solid, pic).effect);
        assert!(
            controls_for(Preset::Frosted, eff).effect,
            "a search hit on the effect row"
        );
        assert!(!controls_for(Preset::Frosted, eff).picture);
        assert!(!controls_for(Preset::Solid, Wanted::default()).picture);
    }
    #[test]
    fn the_effect_choices_match_the_registry_values() {
        use nekoterm_store::settings_registry::{Kind, find};
        let Kind::Choice(choices) = find(EFFECT_KEY).expect("registered").kind else {
            panic!("not a choice")
        };
        for e in Effect::ALL {
            assert!(choices.iter().any(|c| c.value == e.stored()), "{e:?}");
        }
        assert_eq!(
            find(EFFECT_KEY).unwrap().default.effective_json(),
            json!(Effect::Frosted.stored())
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
    fn values_name_a_preset_or_custom() {
        use Effect::*;
        assert_eq!(preset_of(&look(100, Frosted, false)), Preset::Solid);
        assert_eq!(preset_of(&look(100, Clear, false)), Preset::Solid);
        assert_eq!(preset_of(&look(70, Frosted, false)), Preset::Frosted);
        assert_eq!(preset_of(&look(99, Tinted, false)), Preset::Tinted);
        assert_eq!(preset_of(&look(30, Clear, false)), Preset::Clear);
        assert_eq!(preset_of(&look(100, Frosted, true)), Preset::Image);
        // An image together with see-through is a mix no preset means.
        assert_eq!(preset_of(&look(80, Frosted, true)), Preset::Custom);
    }

    #[test]
    fn picking_a_preset_writes_values_that_name_it_back() {
        for start in [
            look(100, Effect::Frosted, false),
            look(55, Effect::Clear, false),
            look(100, Effect::Tinted, true),
            look(80, Effect::Tinted, true),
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
        let solid = look(100, Effect::Tinted, false);
        let c = preset_change(Preset::Frosted, &solid);
        assert_eq!(
            (c.opacity, c.effect, c.clear_image),
            (PRESET_OPACITY, Some(Effect::Frosted), true)
        );
        // Already see-through: the opacity stays where the person put it.
        let c = preset_change(Preset::Clear, &look(45, Effect::Frosted, false));
        assert_eq!((c.opacity, c.effect), (45, Some(Effect::Clear)));
        let c = preset_change(Preset::Solid, &look(45, Effect::Frosted, true));
        assert_eq!((c.opacity, c.effect, c.clear_image), (100, None, true));
        // Image without a picture asks for one; with one it just keeps it.
        assert!(preset_change(Preset::Image, &solid).needs_image);
        let c = preset_change(Preset::Image, &look(60, Effect::Clear, true));
        assert!(!c.needs_image && !c.clear_image);
        assert_eq!(c.opacity, 100);
        // Custom is not something to pick.
        assert!(!Preset::PICKABLE.contains(&Preset::Custom));
    }
}
