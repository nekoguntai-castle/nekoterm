//! Live terminal preview card for Settings → Appearance and Settings → Background (`docs/ui-design.md`
//! section 3, principle 5).
//!
//! Computes a pure [`PreviewSpec`] from the active `AppSettings`, resolved `Theme` (including live
//! unsaved edits from `theme_editor`), and available fonts, then renders a compact preview card
//! reflecting font family/size, ligatures, cursor shape, theme ANSI colours, window opacity/effect,
//! background image dim, and minimum contrast.

use crate::bg_effect::{self, Effect};
use crate::bg_image;
use crate::theme_edit::Draft;
use crate::ui::flex::LayoutExt;
use crate::ui::palette::{Palette, ensure_contrast, hsla, hsla_a};
use crate::ui::scale::{R_CARD, R_CONTROL};
use alacritty_terminal::vte::ansi::Rgb;
use gpui::{Div, Font, IntoElement, ParentElement, RenderImage, Styled, div, px};
use nekoterm_store::settings::{AppSettings, CursorStyle};
use nekoterm_store::{Color, Theme};
use std::sync::Arc;

/// Height of the caption row under the sample lines (its own row: it never overlaps a line).
pub const CAPTION_ROW_HEIGHT: f32 = 20.0;
/// Fixed card height in logical pixels so the full preview fits cleanly at both 1000×640 and 640×480:
/// the sample lines (128 px) plus the caption row.
pub const PREVIEW_HEIGHT: f32 = 128.0 + CAPTION_ROW_HEIGHT;
/// Compact card height in logical pixels for Settings -> Themes: the 3-line sample (84 px) plus
/// the caption row.
pub const COMPACT_PREVIEW_HEIGHT: f32 = 84.0 + CAPTION_ROW_HEIGHT;
pub const MIN_PREVIEW_FONT_SIZE: f32 = 9.0;
pub const MAX_PREVIEW_FONT_SIZE: f32 = 22.0;

/// Pure model for the Settings live terminal preview.
#[derive(Clone, Debug, PartialEq)]
pub struct PreviewSpec {
    pub theme_name: String,
    pub background: Color,
    pub foreground: Color,
    pub cursor: Color,
    pub selection_bg: Color,
    pub ansi: [Color; 16],
    pub font_family: String,
    pub font: Font,
    pub font_size: f32,
    pub preview_font_size: f32,
    pub cursor_style: CursorStyle,
    pub cursor_blink: bool,
    pub ligatures: bool,
    pub opacity: u8,
    pub effect: Effect,
    pub has_image: bool,
    pub image_fit: bg_image::Fit,
    pub image_dim: u8,
    pub min_contrast: f32,
    pub badge: String,
}

/// What is in force for the global settings, as the window reports it, when that differs from
/// what the settings choose: the preview shows what the window would draw, not what was asked.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InForce {
    /// The global picture is missing or could not be read: no picture is drawn.
    pub picture_failed: bool,
    /// The global effect was replaced (the system cannot provide it): this one is drawn.
    pub effect_used: Option<Effect>,
}

impl InForce {
    /// From the window's two statuses, for the `settings` the preview shows. Only the ones about
    /// the global layer count (a profile's failure says nothing about these settings), and only
    /// while they describe what the preview shows: the page changes its settings before the
    /// windows apply them, so a failure of the previous picture or a plan for the previous
    /// effect is not this preview's (the opacity is not compared: with a solid tab and a
    /// see-through chrome the plan carries the chrome's).
    pub fn of(
        failure: Option<&bg_image::Failure>,
        status: Option<(&bg_effect::Layer, &bg_effect::Plan)>,
        settings: &AppSettings,
    ) -> InForce {
        let path = bg_image::spec_of(settings).map(|s| s.path);
        InForce {
            picture_failed: failure
                .is_some_and(|f| f.layer.is_global() && f.is_for(path.as_deref())),
            effect_used: status
                .filter(|(layer, plan)| {
                    layer.is_global()
                        && plan.substituted()
                        && plan.wanted == bg_effect::chosen_effect(settings)
                })
                .and_then(|(_, plan)| plan.used),
        }
    }
}
/// Apply minimum contrast adjustment to `fg` on `bg` using [`crate::readable::ensure`].
pub fn adjust_contrast(fg: Color, bg: Color, min_contrast: f32) -> Color {
    if min_contrast <= 1.0 {
        return fg;
    }
    let out = crate::readable::ensure(
        Rgb {
            r: fg.r,
            g: fg.g,
            b: fg.b,
        },
        Rgb {
            r: bg.r,
            g: bg.g,
            b: bg.b,
        },
        min_contrast,
    );
    Color::new(out.r, out.g, out.b)
}

/// Resolve the theme to preview: if an open theme editor [`Draft`] matches `selected_id`, return
/// its live unsaved colours; otherwise look up `selected_id` in `themes`.
pub fn resolve_preview_theme(themes: &[Theme], selected_id: &str, draft: Option<&Draft>) -> Theme {
    if let Some(d) = draft.filter(|d| d.id() == selected_id) {
        return d.theme().clone();
    }
    crate::appearance::find_theme(themes, selected_id).clone()
}

/// Clamp the preview display font size so extreme font sizes stay legible without breaking the card.
pub fn clamp_preview_font_size(font_size: f32) -> f32 {
    crate::appearance::clamp_font_size(font_size)
        .clamp(MIN_PREVIEW_FONT_SIZE, MAX_PREVIEW_FONT_SIZE)
}

fn format_font_size(font_size: f32) -> String {
    if (font_size - font_size.round()).abs() < 0.05 {
        format!("{} px", font_size.round() as u32)
    } else {
        format!("{font_size:.1} px")
    }
}

fn cursor_label(style: CursorStyle) -> &'static str {
    match style {
        CursorStyle::Block => "Block",
        CursorStyle::Beam => "Beam",
        CursorStyle::Underline => "Underline",
    }
}

/// Format the corner summary badge (e.g. `"JetBrains Mono · 13 px · Block"`).
pub fn format_badge(
    font_family: &str,
    font_size: f32,
    cursor_style: CursorStyle,
    cursor_blink: bool,
) -> String {
    let family = font_family.trim();
    let family = if family.is_empty() {
        "monospace"
    } else {
        family
    };
    let size = format_font_size(crate::appearance::clamp_font_size(font_size));
    let cursor = cursor_label(cursor_style);
    if cursor_blink {
        format!("{family} · {size} · {cursor} · Blink")
    } else {
        format!("{family} · {size} · {cursor}")
    }
}

impl PreviewSpec {
    /// Build a pure [`PreviewSpec`] from current settings, resolved theme, and installed fonts.
    #[cfg(test)]
    pub fn from_settings(
        settings: &AppSettings,
        theme: &Theme,
        available_fonts: &[String],
    ) -> Self {
        Self::in_force(settings, theme, available_fonts, InForce::default())
    }

    /// [Self::from_settings] with what the window reports is in force (InForce).
    pub fn in_force(
        settings: &AppSettings,
        theme: &Theme,
        available_fonts: &[String],
        force: InForce,
    ) -> Self {
        let opacity = bg_effect::opacity(settings);
        let effect = force
            .effect_used
            .unwrap_or_else(|| bg_effect::chosen_effect(settings));
        let bg_spec = bg_image::spec_of(settings);
        let has_image = bg_spec.is_some() && !force.picture_failed;
        let image_fit = bg_spec.as_ref().map_or(bg_image::Fit::Fill, |sp| sp.fit);
        let image_dim = bg_spec.as_ref().map_or(bg_image::DEFAULT_DIM, |sp| sp.dim);
        let see_through = opacity < bg_effect::SOLID;
        let min_contrast =
            crate::readable::effective(crate::readable::setting(settings), has_image, see_through);

        // A see-through window without a picture shows its tint, when one is set; text is
        // checked against what the window shows.
        let alpha = f32::from(opacity) / 100.0;
        let background = bg_effect::applied_tint(bg_effect::tint(settings), alpha, has_image)
            .unwrap_or(theme.background);
        let foreground = adjust_contrast(theme.foreground, background, min_contrast);
        let ansi = theme
            .ansi
            .map(|c| adjust_contrast(c, background, min_contrast));

        let raw_family = settings.font_family.trim();
        let font_family = if raw_family.is_empty() {
            "monospace".to_string()
        } else {
            raw_family.to_string()
        };
        let ligatures = crate::ligatures::enabled(settings);
        let mut font = crate::appearance::font_for_setting(&font_family, available_fonts);
        font.features = crate::ligatures::font_features(ligatures);

        let font_size = crate::appearance::clamp_font_size(settings.font_size);
        let preview_font_size = clamp_preview_font_size(font_size);
        let badge = format_badge(
            &font_family,
            font_size,
            settings.cursor_style,
            settings.cursor_blink,
        );

        PreviewSpec {
            theme_name: theme.name.clone(),
            background,
            foreground,
            cursor: theme.cursor,
            selection_bg: theme.selection_bg,
            ansi,
            font_family,
            font,
            font_size,
            preview_font_size,
            cursor_style: settings.cursor_style,
            cursor_blink: settings.cursor_blink,
            ligatures,
            opacity,
            effect,
            has_image,
            image_fit,
            image_dim,
            min_contrast,
            badge,
        }
    }
}

fn surface_tint(bg: Color, effect: Effect, opacity: u8, palette: &Palette) -> Color {
    if opacity >= bg_effect::SOLID {
        return bg;
    }
    match effect {
        Effect::Blur => bg.mix(Color::new(255, 255, 255), 0.16),
        Effect::Tint => bg.mix(palette.accent, 0.14),
        Effect::Clear => bg,
    }
}

fn preview_landscape(opacity_alpha: f32) -> Div {
    let mut scene = div()
        .absolute()
        .inset_0()
        .bg(gpui::rgb(0x3b82f6))
        .child(
            div()
                .absolute()
                .left(px(18.0))
                .top(px(12.0))
                .size(px(22.0))
                .rounded_full()
                .bg(gpui::rgb(0xfacc15)),
        )
        .child(
            div()
                .absolute()
                .left(px(-20.0))
                .bottom(px(-28.0))
                .w(px(260.0))
                .h(px(74.0))
                .rounded_full()
                .bg(gpui::rgb(0x15803d)),
        )
        .child(
            div()
                .absolute()
                .right(px(-30.0))
                .bottom(px(-36.0))
                .w(px(340.0))
                .h(px(82.0))
                .rounded_full()
                .bg(gpui::rgb(0x166534)),
        );
    if opacity_alpha < 1.0 {
        scene = scene.opacity(opacity_alpha);
    }
    scene
}

fn preview_cursor(spec: &PreviewSpec, font_size: f32) -> Div {
    let h = (font_size * 1.15).round().max(11.0);
    let w = (font_size * 0.58).round().max(6.0);
    match spec.cursor_style {
        CursorStyle::Block => div()
            .flex_none()
            .w(px(w))
            .h(px(h))
            .rounded(px(1.0))
            .bg(hsla(spec.cursor)),
        CursorStyle::Beam => div().flex_none().w(px(2.0)).h(px(h)).bg(hsla(spec.cursor)),
        CursorStyle::Underline => div()
            .flex_none()
            .w(px(w))
            .h(px(h))
            .flex()
            .items_end()
            .child(div().w_full().h(px(2.0)).bg(hsla(spec.cursor))),
    }
}

fn span(text: &'static str, color: Color) -> Div {
    div().flex_none().text_color(hsla(color)).child(text)
}

fn selected_span(text: &'static str, spec: &PreviewSpec) -> Div {
    div()
        .flex_none()
        .px(px(2.0))
        .rounded(px(2.0))
        .bg(hsla(spec.selection_bg))
        .text_color(hsla(spec.foreground))
        .child(text)
}

fn badge_label(spec: &PreviewSpec) -> String {
    let theme = spec.theme_name.trim();
    if theme.is_empty() {
        spec.badge.clone()
    } else {
        format!("{theme} · {}", spec.badge)
    }
}

fn sample_line(height: f32) -> Div {
    div()
        .hbox_center()
        .whitespace_nowrap()
        .overflow_hidden()
        .min_w(px(0.0))
        .h(px(height))
}

/// Map a background image [`bg_image::Fit`] to GPUI's `ObjectFit` for the compact preview card.
pub fn preview_object_fit(fit: bg_image::Fit) -> gpui::ObjectFit {
    match fit {
        bg_image::Fit::Fill | bg_image::Fit::Tile => gpui::ObjectFit::Cover,
        bg_image::Fit::Contain => gpui::ObjectFit::Contain,
        bg_image::Fit::Center => gpui::ObjectFit::None,
    }
}

/// Render the full live terminal preview card for `spec` (Settings -> Appearance and Background).
///
/// When `image` is provided and `spec.has_image` is true, renders the actual chosen background
/// picture; otherwise falls back to the placeholder landscape until the decode completes.
///
/// Intentionally emits no `form_row` / `segmented` layout probes so `layout_sweep` counts remain
/// invariant while verifying container bounds and lack of overlap.
pub fn render_terminal_preview(
    spec: &PreviewSpec,
    palette: &Palette,
    image: Option<&Arc<RenderImage>>,
) -> Div {
    render_preview_card(spec, palette, image, false)
}

/// Render the compact 3-line live terminal preview card for `spec` (Settings -> Themes).
///
/// Its height is [`COMPACT_PREVIEW_HEIGHT`]: the 84 px of the three sample lines plus the caption
/// row. Anything laid out below it (the Themes page's Import row) sits that much lower.
pub fn render_terminal_preview_compact(
    spec: &PreviewSpec,
    palette: &Palette,
    image: Option<&Arc<RenderImage>>,
) -> Div {
    render_preview_card(spec, palette, image, true)
}

fn render_preview_card(
    spec: &PreviewSpec,
    palette: &Palette,
    image: Option<&Arc<RenderImage>>,
    compact: bool,
) -> Div {
    let alpha = f32::from(spec.opacity) / 100.0;
    let tint = surface_tint(spec.background, spec.effect, spec.opacity, palette);
    let height = if compact {
        COMPACT_PREVIEW_HEIGHT
    } else {
        PREVIEW_HEIGHT
    };
    let font_size = if compact {
        spec.preview_font_size.min(18.0)
    } else {
        spec.preview_font_size
    };

    let mut card = div()
        .relative()
        .vbox()
        .w_full()
        .min_w(px(0.0))
        .h(px(height))
        .rounded(px(R_CARD))
        .overflow_hidden()
        .border_1()
        .border_color(hsla(palette.border));

    if spec.opacity < bg_effect::SOLID {
        card = card.child(super::background::desktop_stripes());
    }

    // Always paint the terminal background behind any picture so Contain/Center letterboxing and
    // transparent PNG/WebP pixels show the theme background rather than the Settings dialog panel.
    card = card.child(div().absolute().inset_0().bg(hsla_a(tint, alpha)));

    if spec.has_image {
        let bg_layer = match image {
            Some(img) => {
                use gpui::StyledImage as _;
                let mut el = gpui::img(img.clone())
                    .object_fit(preview_object_fit(spec.image_fit))
                    .absolute()
                    .inset_0()
                    .w_full()
                    .h_full();
                if alpha < 1.0 {
                    el = el.opacity(alpha);
                }
                el.into_any_element()
            }
            None => preview_landscape(alpha).into_any_element(),
        };
        card = card.child(bg_layer);
        let dim_alpha = f32::from(spec.image_dim) / 100.0;
        let overlay_alpha = if spec.opacity < bg_effect::SOLID {
            dim_alpha.max(0.18)
        } else {
            dim_alpha
        };
        if overlay_alpha > 0.0 {
            card = card.child(div().absolute().inset_0().bg(hsla_a(tint, overlay_alpha)));
        }
    }

    let line_h = (font_size * 1.25).round().max(12.0);
    let mut lines = div()
        .relative()
        .w_full()
        .flex_1()
        .min_h(px(0.0))
        .min_w(px(0.0))
        .px(px(10.0))
        .py(px(if compact { 6.0 } else { 8.0 }))
        .vbox()
        .justify_center()
        .overflow_hidden()
        .font(spec.font.clone())
        .text_size(px(font_size))
        .text_color(hsla(spec.foreground));

    if compact {
        lines = lines
            .child(
                sample_line(line_h)
                    .child(span("user@host", spec.ansi[2]))
                    .child(span(" ", spec.foreground))
                    .child(span("~/project", spec.ansi[4]))
                    .child(span(" $ ", spec.foreground))
                    .child(selected_span("status", spec))
                    .child(span(" -> != ===", spec.ansi[5])),
            )
            .child(
                sample_line(line_h)
                    .child(span("ok:", spec.ansi[2]))
                    .child(span(" 42 passed ", spec.foreground))
                    .child(span("· warn:", spec.ansi[3]))
                    .child(span(" dim note", spec.ansi[8])),
            )
            .child(
                sample_line(line_h)
                    .child(span("err:", spec.ansi[1]))
                    .child(span(" denied ", spec.ansi[1]))
                    .child(span("$ ", spec.ansi[2]))
                    .child(preview_cursor(spec, font_size)),
            );
    } else {
        lines = lines
            .child(
                sample_line(line_h)
                    .child(span("user@host", spec.ansi[2]))
                    .child(span(" ", spec.foreground))
                    .child(span("~/project", spec.ansi[4]))
                    .child(span(" $ git ", spec.foreground))
                    .child(selected_span("status", spec))
                    .child(span(" -sb", spec.foreground)),
            )
            .child(
                sample_line(line_h)
                    .child(span("## main...origin/main", spec.ansi[6]))
                    .child(span("  M src/main.rs", spec.ansi[3]))
                    .child(span("  -> != ===", spec.ansi[5])),
            )
            .child(
                sample_line(line_h)
                    .child(span("ok:", spec.ansi[2]))
                    .child(span(" 42 passed ", spec.foreground))
                    .child(span("· warn:", spec.ansi[3]))
                    .child(span(" dim note", spec.ansi[8])),
            )
            .child(
                sample_line(line_h)
                    .child(span("err:", spec.ansi[1]))
                    .child(span(" denied ", spec.ansi[1]))
                    .child(span("$ ", spec.ansi[2]))
                    .child(preview_cursor(spec, font_size)),
            );
    }

    let badge_bg = spec.background.mix(spec.foreground, 0.12);
    let badge_fg = ensure_contrast(spec.foreground.mix(spec.background, 0.20), badge_bg, 4.5);
    // The caption has its own row under the sample lines, so it can never cover one.
    let badge = div()
        .flex_none()
        .w_full()
        .h(px(CAPTION_ROW_HEIGHT))
        .px(px(10.0))
        .hbox_center()
        .justify_end()
        .child(
            div()
                .max_w_full()
                .px(px(6.0))
                .py(px(1.0))
                .rounded(px(R_CONTROL))
                .border_1()
                .border_color(hsla_a(spec.foreground, 0.22))
                .bg(hsla_a(badge_bg, 0.92))
                .text_size(px(10.0))
                .text_color(hsla(badge_fg))
                .truncate()
                .child(badge_label(spec)),
        );

    card.child(lines).child(badge)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme_edit::{Draft, Slot};
    use nekoterm_store::theme::builtin_themes;
    use serde_json::json;

    fn fonts() -> Vec<String> {
        vec![
            "Consolas".into(),
            "DejaVu Sans Mono".into(),
            "JetBrains Mono".into(),
        ]
    }

    #[test]
    fn preview_spec_with_a_failure_has_no_image() {
        let theme = builtin_themes().remove(0);
        let mut s = AppSettings::default();
        s.extra
            .insert(bg_image::KEY.into(), json!("/pics/gone.png"));
        s.extra.insert(bg_effect::OPACITY_KEY.into(), json!(60));
        let asked = PreviewSpec::from_settings(&s, &theme, &fonts());
        assert!(asked.has_image);
        let failed = PreviewSpec::in_force(
            &s,
            &theme,
            &fonts(),
            InForce {
                picture_failed: true,
                effect_used: None,
            },
        );
        assert!(
            !failed.has_image,
            "a picture that is not shown is not previewed"
        );
        assert_eq!(failed.opacity, 60);
        // A substituted effect shows as the one used.
        s.extra.insert(bg_image::KEY.into(), json!(""));
        s.extra.insert(bg_effect::EFFECT_KEY.into(), json!("blur"));
        let used = PreviewSpec::in_force(
            &s,
            &theme,
            &fonts(),
            InForce {
                picture_failed: false,
                effect_used: Some(Effect::Clear),
            },
        );
        assert_eq!(used.effect, Effect::Clear);
        assert_eq!(
            PreviewSpec::from_settings(&s, &theme, &fonts()).effect,
            Effect::Blur
        );
    }

    #[test]
    fn only_the_global_layer_and_the_same_settings_change_the_preview() {
        use crate::bg_effect::{Layer, Plan};
        let fail = |layer, path: &str| bg_image::Failure {
            why: Some("gone".into()),
            layer,
            path: Some(std::path::PathBuf::from(path)),
        };
        let mut s = AppSettings::default();
        s.extra.insert(bg_image::KEY.into(), json!("/pics/a.png"));
        s.extra.insert(bg_effect::OPACITY_KEY.into(), json!(60));
        let of = |f: &bg_image::Failure, s: &AppSettings| InForce::of(Some(f), None, s);
        assert!(of(&fail(Layer::Global, "/pics/a.png"), &s).picture_failed);
        assert!(!of(&fail(Layer::Tab("profile P".into()), "/pics/a.png"), &s).picture_failed);
        // A good picture was picked after a failed one: the old failure is not this picture's.
        assert!(!of(&fail(Layer::Global, "/pics/old.png"), &s).picture_failed);
        // The reverse: the failure of a new picture is not the old picture's.
        s.extra.insert(bg_image::KEY.into(), json!("/pics/b.png"));
        assert!(!of(&fail(Layer::Global, "/pics/a.png"), &s).picture_failed);
        assert!(of(&fail(Layer::Global, "/pics/b.png"), &s).picture_failed);
        let none = bg_image::Failure {
            why: None,
            layer: Layer::Global,
            path: None,
        };
        assert!(!of(&none, &s).picture_failed);

        let plan = Plan {
            mode: bg_effect::Mode::Clear,
            opacity: 60,
            wanted: Effect::Blur,
            used: Some(Effect::Clear),
        };
        let eff =
            |layer: &Layer, s: &AppSettings| InForce::of(None, Some((layer, &plan)), s).effect_used;
        assert_eq!(eff(&Layer::Global, &s), Some(Effect::Clear));
        assert_eq!(eff(&Layer::Tab("profile P".into()), &s), None);
        // The effect or the opacity was changed on the page since the plan was made.
        s.extra.insert(bg_effect::EFFECT_KEY.into(), json!("mica"));
        assert_eq!(eff(&Layer::Global, &s), None);
        // The plan's opacity may be the chrome's: only the effect has to match.
        s.extra.insert(bg_effect::EFFECT_KEY.into(), json!("blur"));
        s.extra.insert(bg_effect::OPACITY_KEY.into(), json!(100));
        assert_eq!(eff(&Layer::Global, &s), Some(Effect::Clear));
    }
    #[test]
    fn from_settings_defaults_and_custom_cursor_ligatures_opacity_image() {
        let theme = builtin_themes().remove(0);
        let def = AppSettings::default();
        let spec_def = PreviewSpec::from_settings(&def, &theme, &fonts());
        assert_eq!(spec_def.font_family, "monospace");
        assert_eq!(spec_def.font_size, 14.0);
        assert_eq!(spec_def.preview_font_size, 14.0);
        assert_eq!(spec_def.cursor_style, CursorStyle::Block);
        assert!(!spec_def.cursor_blink);
        assert!(!spec_def.ligatures);
        assert_eq!(
            spec_def.font.features,
            crate::ligatures::font_features(false)
        );
        assert_eq!(spec_def.opacity, 100);
        assert_eq!(spec_def.effect, Effect::Blur);
        assert!(!spec_def.has_image);
        assert_eq!(spec_def.min_contrast, 0.0);
        assert_eq!(spec_def.badge, "monospace · 14 px · Block");

        let mut custom = AppSettings {
            font_family: "JetBrains Mono".into(),
            font_size: 13.0,
            cursor_style: CursorStyle::Beam,
            cursor_blink: true,
            ..AppSettings::default()
        };
        crate::ligatures::set_enabled(&mut custom, true);
        custom
            .extra
            .insert(bg_effect::OPACITY_KEY.into(), json!(72));
        custom
            .extra
            .insert(bg_effect::EFFECT_KEY.into(), json!("mica"));
        custom
            .extra
            .insert(bg_image::KEY.into(), json!("C:/wallpapers/sky.png"));
        custom.extra.insert(bg_image::DIM_KEY.into(), json!(45));

        let spec = PreviewSpec::from_settings(&custom, &theme, &fonts());
        assert_eq!(spec.font_family, "JetBrains Mono");
        assert_eq!(spec.font.family.as_ref(), "JetBrains Mono");
        assert_eq!(spec.font_size, 13.0);
        assert_eq!(spec.preview_font_size, 13.0);
        assert_eq!(spec.cursor_style, CursorStyle::Beam);
        assert!(spec.cursor_blink);
        assert!(spec.ligatures);
        assert_eq!(spec.font.features, crate::ligatures::font_features(true));
        assert_eq!(spec.opacity, 72);
        assert_eq!(spec.effect, Effect::Tint);
        assert!(spec.has_image);
        assert_eq!(spec.image_dim, 45);
        assert_eq!(spec.min_contrast, crate::readable::AUTO_RATIO);
        assert_eq!(spec.badge, "JetBrains Mono · 13 px · Beam · Blink");

        custom.cursor_style = CursorStyle::Underline;
        custom.cursor_blink = false;
        let spec_u = PreviewSpec::from_settings(&custom, &theme, &fonts());
        assert_eq!(spec_u.cursor_style, CursorStyle::Underline);
        assert_eq!(spec_u.badge, "JetBrains Mono · 13 px · Underline");
    }

    #[test]
    fn the_preview_shows_the_window_tint_only_where_the_terminal_does() {
        let theme = builtin_themes().remove(0);
        let tint = Color::new(0xf5, 0xf5, 0xf4);
        let mut s = AppSettings::default();
        s.extra.insert(bg_effect::TINT_KEY.into(), json!("#f5f5f4"));
        // Solid: remembered only.
        let spec = PreviewSpec::from_settings(&s, &theme, &fonts());
        assert_eq!(spec.background, theme.background);
        // See-through: the tint, with the text kept readable on it.
        s.extra.insert(bg_effect::OPACITY_KEY.into(), json!(80));
        let spec = PreviewSpec::from_settings(&s, &theme, &fonts());
        assert_eq!(spec.background, tint);
        assert!(crate::ui::palette::contrast(spec.foreground, tint) >= 4.5);
        // With a picture: the theme's colour.
        s.extra.insert(bg_image::KEY.into(), json!("C:/p.png"));
        let spec = PreviewSpec::from_settings(&s, &theme, &fonts());
        assert_eq!(spec.background, theme.background);
    }

    #[test]
    fn min_contrast_adjusts_low_contrast_ansi_and_foreground_colors() {
        let mut theme = builtin_themes().remove(0);
        theme.background = Color::new(0x18, 0x18, 0x1c);
        theme.foreground = Color::new(0x30, 0x30, 0x36); // deliberately dim
        theme.ansi[8] = Color::new(0x28, 0x28, 0x32); // deliberately low-contrast bright black

        let mut s_off = AppSettings::default();
        s_off
            .extra
            .insert(crate::readable::KEY.into(), json!("off"));
        let off = PreviewSpec::from_settings(&s_off, &theme, &fonts());
        assert_eq!(off.min_contrast, 0.0);
        assert_eq!(off.foreground, theme.foreground);
        assert_eq!(off.ansi[8], theme.ansi[8]);

        let mut s_aa = AppSettings::default();
        s_aa.extra.insert(crate::readable::KEY.into(), json!("4.5"));
        let aa = PreviewSpec::from_settings(&s_aa, &theme, &fonts());
        assert_eq!(aa.min_contrast, 4.5);
        assert_ne!(aa.ansi[8], theme.ansi[8]);
        assert!(crate::ui::palette::contrast(aa.ansi[8], aa.background) >= 4.5);
        assert!(crate::ui::palette::contrast(aa.foreground, aa.background) >= 4.5);

        let mut s_aaa = AppSettings::default();
        s_aaa.extra.insert(crate::readable::KEY.into(), json!("7"));
        let aaa = PreviewSpec::from_settings(&s_aaa, &theme, &fonts());
        assert_eq!(aaa.min_contrast, 7.0);
        assert!(crate::ui::palette::contrast(aaa.ansi[8], aaa.background) >= 7.0);
    }

    #[test]
    fn live_unsaved_theme_editor_draft_overrides_saved_theme_in_preview() {
        let mut themes = builtin_themes();
        let mut custom = themes[0].clone();
        custom.id = "custom:test-1".into();
        custom.name = "My Custom".into();
        let orig_fg = custom.foreground;
        let orig_cursor = custom.cursor;
        themes.push(custom.clone());

        let mut draft = Draft::open(&custom).expect("open custom draft");
        draft
            .set_hex(Slot::Background, "#102030")
            .expect("valid bg");
        draft
            .set_hex(Slot::Foreground, "#f8fafc")
            .expect("valid fg");
        draft
            .set_hex(Slot::Cursor, "#f97316")
            .expect("valid cursor");
        draft
            .set_hex(Slot::Ansi(2), "#22c55e")
            .expect("valid green");

        let resolved = resolve_preview_theme(&themes, "custom:test-1", Some(&draft));
        let spec = PreviewSpec::from_settings(&AppSettings::default(), &resolved, &fonts());
        assert_eq!(spec.background, Color::new(0x10, 0x20, 0x30));
        assert_eq!(spec.foreground, Color::new(0xf8, 0xfa, 0xfc));
        assert_eq!(spec.cursor, Color::new(0xf9, 0x73, 0x16));
        assert_eq!(spec.ansi[2], Color::new(0x22, 0xc5, 0x5e));

        // Unrelated selected theme ignores the draft and resolves the selected theme from the list.
        let other_id = themes[1].id.clone();
        let other = resolve_preview_theme(&themes, &other_id, Some(&draft));
        assert_eq!(other.id, other_id);
        assert_eq!(other.background, themes[1].background);
        assert_ne!(orig_fg, Color::new(0xf8, 0xfa, 0xfc));
        assert_ne!(orig_cursor, Color::new(0xf9, 0x73, 0x16));
    }

    #[test]
    fn font_size_clamping_and_badge_formatting() {
        let theme = builtin_themes().remove(0);

        let tiny = AppSettings {
            font_family: "  ".into(),
            font_size: 6.0,
            ..AppSettings::default()
        };
        let spec_tiny = PreviewSpec::from_settings(&tiny, &theme, &fonts());
        assert_eq!(spec_tiny.font_size, 6.0);
        assert_eq!(spec_tiny.preview_font_size, MIN_PREVIEW_FONT_SIZE);
        assert_eq!(spec_tiny.badge, "monospace · 6 px · Block");

        let huge = AppSettings {
            font_family: "Consolas".into(),
            font_size: 48.0,
            ..AppSettings::default()
        };
        let spec_huge = PreviewSpec::from_settings(&huge, &theme, &fonts());
        assert_eq!(spec_huge.font_size, 48.0);
        assert_eq!(spec_huge.preview_font_size, MAX_PREVIEW_FONT_SIZE);
        assert_eq!(spec_huge.badge, "Consolas · 48 px · Block");

        let frac = AppSettings {
            font_family: "JetBrains Mono".into(),
            font_size: 13.5,
            cursor_style: CursorStyle::Beam,
            ..AppSettings::default()
        };
        let spec_frac = PreviewSpec::from_settings(&frac, &theme, &fonts());
        assert_eq!(spec_frac.badge, "JetBrains Mono · 13.5 px · Beam");

        let bad = AppSettings {
            font_size: f32::NAN,
            ..AppSettings::default()
        };
        let spec_bad = PreviewSpec::from_settings(&bad, &theme, &fonts());
        assert_eq!(spec_bad.font_size, crate::appearance::DEFAULT_FONT_SIZE);
        assert_eq!(spec_bad.preview_font_size, 14.0);
    }

    #[test]
    fn render_terminal_preview_builds_for_all_variants() {
        let theme = builtin_themes().remove(0);
        let palette = Palette::from_theme(&theme);
        for style in [
            CursorStyle::Block,
            CursorStyle::Beam,
            CursorStyle::Underline,
        ] {
            for opacity in [100u8, 70u8] {
                for has_image in [false, true] {
                    let mut s = AppSettings {
                        cursor_style: style,
                        cursor_blink: opacity < 100,
                        ..AppSettings::default()
                    };
                    crate::ligatures::set_enabled(&mut s, has_image);
                    s.extra
                        .insert(bg_effect::OPACITY_KEY.into(), json!(opacity));
                    if has_image {
                        s.extra.insert(bg_image::KEY.into(), json!("/picture.png"));
                        s.extra.insert(bg_image::DIM_KEY.into(), json!(45));
                    }
                    let spec = PreviewSpec::from_settings(&s, &theme, &fonts());
                    let _ = render_terminal_preview(&spec, &palette, None);
                    let _ = render_terminal_preview_compact(&spec, &palette, None);
                }
            }
        }

        // Also exercise rendering with an actual decoded RenderImage across all Fit modes.
        let img = Arc::new(RenderImage::new(vec![image::Frame::new(
            image::RgbaImage::from_pixel(4, 4, image::Rgba([0, 0, 255, 255])),
        )]));
        for fit in bg_image::Fit::ALL {
            for dim in [0u8, 45u8] {
                let mut s = AppSettings::default();
                s.extra.insert(bg_image::KEY.into(), json!("/picture.png"));
                s.extra
                    .insert(bg_image::FIT_KEY.into(), json!(fit.stored()));
                s.extra.insert(bg_image::DIM_KEY.into(), json!(dim));
                let spec = PreviewSpec::from_settings(&s, &theme, &fonts());
                assert_eq!(spec.image_fit, fit);
                assert_eq!(spec.image_dim, dim);
                let _ = render_terminal_preview(&spec, &palette, Some(&img));
                let _ = render_terminal_preview_compact(&spec, &palette, Some(&img));
            }
        }
        assert!(matches!(
            preview_object_fit(bg_image::Fit::Fill),
            gpui::ObjectFit::Cover
        ));
        assert!(matches!(
            preview_object_fit(bg_image::Fit::Contain),
            gpui::ObjectFit::Contain
        ));
        assert!(matches!(
            preview_object_fit(bg_image::Fit::Center),
            gpui::ObjectFit::None
        ));
        assert!(matches!(
            preview_object_fit(bg_image::Fit::Tile),
            gpui::ObjectFit::Cover
        ));
    }

    #[test]
    fn compact_preview_height_and_badge_label_with_theme_name() {
        // 3-line sample height on Settings -> Themes (84 px) plus the caption row.
        let compact_h = COMPACT_PREVIEW_HEIGHT;
        assert!((compact_h - 104.0).abs() < f32::EPSILON);
        const {
            assert!(COMPACT_PREVIEW_HEIGHT < PREVIEW_HEIGHT);
        }

        let mut theme = builtin_themes().remove(0);
        theme.name = "Aurora Dusk".into();
        let spec = PreviewSpec::from_settings(&AppSettings::default(), &theme, &fonts());
        assert_eq!(spec.theme_name, "Aurora Dusk");
        assert_eq!(spec.selection_bg, theme.selection_bg);
        assert_eq!(
            badge_label(&spec),
            "Aurora Dusk · monospace · 14 px · Block"
        );

        theme.name = "   ".into();
        let blank_spec = PreviewSpec::from_settings(&AppSettings::default(), &theme, &fonts());
        assert_eq!(badge_label(&blank_spec), "monospace · 14 px · Block");
    }
}
