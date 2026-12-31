//! The "Look" section of Settings, Background page: a look picked by plain name (Solid,
//! Translucent, Image) as the one control; under it the window opacity, then only what the look
//! needs ("Behind the window", Blur, Wallpaper tint or None, whenever anything is see-through; the
//! picture with how it is placed and dimmed for Image), and the minimum text contrast.
//!
//! The rules (what turns the effect on, what each name means, what is a preset) are in `bg_effect`, `bg_image` and `readable`; this file draws them and writes the
//! settings through the dialog's `queue`. Changes reach the open window at once.
//!
//! The words Mica and Acrylic appear only in tooltips.

use super::SettingsDialog;
use crate::app::AppRequest;
use crate::bg_effect::{self, Effect, Look, Preset};
use crate::bg_image::{self, Fit, Position};
use crate::ui::color_picker::{DragOwner, color_picker, drag_owner};
use crate::ui::flex::LayoutExt;
use crate::ui::hsv::Hsv;
use crate::ui::palette::{Palette, hsla};
use crate::ui::scale::{R_CARD, R_CONTROL, T_BODY, T_SMALL};
use crate::ui::slider::slider;
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::tooltip::{with_tooltip, with_tooltip_max};

/// The preset tiles sit side by side: a tooltip this wide stays over its own tile and the next.
const PRESET_TIP_WIDTH: f32 = 200.0;
use crate::ui::widgets::{Btn, focus_ring, form_row, form_row_stacked, message, segmented};
use gpui::{
    AnyElement, App, AppContext, ClickEvent, Context, Div, ElementId, Entity, InteractiveElement,
    IntoElement, ParentElement, PathPromptOptions, SharedString, StatefulInteractiveElement,
    Styled, Subscription, Window, div, px,
};
use nekoterm_store::Color;
use nekoterm_store::settings::AppSettings;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// What the background pack row knows: which pictures are downloaded, a download that is running
/// and the small previews decoded for the chips.
#[derive(Default)]
pub struct PackUi {
    /// The row looked at the pack folder (it does so when first drawn).
    pub(super) probed: bool,
    /// Numbers the folder probes: only the newest answer is used, so a slow older one cannot put
    /// back a list from before a download or a removal.
    probes: bg_image::Latest,
    present: Vec<&'static str>,
    job: Option<crate::bg_pack::Job>,
    /// The last download's failure, in a sentence.
    error: Option<String>,
    /// What the running download was started for (see `UseWhenDone`).
    then: Option<crate::bg_pack::UseWhenDone>,
    /// Cancel was pressed and the job has not ended yet.
    cancelling: bool,
    thumbs_started: bool,
    thumbs: std::collections::HashMap<&'static str, std::sync::Arc<gpui::RenderImage>>,
}

/// The previews are embedded at 320 x 180; they are decoded at that size and shown at
/// `THUMB_W` x `THUMB_H`. `THUMB_ALLOC` bounds the decoder.
const THUMB_SIDE: u32 = 320;
const THUMB_ALLOC: u64 = 16 * 1024 * 1024;
const THUMB_W: f32 = 128.0;
const THUMB_H: f32 = 72.0;
/// Cap for the chosen background picture decoded for the Settings live terminal preview card.
const PREVIEW_IMAGE_MAX_SIDE: u32 = 640;

/// Explicit decode lifecycle for the chosen global background picture preview (B3-13).
#[derive(Default)]
pub(super) enum PreviewImageState {
    #[default]
    Idle,
    Loading,
    Ready(std::sync::Arc<gpui::RenderImage>),
    Failed,
}

/// Off-thread preview decode state for the chosen global background picture (B3-13).
#[derive(Default)]
pub struct PreviewImageUi {
    /// Path currently loaded, loading, or failed (`None` when no picture is selected or global failed).
    pub(super) path: Option<std::path::PathBuf>,
    /// Current decode state for `path`.
    pub(super) state: PreviewImageState,
    /// Previously painted textures waiting for `window.drop_image` on the next render or close.
    retired: Vec<std::sync::Arc<gpui::RenderImage>>,
    /// Monotonic generation token so stale decodes never overwrite a newer selection.
    loads: bg_image::Latest,
}

impl PreviewImageUi {
    fn ready_image(&self) -> Option<std::sync::Arc<gpui::RenderImage>> {
        match &self.state {
            PreviewImageState::Ready(img) => Some(img.clone()),
            _ => None,
        }
    }

    fn set_state(&mut self, next: PreviewImageState) {
        if let PreviewImageState::Ready(old) = std::mem::replace(&mut self.state, next) {
            self.retired.push(old);
        }
    }

    /// Clear the cached preview and bump generation so the next draw reloads fresh from disk.
    pub(super) fn invalidate(&mut self) {
        self.loads.next();
        self.path = None;
        self.set_state(PreviewImageState::Idle);
    }

    /// Release GPU textures that are no longer displayed.
    pub(super) fn drain_retired(&mut self, window: &mut Window) {
        for img in self.retired.drain(..) {
            let _ = window.drop_image(img);
        }
    }

    /// Drop every GPU texture held by this preview (called when Settings closes).
    pub(super) fn drop_all(&mut self, window: &mut Window) {
        self.loads.next();
        self.path = None;
        if let PreviewImageState::Ready(img) =
            std::mem::replace(&mut self.state, PreviewImageState::Idle)
        {
            let _ = window.drop_image(img);
        }
        self.drain_retired(window);
    }
}

pub struct BgUi {
    /// The typed path. Drawn only after the system file picker failed (`type_fallback`); the
    /// row otherwise shows the picture as one line with Browse.
    pub path: Entity<TextField>,
    /// The system file picker could not be used: the row offers the typed path instead.
    pub type_fallback: bool,
    /// The last answer about a picture the person picked or typed: (ok, text).
    pub msg: Option<(bool, String)>,
    last_flush: Option<Instant>,
    /// Rows shown beyond what the look needs (see `bg_effect::Wanted`).
    pub wanted: bg_effect::Wanted,
    /// Numbers the picture checks, so a stale answer is dropped.
    pub checks: bg_image::Latest,
    /// The window tint's hex field.
    pub tint_hex: Entity<TextField>,
    /// Whether the tint picker (gradient and swatches) is open under the row.
    pub tint_open: bool,
    /// Set when the picker opens: the page scrolls it into view on the next draw.
    pub tint_reveal: std::rc::Rc<std::cell::Cell<bool>>,
    /// The picker's coordinates. Kept here, not read back from the stored colour, so dragging
    /// to black or grey keeps the hue.
    pub tint_hsv: Hsv,
    /// The stored tint the field and the coordinates were last set from; a different stored
    /// value (a reset, a revert, another window) puts them back in step when the row is drawn.
    pub tint_synced: Option<Color>,
    /// A put-back of the field and the coordinates is waiting to run after the draw
    /// (`tint_follow_due`): the draw itself changes no widget (audit 5 G10).
    pub tint_follow_queued: bool,
    /// Which part of the picker a press is dragging (see `color_picker::DragOwner`).
    pub tint_drag: DragOwner,
    /// The background pack (the optional download of the pack pictures).
    pub pack: PackUi,
    /// Decoded texture of the chosen global background picture for the live terminal preview card.
    pub preview_img: PreviewImageUi,
    pub _subs: Vec<Subscription>,
}

/// What the Picture row says when the system file picker cannot be used. The cause behind it is
/// the system's own error text (a D-Bus name, for one) and is not shown.
pub const PICKER_UNAVAILABLE: &str =
    "The system file picker is not available here. Type the path below instead.";
pub const PICKER_CLOSED: &str = "The file picker closed unexpectedly. Type the path below instead.";

/// Whether the Picture row draws a typed path box: only after the file picker failed.
pub fn picture_row_types_path(type_fallback: bool) -> bool {
    type_fallback
}

/// The one line the Picture row shows for the chosen picture.
pub fn picture_summary(shown: &str) -> String {
    if shown.trim().is_empty() {
        "No picture".to_string()
    } else {
        crate::ui::display::display_text(shown, 80)
    }
}

/// What the tooltip on the info icon says.
pub const OPACITY_INFO: &str =
    "Below 100% the GPU blends the window with what's behind it (more with blur).";
/// What the effect options say while the window is solid.
pub const ONLY_BELOW_100: &str = "Only visible below 100%";

/// Whether the tint row has to put its field and picker back in step with the stored tint (it
/// changed elsewhere) and no put-back is waiting yet.
pub fn tint_follow_due(stored: Option<Color>, synced: Option<Color>, queued: bool) -> bool {
    stored != synced && !queued
}

/// What the tint field's text means: `Some(None)` the theme colour (empty), `Some(Some(c))` a
/// colour (`#rrggbb`, `rrggbb` or `#rgb`), `None` not a colour (yet).
pub fn typed_tint(text: &str) -> Option<Option<Color>> {
    let t = text.trim();
    if t.is_empty() {
        Some(None)
    } else {
        crate::tab_tint::parse(t).map(Some)
    }
}

impl BgUi {
    /// Drop what the page showed beyond what the look needs: rows a search hit asked for, and the
    /// open tint picker with any drag in it. Called when the page is left or switched, and on a
    /// reset or revert of a Look value.
    pub fn forget_shown(&mut self) {
        self.wanted = Default::default();
        self.tint_open = false;
        self.tint_drag.set(None);
    }

    pub fn new(s: &AppSettings, cx: &mut Context<SettingsDialog>) -> BgUi {
        let current = bg_image::shown_text(s);
        let path = cx.new(|cx| {
            TextField::new("settings-bg-image", cx)
                .placeholder("Path to a picture")
                .with_text(&current)
        });
        let sub = cx.subscribe(&path, |this, _f, ev: &FieldEvent, cx| match ev {
            FieldEvent::Submit => this.bg_use_typed_path(cx),
            FieldEvent::Cancel => this.close(cx),
            FieldEvent::Changed => {
                if this.bg.msg.take().is_some() {
                    cx.notify();
                }
            }
        });
        let tint = bg_effect::tint(s);
        let tint_hex = cx.new(|cx| {
            TextField::new("settings-bg-tint-hex", cx)
                .placeholder("Theme")
                .with_text(&tint.map_or(String::new(), |c| c.to_hex()))
                .with_max_chars(7)
        });
        let tint_sub = cx.subscribe(&tint_hex, |this, _f, ev: &FieldEvent, cx| match ev {
            FieldEvent::Changed | FieldEvent::Submit => {
                let theme_bg = crate::ui::palette::current(cx).bg;
                this.bg_tint_typed(theme_bg, cx)
            }
            FieldEvent::Cancel => this.close(cx),
        });
        BgUi {
            path,
            type_fallback: false,
            msg: None,
            last_flush: None,
            wanted: Default::default(),
            checks: Default::default(),
            tint_hex,
            tint_open: false,
            tint_reveal: Default::default(),
            tint_hsv: Hsv::from_rgb(tint.unwrap_or_default()),
            tint_synced: tint,
            tint_follow_queued: false,
            tint_drag: drag_owner(),
            pack: PackUi::default(),
            preview_img: PreviewImageUi::default(),
            _subs: vec![sub, tint_sub],
        }
    }
}

/// The values of the three things a look is about, from settings.
pub fn look_of(s: &AppSettings) -> Look {
    Look {
        opacity: bg_effect::opacity(s),
        effect: bg_effect::chosen_effect(s),
        has_image: bg_image::spec_of(s).is_some(),
    }
}

/// The bar-and-stripes colours of the preview tiles (a pretend desktop behind a pretend window).
pub(super) const STRIPES: [u32; 4] = [0x2563eb, 0x16a34a, 0xea580c, 0xa855f7];

/// Desktop-stripes backdrop layer reused by the Look swatches and the live preview terminal.
pub(super) fn desktop_stripes() -> Div {
    let mut desktop = div().absolute().inset_0().hbox();
    for c in STRIPES {
        desktop = desktop.child(div().flex_1().h_full().bg(gpui::rgb(c)));
    }
    desktop
}

fn with_alpha(c: Color, a: f32) -> gpui::Hsla {
    let mut h = hsla(c);
    h.a = a;
    h
}

/// A small picture of what a look does, drawn live with the current theme's colours: a desktop of
/// coloured stripes with a window of text lines over it.
fn swatch(preset: Preset, bg: Color, fg: Color) -> Div {
    let desktop = desktop_stripes();
    // How much of the window's own colour covers the desktop, and with what tint.
    let (cover, tint, has_desktop) = match preset {
        Preset::Solid => (1.0, bg, false),
        Preset::Translucent => (0.5, bg.mix(Color::new(255, 255, 255), 0.15), true),
        Preset::Image => (0.45, bg, false),
    };
    let mut tile = div()
        .relative()
        .w(px(64.0))
        .h(px(40.0))
        .rounded(px(R_CONTROL))
        .overflow_hidden()
        .border_1()
        .border_color(hsla(fg).opacity(0.35));
    if has_desktop {
        tile = tile.child(desktop);
    }
    if preset == Preset::Image {
        // A picture: sky, a hill and a sun.
        tile = tile
            .child(div().absolute().inset_0().bg(gpui::rgb(0x3b82f6)))
            .child(
                div()
                    .absolute()
                    .left(px(8.0))
                    .top(px(5.0))
                    .size(px(9.0))
                    .rounded_full()
                    .bg(gpui::rgb(0xfacc15)),
            )
            .child(
                div()
                    .absolute()
                    .left(px(-6.0))
                    .bottom(px(-12.0))
                    .w(px(80.0))
                    .h(px(28.0))
                    .rounded_full()
                    .bg(gpui::rgb(0x15803d)),
            );
    }
    tile.child(div().absolute().inset_0().bg(with_alpha(tint, cover)))
        .child(
            div()
                .absolute()
                .left(px(6.0))
                .top(px(10.0))
                .w(px(34.0))
                .h(px(3.0))
                .rounded(px(1.0))
                .bg(hsla(fg)),
        )
        .child(
            div()
                .absolute()
                .left(px(6.0))
                .top(px(18.0))
                .w(px(46.0))
                .h(px(3.0))
                .rounded(px(1.0))
                .bg(hsla(fg).opacity(0.7)),
        )
        .child(
            div()
                .absolute()
                .left(px(6.0))
                .top(px(26.0))
                .w(px(24.0))
                .h(px(3.0))
                .rounded(px(1.0))
                .bg(hsla(fg).opacity(0.5)),
        )
}

impl SettingsDialog {
    // ------------------------------------------------------------- writing

    fn bg_set(&mut self, key: &'static str, v: Option<Value>, cx: &mut Context<Self>) {
        self.queue(
            key,
            move |s| match &v {
                Some(x) => {
                    s.extra.insert(key.to_string(), x.clone());
                }
                None => {
                    s.extra.remove(key);
                }
            },
            cx,
        );
    }

    /// Opacity from the slider. Written to the store at once (not after the usual pause) so the
    /// window follows the thumb, but not more often than every 70 ms while dragging.
    /// Used for the window opacity and the chrome opacity (`key`).
    fn bg_set_opacity(&mut self, key: &'static str, v: u8, cx: &mut Context<Self>) {
        let v = v.clamp(bg_effect::min_for(key), bg_effect::SOLID);
        self.bg_set(key, Some(json!(v)), cx);
        let now = Instant::now();
        if self
            .bg
            .last_flush
            .is_none_or(|t| now.duration_since(t) > Duration::from_millis(70))
        {
            self.bg.last_flush = Some(now);
            self.flush(cx);
        }
    }

    /// Write the window tint (`None`: the theme's colour). `from_field`: the hex field typed it,
    /// so its text is left as typed; otherwise the field shows the new value. Written to the
    /// store at once, but not more often than every 70 ms while a picker is dragged (the queue
    /// writes the last value after its usual pause).
    fn bg_set_tint(&mut self, c: Option<Color>, from_field: bool, cx: &mut Context<Self>) {
        self.bg.tint_synced = c;
        if !from_field {
            let text = c.map_or(String::new(), |c| c.to_hex());
            self.bg.tint_hex.update(cx, |f, cx| {
                f.set_text(&text, cx);
                f.set_invalid(false, cx);
            });
        }
        self.bg_set(bg_effect::TINT_KEY, c.map(|c| json!(c.to_hex())), cx);
        let now = Instant::now();
        if self
            .bg
            .last_flush
            .is_none_or(|t| now.duration_since(t) > Duration::from_millis(70))
        {
            self.bg.last_flush = Some(now);
            self.flush(cx);
        }
        cx.notify();
    }

    /// A colour from the picker's square or strip.
    fn bg_tint_picked(&mut self, hsv: Hsv, cx: &mut Context<Self>) {
        self.bg.tint_hsv = hsv;
        self.bg_set_tint(Some(hsv.to_rgb()), false, cx);
    }

    /// A swatch, or "Theme colour" (`None`).
    fn bg_tint_swatch(&mut self, c: Option<Color>, theme_bg: Color, cx: &mut Context<Self>) {
        self.bg.tint_hsv = Hsv::from_rgb_keeping(c.unwrap_or(theme_bg), self.bg.tint_hsv);
        self.bg_set_tint(c, false, cx);
    }

    /// The hex field changed (see [`typed_tint`]): a whole colour is used at once, an empty field
    /// means the theme colour (the field and what is drawn never disagree), anything else marks
    /// the field and writes nothing.
    fn bg_tint_typed(&mut self, theme_bg: Color, cx: &mut Context<Self>) {
        let text = self.bg.tint_hex.read(cx).text().to_string();
        let typed = typed_tint(&text);
        self.bg
            .tint_hex
            .update(cx, |f, cx| f.set_invalid(typed.is_none(), cx));
        if let Some(c) = typed
            && c != bg_effect::tint(&self.s)
        {
            self.bg.tint_hsv = Hsv::from_rgb_keeping(c.unwrap_or(theme_bg), self.bg.tint_hsv);
            self.bg_set_tint(c, true, cx);
        }
    }

    /// Put the field and the picker back in step with a stored tint changed elsewhere (a reset, a
    /// revert, another window).
    fn bg_tint_follow(&mut self, theme_bg: Color, cx: &mut Context<Self>) {
        let stored = bg_effect::tint(&self.s);
        if stored == self.bg.tint_synced {
            return;
        }
        self.bg.tint_synced = stored;
        self.bg.tint_hsv = Hsv::from_rgb_keeping(stored.unwrap_or(theme_bg), self.bg.tint_hsv);
        let text = stored.map_or(String::new(), |c| c.to_hex());
        self.bg.tint_hex.update(cx, |f, cx| {
            f.set_text(&text, cx);
            f.set_invalid(false, cx);
        });
    }

    fn bg_set_effect(&mut self, e: Effect, cx: &mut Context<Self>) {
        self.bg_set(bg_effect::EFFECT_KEY, Some(json!(e.stored())), cx);
        self.flush(cx);
    }

    fn bg_pick_preset(&mut self, p: Preset, cx: &mut Context<Self>) {
        self.bg.wanted = bg_effect::Wanted {
            picture: p == Preset::Image,
            effect: false,
            tint: false,
        };
        // Whatever picture check is still running belongs to an older choice.
        self.bg.checks.next();
        let c = bg_effect::preset_change(p, &look_of(&self.s));
        if c.needs_image {
            // Image without a picture: nothing is written until one is accepted, so cancelling
            // the picker keeps the previous look.
            let kept = self
                .s
                .extra
                .get(bg_image::KEPT_KEY)
                .and_then(|v| v.as_str())
                .map(str::to_owned);
            if let Some(text) = kept {
                self.bg
                    .path
                    .update(cx, |f, cx| f.set_text(&crate::bg_pack::shown(&text), cx));
                self.queue(
                    bg_image::KEY,
                    |s| {
                        bg_image::show_kept(s);
                    },
                    cx,
                );
                self.bg_set(bg_effect::OPACITY_KEY, Some(json!(c.opacity)), cx);
                self.flush(cx);
            } else {
                self.bg_browse(Some(c.opacity), cx);
            }
            return;
        }
        self.bg_set(bg_effect::OPACITY_KEY, Some(json!(c.opacity)), cx);
        if let Some(e) = c.effect {
            self.bg_set(bg_effect::EFFECT_KEY, Some(json!(e.stored())), cx);
        }
        if c.clear_image {
            // The picture stops showing; the person's choice stays stored.
            self.queue(bg_image::KEY, bg_image::hide_picture, cx);
            self.bg.msg = None;
            self.bg.path.update(cx, |f, cx| f.set_text("", cx));
        }
        self.flush(cx);
    }

    /// The Remove button: forget the picture (shown and kept).
    fn bg_remove_image(&mut self, cx: &mut Context<Self>) {
        self.bg.checks.next();
        self.queue(bg_image::KEY, bg_image::forget_picture, cx);
        self.bg.msg = None;
        self.bg.path.update(cx, |f, cx| f.set_text("", cx));
        self.flush(cx);
    }

    /// Check a picture off the UI thread and use it when it is fine. `opacity_on_accept` is
    /// written together with the picture and only then. An answer that arrives after a newer
    /// choice (another path, a preset, Remove) is ignored.
    fn bg_try_path(&mut self, text: String, opacity_on_accept: Option<u8>, cx: &mut Context<Self>) {
        let id = self.bg.checks.next();
        self.bg_try_path_with_token(id, text, opacity_on_accept, cx);
    }

    fn bg_try_path_with_token(
        &mut self,
        id: u64,
        text: String,
        opacity_on_accept: Option<u8>,
        cx: &mut Context<Self>,
    ) {
        if let Err(e) = bg_image::check_path_text(&text) {
            self.bg.msg = Some((false, e));
            cx.notify();
            return;
        }
        let path = std::path::PathBuf::from(text.trim());
        let p2 = path.clone();
        crate::app::bg(
            cx,
            move || bg_image::check_file(&p2).map(|dims| (p2, dims)),
            move |this, r, cx| {
                if !this.bg.checks.is_current(id) {
                    return;
                }
                match r {
                    Ok((p, (w, h))) => {
                        let shown = p.display().to_string();
                        this.bg.preview_img.invalidate();
                        this.bg_set(bg_image::KEY, Some(json!(shown.clone())), cx);
                        if let Some(o) = opacity_on_accept {
                            this.bg_set(bg_effect::OPACITY_KEY, Some(json!(o)), cx);
                        }
                        this.bg.path.update(cx, |f, cx| f.set_text(&shown, cx));
                        this.bg.msg = Some((true, format!("Using this picture ({w} x {h}).")));
                        this.flush(cx);
                        cx.notify();
                    }
                    Err(e) => {
                        this.bg.msg = Some((false, e));
                        cx.notify();
                    }
                }
            },
        );
    }

    fn bg_use_typed_path(&mut self, cx: &mut Context<Self>) {
        let text = self.bg.path.read(cx).text().to_string();
        // The field shows a pack picture by name: using it again picks that picture.
        if let Some(id) = crate::bg_pack::id_of_typed(&text) {
            // The same as clicking its chip (the folder is looked at first).
            self.bg_pack_use_or_download(id, true, cx);
            return;
        }
        self.bg_try_path(text, None, cx);
    }

    // ------------------------------------------------------ background pack

    /// Choose a picture of the pack, as a successful Browse chooses a file: the setting, the
    /// field and the answer line change together, and an older check is dropped.
    fn bg_pick_pack(&mut self, id: &'static str, cx: &mut Context<Self>) {
        self.bg.checks.next();
        self.bg.preview_img.invalidate();
        let value = crate::bg_pack::value_of(id);
        let shown = crate::bg_pack::shown(&value);
        self.bg_set(bg_image::KEY, Some(json!(value)), cx);
        self.bg.path.update(cx, |f, cx| f.set_text(&shown, cx));
        self.bg.msg = Some((
            true,
            format!("Using {}.", crate::bg_pack::name_of(id).unwrap_or(id)),
        ));
        self.flush(cx);
        cx.notify();
    }

    /// The picture setting as it stands now (the local copy, which has the latest choice).
    fn bg_value(&self) -> Option<String> {
        self.s
            .extra
            .get(bg_image::KEY)
            .and_then(|v| v.as_str())
            .map(str::to_owned)
    }

    /// Look at the pack folder off the UI thread (when the row is first drawn, and after a
    /// download or a removal). `then` is the picture a finished download was started for: it is
    /// used when it is found there and nothing else was chosen since the click.
    pub(super) fn bg_pack_probe(
        &mut self,
        then: Option<crate::bg_pack::UseWhenDone>,
        cx: &mut Context<Self>,
    ) {
        self.bg.pack.probed = true;
        let probe = self.bg.pack.probes.next();
        crate::app::bg(
            cx,
            || {
                crate::bg_pack::pack_dir()
                    .map(|d| crate::bg_pack::present_in(&d))
                    .unwrap_or_default()
            },
            move |this, present, cx| {
                // A stale answer (a newer look at the folder started) does not set the list, but
                // still settles the download it rode on: the file stays where it was found.
                let r = crate::bg_pack::probe_result(
                    !this.bg.pack.probes.is_current(probe),
                    then.as_ref(),
                    &present,
                    this.bg_value().as_deref(),
                    this.bg.checks.current(),
                );
                if r.write_present {
                    this.bg.pack.present = present;
                }
                match (r.use_id, then) {
                    (Some(id), _) => this.bg_pick_pack(id, cx),
                    (None, Some(w)) => this.bg_pack_forget_typed_wait(Some(&w)),
                    (None, None) => {}
                }
                cx.notify();
            },
        );
    }

    /// Decode the small embedded previews once, off the UI thread.
    fn bg_pack_thumbs(&mut self, cx: &mut Context<Self>) {
        self.bg.pack.thumbs_started = true;
        crate::app::bg(
            cx,
            || {
                crate::bg_pack::PICTURES
                    .iter()
                    .filter_map(|(id, _, bytes)| {
                        bg_image::decode_bytes(bytes, THUMB_SIDE, THUMB_ALLOC)
                            .ok()
                            .map(|d| (*id, d.image))
                    })
                    .collect::<Vec<_>>()
            },
            |this, thumbs, cx| {
                this.bg.pack.thumbs.extend(thumbs);
                cx.notify();
            },
        );
    }

    /// A background picture download is running (it stops with this dialog).
    pub(crate) fn download_running(&self) -> bool {
        self.bg.pack.job.is_some()
    }

    /// A click on a picture of the pack: use it when it is downloaded, else download it first
    /// and use it when it is there.
    fn bg_pack_click(&mut self, id: &'static str, cx: &mut Context<Self>) {
        if self.bg.pack.job.is_some() {
            return;
        }
        self.bg_pack_use_or_download(id, false, cx);
    }

    /// Use a picture of the pack when its file is there, else download it first. The folder is
    /// looked at now (off the UI thread), not the list drawn earlier: a file removed or added
    /// since (another window, another process) must not turn a click into "Using X." for a
    /// picture that is not there.
    fn bg_pack_use_or_download(&mut self, id: &'static str, typed: bool, cx: &mut Context<Self>) {
        let busy = self.bg.pack.job.is_some();
        let token = self.bg.checks.current();
        let probe = self.bg.pack.probes.next();
        crate::app::bg(
            cx,
            move || match crate::bg_pack::pack_dir() {
                Some(d) => crate::bg_pack::pick_in(&d, id, busy),
                // No folder to look in: the download says so.
                None => (crate::bg_pack::typed_pick(id, &[], busy), Vec::new()),
            },
            move |this, (action, present), cx| {
                if this.bg.pack.probes.is_current(probe) {
                    this.bg.pack.present = present;
                }
                // A newer choice (Browse, a typed path, a preset) since the click wins.
                if this.bg.checks.is_current(token) {
                    this.bg_pack_act(action, typed, cx);
                }
                cx.notify();
            },
        );
    }
    fn bg_pack_act(
        &mut self,
        action: crate::bg_pack::TypedPick,
        typed: bool,
        cx: &mut Context<Self>,
    ) {
        use crate::bg_pack::TypedPick;
        match action {
            TypedPick::Use(id) => self.bg_pick_pack(id, cx),
            // Another click started a download while the folder was being looked at.
            TypedPick::Download(_) if self.bg.pack.job.is_some() => {
                self.bg_pack_act(TypedPick::Busy, typed, cx)
            }
            TypedPick::Download(id) => {
                if typed {
                    // The same as clicking its chip; nothing is claimed until it is there. The
                    // typed name replaces whatever check was still running.
                    self.bg.checks.next();
                }
                self.bg_pack_start(vec![id], Some(id), typed, cx);
            }
            TypedPick::Busy => {
                if typed {
                    self.bg.msg = Some((
                        false,
                        "A download is running. Try again when it has ended.".into(),
                    ));
                }
            }
        }
    }

    /// The Download all button: every picture that is not there yet, one after the other.
    fn bg_pack_download_all(&mut self, cx: &mut Context<Self>) {
        if self.bg.pack.job.is_some() {
            return;
        }
        let missing: Vec<&'static str> = crate::bg_pack::PICTURES
            .iter()
            .map(|(id, _, _)| *id)
            .filter(|id| !self.bg.pack.present.contains(id))
            .collect();
        if !missing.is_empty() {
            self.bg_pack_start(missing, None, false, cx);
        }
    }

    /// Download `ids` from this version's release (only ever after a click). `then` is the picture
    /// to use when it has arrived, if the person has chosen nothing else by then.
    fn bg_pack_start(
        &mut self,
        ids: Vec<&'static str>,
        then: Option<&'static str>,
        typed: bool,
        cx: &mut Context<Self>,
    ) {
        self.bg.pack.error = None;
        self.bg.pack.cancelling = false;
        let ctx = then.map(|id| crate::bg_pack::UseWhenDone {
            id,
            value: self.bg_value(),
            token: self.bg.checks.current(),
            typed,
        });
        let Some(dir) = crate::bg_pack::pack_dir() else {
            self.bg.pack.error = Some("NekoTerm has no folder to keep the pictures in.".into());
            cx.notify();
            return;
        };
        let (cfg, _) = crate::update::hooks::config();
        let mut job = match crate::bg_pack::Job::start(cfg, dir, ids) {
            Ok(j) => j,
            Err(why) => {
                self.bg.pack.error = Some(why);
                cx.notify();
                return;
            }
        };
        let rx = job.take_result();
        self.bg.pack.job = Some(job);
        if let Some(w) = &ctx
            && w.typed
        {
            self.bg.msg = Some((true, crate::bg_pack::downloading_text(w.id)));
        }
        self.bg.pack.then = ctx;
        cx.spawn(async move |this, cx| {
            let r = match rx {
                Some(rx) => rx.await.unwrap_or_else(|_| Err(String::new())),
                None => Err(String::new()),
            };
            let _ = this.update(cx, |d, cx| d.bg_pack_finished(r, cx));
        })
        .detach();
        // Redraw the byte count while the download runs.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(200))
                    .await;
                let go = this
                    .update(cx, |d, cx| {
                        cx.notify();
                        d.bg.pack.job.is_some()
                    })
                    .unwrap_or(false);
                if !go {
                    return;
                }
            }
        })
        .detach();
        cx.notify();
    }

    /// The download ended: `Err("")` is a cancel.
    fn bg_pack_finished(&mut self, r: Result<(), String>, cx: &mut Context<Self>) {
        self.bg.pack.job = None;
        self.bg.pack.cancelling = false;
        let then = self.bg.pack.then.take();
        let then = match r {
            Ok(()) => then,
            Err(why) => {
                if !why.is_empty() {
                    self.bg.pack.error = Some(why);
                }
                self.bg_pack_forget_typed_wait(then.as_ref());
                None
            }
        };
        // Files may have arrived even when the job failed part way: pictures cached for them
        // (a failed load for a missing file) are loaded again now.
        self.bg.preview_img.invalidate();
        cx.emit(AppRequest::PictureFilesChanged);
        self.bg_pack_probe(then, cx);
        cx.notify();
    }

    /// The "Downloading X..." answer of a typed name goes when that download ends without the
    /// picture being used.
    fn bg_pack_forget_typed_wait(&mut self, w: Option<&crate::bg_pack::UseWhenDone>) {
        if let Some(w) = w
            && w.typed
            && self.bg.msg.as_ref().map(|m| m.1.as_str())
                == Some(crate::bg_pack::downloading_text(w.id).as_str())
        {
            self.bg.msg = None;
        }
    }

    fn bg_pack_cancel(&mut self, cx: &mut Context<Self>) {
        if let Some(j) = &self.bg.pack.job {
            j.cancel();
            self.bg.pack.cancelling = true;
        }
        cx.notify();
    }

    /// Remove downloaded: delete the pictures. A pack picture that is chosen stays chosen and
    /// then says it is not downloaded.
    fn bg_pack_remove(&mut self, cx: &mut Context<Self>) {
        if self.bg.pack.job.is_some() {
            return;
        }
        self.bg.pack.present.clear();
        self.bg.pack.error = None;
        crate::app::bg(
            cx,
            || {
                if let Some(d) = crate::bg_pack::pack_dir() {
                    crate::bg_pack::remove_in(&d);
                }
            },
            |this, (), cx| {
                // A picture of the pack that is shown must not stay on screen from the cache.
                this.bg.preview_img.invalidate();
                cx.emit(AppRequest::PictureFilesChanged);
                this.bg_pack_probe(None, cx);
            },
        );
        cx.notify();
    }

    /// One picture of the pack as a chip: its preview and its name; the chosen one has a bright
    /// border, one that is not downloaded is dimmed, one being downloaded shows the bytes so far.
    #[allow(clippy::too_many_arguments)]
    fn bg_pack_chip(
        &self,
        id: &'static str,
        name: &'static str,
        on: bool,
        downloaded: bool,
        busy: Option<u64>,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        use gpui::StyledImage as _;
        let face = match self.bg.pack.thumbs.get(id) {
            Some(t) => gpui::img(t.clone())
                .object_fit(gpui::ObjectFit::Cover)
                .w(px(THUMB_W))
                .h(px(THUMB_H))
                .rounded(px(R_CONTROL))
                .into_any_element(),
            None => div()
                .w(px(THUMB_W))
                .h(px(THUMB_H))
                .rounded(px(R_CONTROL))
                .bg(hsla(p.input_bg))
                .into_any_element(),
        };
        let caption = match busy {
            Some(_) if self.bg.pack.cancelling => format!("{name}: Cancelling..."),
            Some(done) => format!("{name}: {}", crate::bg_pack::mb(done)),
            None if downloaded => name.to_string(),
            None => format!("{name} (download)"),
        };
        let tip = match busy {
            Some(_) => format!("Downloading {name}..."),
            None if downloaded => format!("Use {name} as the picture"),
            None => format!("Download {name} and use it as the picture"),
        };
        let mut chip = div()
            .id(ElementId::Name(format!("bg-pack-{id}").into()))
            .vbox()
            .items_center()
            .gap(px(3.0))
            .p(px(4.0))
            .rounded(px(R_CARD))
            .border_2()
            .border_color(hsla(if on { p.accent } else { p.border }))
            .bg(hsla(if on { p.raised } else { p.input_bg }))
            .tab_index(0)
            .cursor_pointer()
            .child(
                div()
                    .opacity(if downloaded || busy.is_some() {
                        1.0
                    } else {
                        0.6
                    })
                    .child(face),
            )
            .child(
                div()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(if on { p.accent_fg } else { p.text }))
                    .child(caption),
            );
        chip = chip.on_click(cx.listener(move |this, _e, _w, cx| this.bg_pack_click(id, cx)));
        focus_ring(with_tooltip(chip, tip, *p), p).into_any_element()
    }

    /// Drop every GPU image texture held by this dialog (called when Settings closes).
    pub(crate) fn drop_gpu_images(&mut self, window: &mut Window) {
        self.bg.preview_img.drop_all(window);
        for (_, img) in self.bg.pack.thumbs.drain() {
            let _ = window.drop_image(img);
        }
        self.bg.pack.thumbs_started = false;
    }

    /// Invalidate the cached background picture preview after on-disk or cross-window file changes.
    pub(crate) fn invalidate_bg_preview(&mut self, cx: &mut Context<Self>) {
        self.bg.preview_img.invalidate();
        cx.notify();
    }

    /// Return `(ready_image, local_failed)` for the currently chosen global background picture,
    /// starting an off-UI-thread load whenever the chosen path changes (B3-13).
    pub(super) fn preview_image(
        &mut self,
        picture_failed: bool,
        cx: &mut Context<Self>,
    ) -> (Option<std::sync::Arc<gpui::RenderImage>>, bool) {
        let wanted = if picture_failed {
            None
        } else {
            bg_image::spec_of(&self.s).map(|sp| sp.path)
        };
        if wanted != self.bg.preview_img.path {
            let load_gen = self.bg.preview_img.loads.next();
            self.bg.preview_img.path = wanted.clone();
            if let Some(path) = wanted {
                self.bg.preview_img.set_state(PreviewImageState::Loading);
                crate::app::bg(
                    cx,
                    move || bg_image::load_preview(&path, PREVIEW_IMAGE_MAX_SIDE).ok(),
                    move |this, loaded, cx| {
                        // Never painted on any window: drop stale decode immediately rather than
                        // pinning CPU RAM in `retired`.
                        if !this.bg.preview_img.loads.is_current(load_gen) {
                            return;
                        }
                        match loaded {
                            Some(loaded) => {
                                this.bg
                                    .preview_img
                                    .set_state(PreviewImageState::Ready(loaded.image));
                            }
                            None => {
                                this.bg.preview_img.set_state(PreviewImageState::Failed);
                            }
                        }
                        cx.notify();
                    },
                );
            } else {
                self.bg.preview_img.set_state(PreviewImageState::Idle);
            }
        }
        (
            self.bg.preview_img.ready_image(),
            matches!(self.bg.preview_img.state, PreviewImageState::Failed),
        )
    }

    /// The Background pack row: every picture as a chip, then the buttons for all of them.
    fn bg_pack_row(&mut self, p: &Palette, cx: &mut Context<Self>) -> Div {
        if !self.bg.pack.probed {
            self.bg_pack_probe(None, cx);
        }
        if !self.bg.pack.thumbs_started {
            self.bg_pack_thumbs(cx);
        }
        let current = self
            .s
            .extra
            .get(bg_image::KEY)
            .and_then(|v| v.as_str())
            .and_then(crate::bg_pack::known_id);
        let running = self
            .bg
            .pack
            .job
            .as_ref()
            .map(|j| (j.current_id(), j.done()));
        let mut chips = div().hbox().flex_wrap().gap(px(8.0));
        for (id, name, _) in crate::bg_pack::PICTURES {
            let busy = running.and_then(|(cur, done)| (cur == Some(id)).then_some(done));
            let downloaded = self.bg.pack.present.contains(&id);
            chips = chips.child(self.bg_pack_chip(
                id,
                name,
                current == Some(id),
                downloaded,
                busy,
                p,
                cx,
            ));
        }
        let all_there = crate::bg_pack::complete(&self.bg.pack.present);
        let mut buttons = div().hbox_center().gap(px(8.0));
        buttons = if running.is_some() {
            buttons.child(
                Btn::secondary("bg-pack-cancel", "Cancel", p)
                    .on(cx.listener(|this, _e, _w, cx| this.bg_pack_cancel(cx))),
            )
        } else {
            buttons.child(
                Btn::secondary("bg-pack-all", "Download all", p)
                    .enabled(!all_there)
                    .on(cx.listener(|this, _e, _w, cx| this.bg_pack_download_all(cx))),
            )
        };
        buttons = buttons.child(
            Btn::secondary("bg-pack-remove", "Remove downloaded", p)
                .enabled(running.is_none() && !self.bg.pack.present.is_empty())
                .on(cx.listener(|this, _e, _w, cx| this.bg_pack_remove(cx))),
        );
        let mut col = div()
            .vbox()
            .gap(px(6.0))
            .child(message(
                format!(
                    "Click a picture to download it ({} each, {} in all) and use it. Nothing downloads until you click.",
                    crate::bg_pack::EACH_TEXT,
                    crate::bg_pack::SIZE_TEXT
                ),
                p.text_dim,
            ))
            .child(chips)
            .child(buttons);
        if let Some(why) = &self.bg.pack.error {
            col = col.child(message(why.clone(), p.danger));
        }
        col
    }

    fn bg_browse(&mut self, opacity_on_accept: Option<u8>, cx: &mut Context<Self>) {
        let token = self.bg.checks.next();
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose a background picture".into()),
        });
        cx.spawn(async move |this, cx| {
            let msg = match rx.await {
                Ok(Ok(Some(paths))) => {
                    if let Some(p) = paths.into_iter().next() {
                        let _ = this.update(cx, |d, cx| {
                            if !d.bg.checks.is_current(token) {
                                return;
                            }
                            let s = p.to_string_lossy().to_string();
                            d.bg.path.update(cx, |f, cx| f.set_text(&s, cx));
                            d.bg_try_path_with_token(token, s, opacity_on_accept, cx);
                        });
                    }
                    return;
                }
                Ok(Ok(None)) => return,
                Ok(Err(_)) => PICKER_UNAVAILABLE,
                Err(_) => PICKER_CLOSED,
            };
            let _ = this.update(cx, |d, cx| {
                if !d.bg.checks.is_current(token) {
                    return;
                }
                // No picker: the typed path is the way left, so the row draws it now.
                d.bg.type_fallback = true;
                d.bg.msg = Some((false, msg.to_string()));
                cx.notify();
            });
        })
        .detach();
    }

    // ----------------------------------------------------------- drawing

    /// A choice button with a tooltip. `disabled` set means it cannot be used now: dimmed, not
    /// clickable, and that text is the tooltip.
    #[allow(clippy::too_many_arguments)]
    fn bg_pill(
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        selected: bool,
        tip: String,
        disabled: Option<String>,
        p: &Palette,
        on_pick: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> crate::ui::widgets::Seg {
        crate::ui::widgets::segment(id, label, selected, p, on_pick)
            .disabled(disabled.is_some())
            .tooltip(disabled.unwrap_or(tip))
    }

    fn bg_presets(&mut self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let look = look_of(&self.s);
        let current = bg_effect::preset_of(&look);
        let theme_bg = p.bg;
        // One row, the three tiles sharing the width evenly.
        let mut row = div().hbox().gap(px(8.0));
        for preset in Preset::PICKABLE {
            let on = preset == current;
            let tile = div()
                .id(ElementId::Name(
                    format!("bg-preset-{}", preset.label()).into(),
                ))
                .flex()
                .flex_1()
                .min_w(px(0.0))
                .flex_col()
                .items_center()
                .gap(px(4.0))
                .p(px(5.0))
                .rounded(px(R_CARD))
                .border_1()
                .border_color(hsla(if on { p.accent } else { p.border }))
                .bg(hsla(if on { p.raised } else { p.input_bg }))
                .tab_index(0)
                .cursor_pointer()
                .child(swatch(preset, theme_bg, p.text))
                .child(
                    div()
                        .text_size(px(T_SMALL))
                        .text_color(hsla(if on { p.accent_fg } else { p.text }))
                        .child(preset.label()),
                )
                .on_click(cx.listener(move |this, _e, _w, cx| this.bg_pick_preset(preset, cx)));
            row = row.child(focus_ring(
                with_tooltip_max(tile, preset.tip(), *p, PRESET_TIP_WIDTH),
                p,
            ));
        }
        row
    }

    /// A 10 to 100% slider with its value and the GPU info icon, for `key` (the window opacity or
    /// the chrome opacity).
    fn bg_opacity_row(
        &mut self,
        key: &'static str,
        ids: (&'static str, &'static str),
        opacity: u8,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let me = cx.entity();
        let info = with_tooltip(
            div()
                .id(ids.1)
                .flex_none()
                .flex_center()
                .size(px(16.0))
                .rounded_full()
                .border_1()
                .border_color(hsla(p.text_dim))
                .text_size(px(11.0))
                .text_color(hsla(p.text_dim))
                .cursor_default()
                .child("i"),
            OPACITY_INFO,
            *p,
        );
        div()
            .hbox()
            // Slider, value and info icon are 296 wide: in a narrower column they wrap instead
            // of running under the row's "Reset to default".
            .flex_wrap()
            .min_w(px(0.0))
            .items_center()
            .gap_x(px(10.0))
            .gap_y(px(4.0))
            .child(slider(
                ids.0,
                f32::from(opacity),
                f32::from(bg_effect::min_for(key)),
                f32::from(bg_effect::SOLID),
                1.0,
                true,
                p,
                move |v, _w, app| {
                    me.update(app, |d, cx| d.bg_set_opacity(key, v.round() as u8, cx));
                },
            ))
            .child(
                div()
                    .w(px(40.0))
                    .flex_none()
                    .text_size(px(T_BODY))
                    .text_color(hsla(p.text))
                    .child(format!("{opacity}%")),
            )
            .child(info)
    }

    fn bg_effect_row(&mut self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let opacity = bg_effect::opacity(&self.s);
        // The effect is used while the terminal or the chrome is below 100%.
        let solid =
            opacity >= bg_effect::SOLID && bg_effect::chrome_opacity(&self.s) >= bg_effect::SOLID;
        let chosen = bg_effect::chosen_effect(&self.s);
        let mut segs: Vec<crate::ui::widgets::Seg> = Vec::new();
        let mut unavailable: Vec<String> = Vec::new();
        for (e, why) in bg_effect::availability(&bg_effect::system_support) {
            if let Some(w) = &why
                && !unavailable.contains(w)
            {
                unavailable.push(w.clone());
            }
            // While solid every option is shown disabled (the remembered one stays marked);
            // one the system cannot provide says why.
            let disabled = if solid {
                Some(ONLY_BELOW_100.to_string())
            } else {
                why.map(|w| format!("{} Not available: {w}.", e.tip()))
            };
            segs.push(Self::bg_pill(
                ElementId::Name(format!("bg-effect-{}", e.label()).into()),
                e.label(),
                chosen == e,
                e.tip().to_string(),
                disabled,
                p,
                cx.listener(move |this, _e, _w, cx| this.bg_set_effect(e, cx)),
            ));
        }
        let mut col = div()
            .vbox()
            .gap(px(2.0))
            .child(segmented("bg-effect", p, segs));
        if solid {
            col = col.child(message("Used when the opacity is below 100%.", p.text_dim));
        }
        if !unavailable.is_empty() && !solid {
            col = col.child(message(
                format!("Not available here: {}", unavailable.join("; ")),
                p.text_dim,
            ));
        }
        // Only the global layer's status belongs under the global rows; a profile's is drawn
        // under the Style tiles as that tab's (`bg_tab_status`).
        let global_status = cx
            .try_global::<crate::root::WindowStatus>()
            .is_none_or(|s| s.layer.is_global());
        if let Some(status) = cx.try_global::<crate::root::WindowStatus>()
            && status.layer.is_global()
            && status.plan.substituted()
            && let Some(used) = status.plan.used
        {
            col = col.child(message(
                format!(
                    "{} is not available on this system, so {} is used.",
                    status.plan.wanted.label(),
                    used.label()
                ),
                p.warn,
            ));
        }
        if !global_status {
            // The status is the tab in front's: nothing here says whether the choice can be applied.
            col = col.child(message(
                "Whether this effect can be applied is reported only while a tab that uses it is in front.",
                p.text_dim,
            ));
        }
        if global_status
            && let Some(why) = cx
                .try_global::<crate::backdrop_setting::Failure>()
                .and_then(|f| f.0.clone())
        {
            col = col.child(message(format!("Could not apply: {why}"), p.warn));
        } else if global_status
            && let Some(c) = cx
                .try_global::<crate::backdrop_setting::Caveat>()
                .and_then(|c| c.0.clone())
        {
            col = col.child(message(c, p.text_dim));
        }
        col
    }

    /// What the tab in front reports when its look is a profile's or the bookmark's, not the
    /// global settings': the picture that is not shown, the effect that is replaced, the material
    /// that could not be applied. Each says "In this tab (profile P): ...".
    fn bg_tab_status(&self, p: &Palette, cx: &mut Context<Self>) -> Option<Div> {
        let status = cx.try_global::<crate::root::WindowStatus>();
        let backdrop = cx
            .try_global::<crate::backdrop_setting::Failure>()
            .and_then(|f| f.0.clone());
        let mut lines =
            bg_effect::tab_status_lines(status.map(|s| (&s.layer, &s.plan)), backdrop.as_deref());
        lines.extend(
            cx.try_global::<bg_image::Failure>()
                .and_then(|f| f.in_tab()),
        );
        if lines.is_empty() {
            return None;
        }
        let mut col = div().vbox().gap(px(2.0));
        for l in lines {
            col = col.child(message(l, p.warn));
        }
        Some(col)
    }

    /// One colour square of the tint row: `c` is what is drawn, `pick` what a click writes.
    fn bg_tint_chip(
        id: String,
        c: Color,
        on: bool,
        tip: String,
        p: &Palette,
        on_pick: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> AnyElement {
        focus_ring(
            with_tooltip(
                div()
                    .id(ElementId::Name(id.into()))
                    .size(px(22.0))
                    .flex_none()
                    .rounded(px(R_CONTROL))
                    .border_2()
                    .border_color(hsla(if on { p.text } else { p.border }))
                    .bg(hsla(c))
                    .tab_index(0)
                    .cursor_pointer()
                    .on_click(on_pick),
                tip,
                *p,
            ),
            p,
        )
        .into_any_element()
    }

    /// The window tint: the current colour (opens the picker), its hex, and the way back to the
    /// theme's colour; under it, while open, the gradient picker and the swatches.
    fn bg_tint_row(&mut self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let theme_bg = p.bg;
        // The field and the picker follow a tint changed elsewhere after this draw, not during
        // it: a draw writes no widget state.
        if tint_follow_due(
            bg_effect::tint(&self.s),
            self.bg.tint_synced,
            self.bg.tint_follow_queued,
        ) {
            self.bg.tint_follow_queued = true;
            let this = cx.entity();
            cx.defer(move |cx| {
                this.update(cx, |t, cx| {
                    t.bg.tint_follow_queued = false;
                    t.bg_tint_follow(theme_bg, cx);
                    cx.notify();
                });
            });
        }
        let stored = bg_effect::tint(&self.s);
        let shown = stored.unwrap_or(theme_bg);
        let open = self.bg.tint_open;
        let toggle = cx.listener(|this, _e, _w, cx| this.bg_tint_toggle(cx));
        let current = Self::bg_tint_chip(
            "bg-tint-current".into(),
            shown,
            open,
            if open {
                "Hide the colour picker".into()
            } else {
                "Choose a colour".into()
            },
            p,
            toggle,
        );
        let mut line = div()
            .hbox()
            .flex_wrap()
            .items_center()
            .gap_x(px(8.0))
            .gap_y(px(4.0))
            .child(current)
            .child(
                div()
                    .w(px(92.0))
                    .flex_none()
                    .child(self.bg.tint_hex.clone()),
            )
            .child(
                Btn::secondary("bg-tint-pick", if open { "Done" } else { "Choose..." }, p)
                    .on(cx.listener(|this, _e, _w, cx| this.bg_tint_toggle(cx))),
            )
            .child(
                Btn::secondary("bg-tint-theme", "Theme colour", p)
                    .enabled(stored.is_some())
                    .on(cx
                        .listener(move |this, _e, _w, cx| this.bg_tint_swatch(None, theme_bg, cx))),
            );
        if stored.is_none() {
            line = line.child(
                div()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text_dim))
                    .child("Using the theme's background"),
            );
        }
        let mut col = div().vbox().gap(px(4.0)).child(line);
        // Where the tint is not drawn now, say why (it is remembered).
        let opacity = bg_effect::opacity(&self.s);
        let has_image = bg_image::spec_of(&self.s).is_some();
        // Only a see-through profile earns the "see-through tabs" wording; a tint that is merely
        // stored keeps the row with the plain one. (A bookmark's own opacity override is not
        // looked at: bookmarks are not listed here.)
        let profile_see_through = bg_effect::profile_see_through(&crate::app::profiles(cx));
        if let Some(note) = bg_effect::tint_note(has_image, opacity, profile_see_through) {
            col = col.child(message(note, p.text_dim));
        }
        if open {
            let me = cx.entity();
            let picker = color_picker(
                "bg-tint",
                self.bg.tint_hsv,
                &self.bg.tint_drag,
                p,
                move |hsv, _w, app| {
                    me.update(app, |d, cx| d.bg_tint_picked(hsv, cx));
                },
            );
            let mut chips = div()
                .hbox()
                .flex_wrap()
                .gap(px(6.0))
                .w(px(7.0 * 28.0))
                // Rows of swatches sit together at the top, not spread down the picker's height.
                .content_start()
                .flex_none();
            chips = chips.child(Self::bg_tint_chip(
                "bg-tint-swatch-theme".into(),
                theme_bg,
                stored.is_none(),
                format!("Theme colour ({})", theme_bg.to_hex()),
                p,
                cx.listener(move |this, _e, _w, cx| this.bg_tint_swatch(None, theme_bg, cx)),
            ));
            for (name, hex) in bg_effect::TINT_SWATCHES {
                let Some(c) = Color::parse_hex6(hex) else {
                    continue;
                };
                chips = chips.child(Self::bg_tint_chip(
                    format!("bg-tint-swatch-{hex}"),
                    c,
                    stored == Some(c),
                    format!("{name} ({hex})"),
                    p,
                    cx.listener(move |this, _e, _w, cx| this.bg_tint_swatch(Some(c), theme_bg, cx)),
                ));
            }
            let reveal = self.bg.tint_reveal.clone();
            let handle = self.scroll.clone();
            col = col.child(
                div()
                    .relative()
                    .hbox()
                    .flex_wrap()
                    .items_start()
                    .gap_x(px(12.0))
                    .gap_y(px(8.0))
                    .pt(px(4.0))
                    .child(picker)
                    .child(chips)
                    // Just opened: scroll the page so the whole picker shows.
                    .child(
                        gpui::canvas(
                            move |bounds, window, _cx| {
                                if reveal.replace(false) {
                                    crate::ui::scroll::ensure_visible(&handle, bounds);
                                    crate::ui::scroll::redraw_after_this_frame(window);
                                }
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .size_full(),
                    ),
            );
        }
        col
    }

    /// Open or close the tint picker; opening scrolls it into view.
    fn bg_tint_toggle(&mut self, cx: &mut Context<Self>) {
        self.bg.tint_open = !self.bg.tint_open;
        self.bg.tint_reveal.set(self.bg.tint_open);
        cx.notify();
    }

    /// The picture values the pack row has to answer for: the global one and every profile's.
    fn pack_values(&self, profiles: &[nekoterm_store::profiles::Profile]) -> Vec<String> {
        let mut v: Vec<String> = self.bg_value().into_iter().collect();
        v.extend(profiles.iter().filter_map(|p| {
            p.values
                .get(bg_image::KEY)
                .and_then(|x| x.as_str())
                .map(str::to_owned)
        }));
        v
    }

    /// Whether the window tint is used by tabs the global values do not show: a see-through
    /// profile, or a stored tint (see `bg_effect::controls_for`).
    fn tint_used_elsewhere(&self, profiles: &[nekoterm_store::profiles::Profile]) -> bool {
        bg_effect::profile_see_through(profiles) || bg_effect::tint(&self.s).is_some()
    }
    fn bg_image_row(&mut self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let has = bg_image::spec_of(&self.s).is_some();
        let typed = picture_row_types_path(self.bg.type_fallback);
        let mut col = div().vbox().gap(px(4.0)).child(
            div()
                .hbox()
                .gap(px(6.0))
                .child(if typed {
                    div().flex_1().child(self.bg.path.clone())
                } else {
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(T_BODY))
                        .text_color(hsla(if has { p.text } else { p.text_dim }))
                        .child(picture_summary(&bg_image::shown_text(&self.s)))
                })
                .child(
                    Btn::secondary("bg-image-browse", "Browse...", p)
                        .on(cx.listener(|this, _e, _w, cx| this.bg_browse(None, cx))),
                )
                .children(typed.then(|| {
                    Btn::secondary("bg-image-use", "Use", p)
                        .on(cx.listener(|this, _e, _w, cx| this.bg_use_typed_path(cx)))
                }))
                .child(
                    Btn::secondary("bg-image-remove", "Remove", p)
                        .enabled(has)
                        .on(cx.listener(|this, _e, _w, cx| this.bg_remove_image(cx))),
                ),
        );
        if let Some((ok, m)) = &self.bg.msg {
            col = col.child(message(m.clone(), if *ok { p.ok } else { p.danger }));
        }
        // The failure is the tab in front's: while that tab does not use this picture, nothing
        // here says whether it can be shown.
        if has
            && cx
                .try_global::<bg_image::Failure>()
                .is_some_and(|f| !f.layer.is_global())
        {
            col = col.child(message(
                "Whether this picture can be shown is reported only while a tab that uses it is in front.",
                p.text_dim,
            ));
        }
        if let Some(why) = cx
            .try_global::<bg_image::Failure>()
            .and_then(|f| f.under_global().map(str::to_owned))
        {
            col = col.child(message(format!("The picture is not shown: {why}"), p.warn));
        }
        col
    }

    fn bg_fit_row(&mut self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let spec = bg_image::spec_of(&self.s);
        let cur = spec.as_ref().map_or(Fit::Fill, |s| s.fit);
        let enabled = spec.is_some();
        let tips = [
            "Covers the whole area; the edges that do not fit are cut off.",
            "Shows the whole picture; the rest of the area shows the background colour.",
            "Keeps the picture's own size.",
            "Repeats the picture to cover the area.",
        ];
        let segs: Vec<crate::ui::widgets::Seg> = Fit::ALL
            .iter()
            .zip(tips)
            .map(|(f, tip)| {
                let f = *f;
                Self::bg_pill(
                    ElementId::Name(format!("bg-fit-{}", f.stored()).into()),
                    f.label(),
                    cur == f,
                    tip.to_string(),
                    (!enabled).then(|| "Choose a picture first.".to_string()),
                    p,
                    cx.listener(move |this, _e, _w, cx| {
                        this.bg_set(bg_image::FIT_KEY, Some(json!(f.stored())), cx);
                        this.flush(cx);
                    }),
                )
            })
            .collect();
        div().child(segmented("bg-fit", p, segs))
    }

    fn bg_position_row(&mut self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let spec = bg_image::spec_of(&self.s);
        let cur = spec.as_ref().map_or(Position::Center, |s| s.position);
        let me = cx.entity();
        position_grid("bg-pos", cur, spec.is_some(), p, move |pos, _w, app| {
            me.update(app, |d, cx| {
                d.bg_set(bg_image::POSITION_KEY, Some(json!(pos.stored())), cx);
                d.flush(cx);
            });
        })
    }

    fn bg_dim_row(&mut self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let spec = bg_image::spec_of(&self.s);
        let dim = spec.as_ref().map_or(bg_image::DEFAULT_DIM, |s| s.dim);
        let me = cx.entity();
        div()
            .hbox_center()
            .gap(px(10.0))
            .child(slider(
                "bg-dim",
                f32::from(dim),
                0.0,
                f32::from(bg_image::MAX_DIM),
                1.0,
                spec.is_some(),
                p,
                move |v, _w, app| {
                    me.update(app, |d, cx| {
                        d.bg_set(bg_image::DIM_KEY, Some(json!(v.round() as i64)), cx);
                        let now = Instant::now();
                        if d.bg
                            .last_flush
                            .is_none_or(|t| now.duration_since(t) > Duration::from_millis(70))
                        {
                            d.bg.last_flush = Some(now);
                            d.flush(cx);
                        }
                    });
                },
            ))
            .child(
                div()
                    .w(px(40.0))
                    .flex_none()
                    .text_size(px(T_BODY))
                    .text_color(hsla(p.text))
                    .child(format!("{dim}%")),
            )
    }

    fn bg_contrast_row(&mut self, p: &Palette, cx: &mut Context<Self>) -> Div {
        use nekoterm_store::settings_registry::{Kind, find};
        let cur = self
            .s
            .extra
            .get(crate::readable::KEY)
            .and_then(|v| v.as_str())
            .unwrap_or("auto")
            .to_string();
        let choices = match find(crate::readable::KEY).map(|i| i.kind) {
            Some(Kind::Choice(c)) => c,
            _ => &[],
        };
        let segs: Vec<crate::ui::widgets::Seg> = choices
            .iter()
            .map(|c| {
                let value = c.value;
                let tip = match value {
                    "auto" => "Uses 4.5 : 1 when a picture is set or the window is see-through; otherwise leaves colours alone.",
                    "off" => "Never changes text colours.",
                    "3" => "3 : 1: large text.",
                    "4.5" => "4.5 : 1: the usual minimum for readable text.",
                    _ => "7 : 1: the strictest common level.",
                };
                Self::bg_pill(
                    ElementId::Name(format!("bg-contrast-{value}").into()),
                    c.label,
                    cur == value,
                    tip.to_string(),
                    None,
                    p,
                    cx.listener(move |this, _e, _w, cx| {
                        if value == "auto" {
                            this.bg_set(crate::readable::KEY, None, cx);
                        } else {
                            this.bg_set(crate::readable::KEY, Some(json!(value)), cx);
                        }
                        this.flush(cx);
                    }),
                )
            })
            .collect();
        div().child(segmented("bg-contrast", p, segs))
    }

    /// The whole Look section: the preset tiles are the one control; the rest follows the
    /// preset (`bg_effect::controls_for`). The stored settings are the same as before.
    /// The Background page: the choices that make the look (style, opacity, tint, picture) in
    /// view; how the picture sits, the sidebar opacity, the effect behind the window, the
    /// minimum contrast and `unfocused_dim` (the page's last row, drawn by the caller) behind
    /// the page's Advanced fold. A search hit on a folded row opens the fold.
    pub(super) fn render_background(
        &mut self,
        unfocused_dim: gpui::AnyElement,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut adv: Vec<gpui::AnyElement> = Vec::new();
        let look = look_of(&self.s);
        let any_material = bg_effect::choice_visible(&bg_effect::system_support);
        // The tint is used by tabs this page's values do not describe: a profile that is
        // see-through, or a tint that is stored (it stays after the look goes solid).
        let profiles = crate::app::profiles(cx);
        let used_elsewhere = self.tint_used_elsewhere(&profiles);
        let show = bg_effect::controls_for(
            bg_effect::preset_of(&look),
            look.opacity,
            bg_effect::chrome_opacity(&self.s),
            any_material,
            self.bg.wanted,
            used_elsewhere,
        );
        // The tiles and rows below are the Settings (global) values. Local tabs use them unless
        // the default profile sets its own: say so under the tiles rather than draw rows from a
        // look the tabs do not have.
        let mut presets = div().vbox().gap(px(4.0)).child(self.bg_presets(p, cx));
        if let Some(name) = self
            .default_layer
            .as_ref()
            .and_then(|d| d.sets_look(&self.s))
        {
            presets = presets.child(message(super::profiles::look_note(&name), p.text_dim));
        }
        if let Some(status) = self.bg_tab_status(p, cx) {
            presets = presets.child(status);
        }
        // A pack picture named by the global value or by a profile that is not downloaded: its
        // row is drawn (below) even when the global look has no picture.
        let pack_values = self.pack_values(&profiles);
        if pack_values
            .iter()
            .any(|v| crate::bg_pack::id_of(v).is_some())
            && !self.bg.pack.probed
        {
            self.bg_pack_probe(None, cx);
        }
        let pack_missing = self.bg.pack.probed
            && !crate::bg_pack::missing_pictures(
                pack_values.iter().map(String::as_str),
                &self.bg.pack.present,
            )
            .is_empty();
        let mut col = div()
            .vbox()
            .child(super::search::scoped_title(
                crate::app::SettingsSection::Background,
                "look",
                "Look",
                p,
            ))
            .child(form_row_stacked(
                "Style",
                Some("Pick one; the controls below follow it".into()),
                presets,
                p,
            ));
        if show.opacity {
            let opacity = self.bg_opacity_row(
                bg_effect::OPACITY_KEY,
                ("bg-opacity", "bg-opacity-info"),
                bg_effect::opacity(&self.s),
                p,
                cx,
            );
            col = col.child(self.setting_row(
                bg_effect::OPACITY_KEY,
                form_row(
                    "Window opacity",
                    Some("The terminal area, 10 to 100%. Solid at 100%".into()),
                    opacity,
                    p,
                ),
                p,
                cx,
            ));
        }
        // Always present: the chrome is see-through on its own, whatever the look.
        let chrome = self.bg_opacity_row(
            bg_effect::CHROME_OPACITY_KEY,
            ("bg-chrome-opacity", "bg-chrome-opacity-info"),
            bg_effect::chrome_opacity(&self.s),
            p,
            cx,
        );
        let chrome_hint = chrome_opacity_hint(bg_effect::chrome_opacity(&self.s), p);
        adv.push(
            self.setting_row(
                bg_effect::CHROME_OPACITY_KEY,
                form_row(
                    "Sidebar, tabs and toolbar",
                    Some(chrome_hint.into()),
                    chrome,
                    p,
                ),
                p,
                cx,
            )
            .into_any_element(),
        );
        // Anything see-through uses the effect (the terminal, a picture, or a faded chrome), and
        // there is a choice only where the system has a material (`bg_effect::behind_choice_shown`).
        if show.effect {
            let effect = self.bg_effect_row(p, cx);
            adv.push(
                self.setting_row_stacked(
                    bg_effect::EFFECT_KEY,
                    form_row_stacked("Behind the window", None, effect, p),
                    p,
                    cx,
                )
                .into_any_element(),
            );
        }
        // The colour of the see-through window (`bg_effect::tint_shown`).
        if !show.tint {
            // The row is gone: its picker does not reopen by itself when the row comes back.
            self.bg.tint_open = false;
            self.bg.tint_drag.set(None);
        }
        if show.tint {
            let tint = self.bg_tint_row(p, cx);
            adv.push(
                self.setting_row_stacked(
                    bg_effect::TINT_KEY,
                    form_row_stacked(
                        "Window tint",
                        Some("the colour of the see-through window".into()),
                        tint,
                        p,
                    ),
                    p,
                    cx,
                )
                .into_any_element(),
            );
        }
        if show.picture {
            let image = self.bg_image_row(p, cx);
            let pack = self.bg_pack_row(p, cx);
            let fit = self.bg_fit_row(p, cx);
            let pos = self.bg_position_row(p, cx);
            let dim = self.bg_dim_row(p, cx);
            col = col
                .child(self.setting_row_stacked(
                    bg_image::KEY,
                    form_row_stacked(
                        "Picture",
                        Some("PNG, JPEG, WebP, GIF or BMP, up to 20 MB. Pictures made for NekoTerm are under Advanced.".into()),
                        image,
                        p,
                    ),
                    p,
                    cx,
                ));
            adv.push(
                form_row_stacked(
                    "Background pack",
                    Some("Optional pictures, downloaded from NekoTerm's releases".into()),
                    pack,
                    p,
                )
                .into_any_element(),
            );
            adv.push(
                self.setting_row_stacked(
                    bg_image::FIT_KEY,
                    form_row_stacked("Picture fit", None, fit, p),
                    p,
                    cx,
                )
                .into_any_element(),
            );
            adv.push(
                self.setting_row(
                    bg_image::POSITION_KEY,
                    form_row("Picture position", None, pos, p),
                    p,
                    cx,
                )
                .into_any_element(),
            );
            adv.push(
                self.setting_row(
                    bg_image::DIM_KEY,
                    form_row(
                        "Picture dimming",
                        Some("keeps text readable".into()),
                        dim,
                        p,
                    ),
                    p,
                    cx,
                )
                .into_any_element(),
            );
        }
        if !show.picture && pack_missing {
            let pack = self.bg_pack_row(p, cx);
            col = col.child(form_row_stacked(
                "Background pack",
                Some("A picture used by these settings or by a profile is not downloaded".into()),
                pack,
                p,
            ));
        }
        let contrast = self.bg_contrast_row(p, cx);
        adv.push(
            self.setting_row_stacked(
                crate::readable::KEY,
                form_row_stacked(
                    "Minimum contrast",
                    Some("adjusts hard-to-read text colours".into()),
                    contrast,
                    p,
                ),
                p,
                cx,
            )
            .into_any_element(),
        );
        adv.push(unfocused_dim);
        col.child(self.advanced_fold(crate::app::SettingsSection::Background, adv, p, cx))
    }
}

/// The nine positions as a small grid of squares (the chosen one filled).
pub fn position_grid(
    id: &'static str,
    cur: Position,
    enabled: bool,
    p: &Palette,
    on_pick: impl Fn(Position, &mut Window, &mut App) + Clone + 'static,
) -> Div {
    let mut grid = div().vbox().gap(px(3.0));
    for r in 0..3 {
        let mut line = div().hbox().gap(px(3.0));
        for c in 0..3 {
            let pos = Position::ALL[r * 3 + c];
            let on = pos == cur;
            let mut cell = div()
                .id(ElementId::Name(format!("{id}-{}", pos.stored()).into()))
                .size(px(20.0))
                .rounded(px(R_CONTROL))
                .border_1()
                .border_color(hsla(if on { p.accent } else { p.border }))
                .bg(hsla(if on { p.accent } else { p.input_bg }));
            if enabled {
                let pick = on_pick.clone();
                cell = cell
                    .tab_index(0)
                    .cursor_pointer()
                    .on_click(move |_e, w, app| pick(pos, w, app));
            } else {
                cell = cell.opacity(0.5);
            }
            line = line.child(focus_ring(cell, p));
        }
        grid = grid.child(line);
    }
    grid
}

// ---------------------------------------------------------------------------
// The same settings in a profile (Settings > Profiles)
// ---------------------------------------------------------------------------

/// The colours offered for a tab (a profile's; a bookmark uses its own colour field).
pub const TINTS: [(&str, &str); 8] = [
    ("Red", "#dc2626"),
    ("Orange", "#ea580c"),
    ("Amber", "#ca8a04"),
    ("Green", "#16a34a"),
    ("Teal", "#0d9488"),
    ("Blue", "#2563eb"),
    ("Purple", "#9333ea"),
    ("Pink", "#db2777"),
];

/// Whether a profile-page row for this key is drawn by `pf_bg_control`.
pub fn is_profile_bg_key(key: &str) -> bool {
    matches!(
        key,
        bg_effect::OPACITY_KEY
            | bg_effect::EFFECT_KEY
            | bg_image::KEY
            | bg_image::POSITION_KEY
            | bg_image::DIM_KEY
            | crate::tab_tint::KEY
            | nekoterm_store::env_label::PROFILE_KEY
    )
}

/// A number slider with its value beside it, for the profile page.
fn pf_percent_slider(
    id: &'static str,
    n: f32,
    min: f32,
    max: f32,
    p: &Palette,
    on_change: impl Fn(f32, &mut Window, &mut App) + Clone + 'static,
) -> AnyElement {
    div()
        .hbox_center()
        .gap(px(10.0))
        .child(slider(id, n, min, max, 1.0, true, p, on_change))
        .child(
            div()
                .text_size(px(T_BODY))
                .text_color(hsla(p.text))
                .child(format!("{}%", n as i64)),
        )
        .into_any_element()
}

impl SettingsDialog {
    /// A profile's picture: check it off the UI thread, then store its path in the profile.
    pub(super) fn pf_pick_image(&mut self, cx: &mut Context<Self>) {
        let Some(target_id) = self.pf.selected.clone() else {
            return;
        };
        let token = self.pf.image_checks.next();
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose a background picture".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let _ = this.update(cx, |d, cx| {
                if !d.pf.image_checks.is_current(token)
                    || d.pf.selected.as_deref() != Some(target_id.as_str())
                {
                    return;
                }
                let target_id = target_id.clone();
                crate::app::bg(
                    cx,
                    move || {
                        let s = path.display().to_string();
                        bg_image::check_path_text(&s)?;
                        bg_image::check_file(&path).map(|_| s)
                    },
                    move |this: &mut SettingsDialog, r, cx| {
                        if !this.pf.image_checks.is_current(token)
                            || this.pf.selected.as_deref() != Some(target_id.as_str())
                        {
                            return;
                        }
                        match r {
                            Ok(s) => this.pf_set_value(bg_image::KEY, Some(json!(s)), cx),
                            Err(e) => this.pf_show_error(e, cx),
                        }
                    },
                );
            });
        })
        .detach();
    }

    /// The control for a background-related row of the Profiles page; `None` for other keys.
    pub(super) fn pf_bg_control(
        &self,
        info: &'static nekoterm_store::settings_registry::SettingInfo,
        state: &super::profiles::RowState,
        solid: bool,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let key = info.key;
        let v = state.effective().clone();
        let me = cx.entity();
        let number = v.as_f64().unwrap_or(0.0) as f32;
        let el: AnyElement = match key {
            bg_effect::OPACITY_KEY => pf_percent_slider(
                "pf-bg-opacity",
                number,
                f32::from(bg_effect::MIN_OPACITY),
                f32::from(bg_effect::SOLID),
                p,
                move |x, _w, app| {
                    me.update(app, |d, cx| {
                        d.pf_set_value(bg_effect::OPACITY_KEY, Some(json!(x.round() as i64)), cx)
                    });
                },
            ),
            bg_image::DIM_KEY => pf_percent_slider(
                "pf-bg-dim",
                number,
                0.0,
                f32::from(bg_image::MAX_DIM),
                p,
                move |x, _w, app| {
                    me.update(app, |d, cx| {
                        d.pf_set_value(bg_image::DIM_KEY, Some(json!(x.round() as i64)), cx)
                    });
                },
            ),
            bg_effect::EFFECT_KEY => {
                let cur = bg_effect::parse_effect(v.as_str().unwrap_or_default());
                let segs: Vec<crate::ui::widgets::Seg> = Effect::PICKABLE
                    .iter()
                    .map(|e| {
                        let e = *e;
                        let me = me.clone();
                        Self::bg_pill(
                            ElementId::Name(format!("pf-bg-effect-{}", e.label()).into()),
                            e.label(),
                            cur == e,
                            e.tip().to_string(),
                            solid.then(|| ONLY_BELOW_100.to_string()),
                            p,
                            move |_e, _w, app| {
                                me.update(app, |d, cx| {
                                    d.pf_set_value(
                                        bg_effect::EFFECT_KEY,
                                        Some(json!(e.stored())),
                                        cx,
                                    )
                                });
                            },
                        )
                    })
                    .collect();
                segmented("pf-bg-effect", p, segs).into_any_element()
            }
            bg_image::POSITION_KEY => {
                let cur = Position::parse(v.as_str().unwrap_or_default());
                position_grid("pf-bg-pos", cur, true, p, move |pos, _w, app| {
                    me.update(app, |d, cx| {
                        d.pf_set_value(bg_image::POSITION_KEY, Some(json!(pos.stored())), cx)
                    });
                })
                .into_any_element()
            }
            bg_image::KEY => {
                let path = v.as_str().unwrap_or_default().trim().to_string();
                let shown = if path.is_empty() {
                    "No picture".to_string()
                } else if crate::bg_pack::id_of(&path).is_some() {
                    crate::bg_pack::shown(&path)
                } else {
                    std::path::Path::new(&path)
                        .file_name()
                        .map_or(path.clone(), |n| n.to_string_lossy().to_string())
                };
                let mut row = div()
                    .hbox_center()
                    .flex_wrap()
                    .gap(px(8.0))
                    .child(
                        Btn::secondary("pf-bg-image-choose", "Choose...", p)
                            .on(cx.listener(|this, _e, _w, cx| this.pf_pick_image(cx))),
                    )
                    .child(
                        Btn::secondary("pf-bg-image-none", "No picture", p).on(cx.listener(
                            |this, _e, _w, cx| {
                                this.pf.image_checks.next();
                                this.pf_set_value(bg_image::KEY, Some(json!("")), cx);
                            },
                        )),
                    )
                    .child(
                        div()
                            .text_size(px(T_SMALL))
                            .text_color(hsla(p.text_dim))
                            .child(crate::ui::display::display_text(&shown, 40)),
                    );
                // A pack picture is a file in the pack folder: without it the tab shows no
                // picture, so say so here, where the choice is made, and offer the download.
                if let Some((id, downloaded)) =
                    crate::bg_pack::pack_state(&path, &self.bg.pack.present)
                    && self.bg.pack.probed
                {
                    let running = self
                        .bg
                        .pack
                        .job
                        .as_ref()
                        .map(|j| (j.current_id(), j.done()));
                    let (text, warn) = match running {
                        Some((cur, done)) if cur == Some(id) => {
                            (format!("Downloading: {}", crate::bg_pack::mb(done)), false)
                        }
                        _ if downloaded => ("Downloaded".to_string(), false),
                        _ => ("Not downloaded: tabs show no picture".to_string(), true),
                    };
                    row = row.child(
                        div()
                            .text_size(px(T_SMALL))
                            .text_color(hsla(if warn { p.warn } else { p.text_dim }))
                            .child(text),
                    );
                    if !downloaded {
                        row = row.child(
                            Btn::secondary("pf-bg-pack-download", "Download", p)
                                .enabled(running.is_none())
                                .on(cx.listener(move |this, _e, _w, cx| {
                                    if this.bg.pack.job.is_none() {
                                        this.bg_pack_start(vec![id], None, false, cx);
                                    }
                                })),
                        );
                    }
                }
                row.into_any_element()
            }
            nekoterm_store::env_label::PROFILE_KEY => {
                let cur = v.as_str().unwrap_or_default().to_string();
                let all = nekoterm_store::env_label::labels(
                    self.s.extra.get(nekoterm_store::env_label::SETTING_KEY),
                );
                let mut row = div().hbox().flex_wrap().items_center().gap(px(6.0));
                let mut options: Vec<(String, String)> = vec![(String::new(), "None".into())];
                options.extend(all.iter().map(|l| (l.id.clone(), l.name.clone())));
                for (id, name) in options {
                    let on = cur == id;
                    let click_id = id.clone();
                    row = row.child(focus_ring(
                        div()
                            .id(ElementId::Name(format!("pf-env-{id}").into()))
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(px(R_CONTROL))
                            .border_1()
                            .border_color(hsla(if on { p.accent } else { p.border }))
                            .text_size(px(T_SMALL))
                            .text_color(hsla(p.text))
                            .tab_index(0)
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _e, _w, cx| {
                                this.pf_set_value(
                                    nekoterm_store::env_label::PROFILE_KEY,
                                    Some(json!(click_id.clone())),
                                    cx,
                                )
                            }))
                            .child(name),
                        p,
                    ));
                }
                row.into_any_element()
            }
            crate::tab_tint::KEY => {
                let cur = crate::tab_tint::parse(v.as_str().unwrap_or_default());
                let mut row = div().hbox_center().gap(px(6.0));
                row = row.child(focus_ring(
                    with_tooltip(
                        div()
                            .id("pf-tint-none")
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(px(R_CONTROL))
                            .border_1()
                            .border_color(hsla(if cur.is_none() { p.accent } else { p.border }))
                            .text_size(px(T_SMALL))
                            .text_color(hsla(p.text))
                            .tab_index(0)
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _e, _w, cx| {
                                this.pf_set_value(crate::tab_tint::KEY, Some(json!("")), cx)
                            }))
                            .child("None"),
                        "No colour on the tab",
                        *p,
                    ),
                    p,
                ));
                for (name, hex) in TINTS {
                    let c = crate::tab_tint::parse(hex).unwrap_or_default();
                    let on = cur == Some(c);
                    row = row.child(focus_ring(
                        with_tooltip(
                            div()
                                .id(ElementId::Name(format!("pf-tint-{name}").into()))
                                .size(px(22.0))
                                .rounded(px(R_CONTROL))
                                .border_2()
                                .border_color(hsla(if on { p.text } else { p.border }))
                                .bg(hsla(c))
                                .tab_index(0)
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _e, _w, cx| {
                                    this.pf_set_value(
                                        crate::tab_tint::KEY,
                                        Some(json!(c.to_hex())),
                                        cx,
                                    )
                                })),
                            name,
                            *p,
                        ),
                        p,
                    ));
                }
                row.into_any_element()
            }
            _ => return None,
        };
        Some(el)
    }
}

/// The line under the chrome opacity row. Below the palette's `chrome_text_floor` no text colour
/// keeps 4.5:1 on the chrome when a bright window is behind it, so the row says so.
fn chrome_opacity_hint(chrome: u8, p: &Palette) -> String {
    let base = "Their own opacity, 10 to 100%, apart from the terminal. Solid at 100%";
    let floor = (p.chrome_text_floor * 100.0).round() as u8;
    if chrome < floor {
        format!("{base}. Below {floor}%, their text can be hard to read over a bright window")
    } else {
        base.to_string()
    }
}

#[cfg(test)]
mod chrome_hint_tests {
    use super::*;
    use nekoterm_store::theme::builtin_themes;

    #[test]
    fn the_chrome_row_warns_only_below_the_themes_floor() {
        let p = Palette::from_theme(&builtin_themes()[0]);
        let floor = (p.chrome_text_floor * 100.0).round() as u8;
        assert!(
            floor > bg_effect::MIN_OPACITY && floor < bg_effect::SOLID,
            "{floor}"
        );
        assert!(!chrome_opacity_hint(bg_effect::SOLID, &p).contains("hard to read"));
        assert!(!chrome_opacity_hint(floor, &p).contains("hard to read"));
        assert!(chrome_opacity_hint(floor - 1, &p).contains(&format!("Below {floor}%")));
    }

    #[test]
    fn the_picture_row_is_one_line_and_types_a_path_only_when_the_picker_failed() {
        assert!(!picture_row_types_path(false));
        assert!(picture_row_types_path(true));
        assert_eq!(picture_summary(""), "No picture");
        assert_eq!(picture_summary("  "), "No picture");
        assert!(picture_summary("/a/b/c.png").contains("c.png"));
        assert!(picture_summary(&"x".repeat(500)).chars().count() <= 81);
        // The failure text names no system error (a D-Bus name, "ZBus").
        for t in [PICKER_UNAVAILABLE, PICKER_CLOSED] {
            assert!(!t.to_lowercase().contains("zbus"), "{t}");
            assert!(!t.contains("Error"), "{t}");
        }
    }

    #[test]
    fn a_tint_changed_elsewhere_is_followed_once_after_the_draw() {
        let red = Color::parse_hex6("#ff0000");
        assert!(tint_follow_due(red, None, false));
        assert!(!tint_follow_due(red, None, true), "already queued");
        assert!(!tint_follow_due(red, red, false), "in step");
    }

    #[test]
    fn clearing_the_tint_field_means_the_theme_colour() {
        assert_eq!(typed_tint(""), Some(None));
        assert_eq!(typed_tint("   "), Some(None));
        assert_eq!(
            typed_tint("#102030"),
            Some(Some(Color::new(0x10, 0x20, 0x30)))
        );
        assert_eq!(
            typed_tint(" 102030 "),
            Some(Some(Color::new(0x10, 0x20, 0x30)))
        );
        assert_eq!(typed_tint("#abc"), Some(Some(Color::new(0xaa, 0xbb, 0xcc))));
        // Half-typed or wrong: nothing is written.
        assert_eq!(typed_tint("#10"), None);
        assert_eq!(typed_tint("red"), None);
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn chosen_picture_loads_into_preview_and_clears_when_removed(cx: &mut gpui::TestAppContext) {
        use crate::app::SettingsSection;
        use gpui::{VisualTestContext, size};

        let dir = tempfile::tempdir().expect("tempdir");
        let img_path = dir.path().join("sample.png");
        let img = image::RgbaImage::from_pixel(32, 24, image::Rgba([40, 120, 200, 255]));
        img.save(&img_path).expect("save png");

        let store = nekoterm_store::Store::open_in_memory().unwrap();
        store
            .update_settings(|s| {
                s.extra.insert(
                    bg_image::KEY.to_string(),
                    json!(img_path.to_string_lossy().to_string()),
                );
            })
            .unwrap();
        let saved = store.settings().unwrap();
        let svc = crate::app::Services::new(store);
        cx.update(|app| {
            app.set_global(svc.clone());
            app.set_global(crate::app::SettingsGlobal(std::sync::Arc::new(saved)));
        });

        let (dialog, cx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            SettingsDialog::new(SettingsSection::Background, window, cx)
        });
        cx.simulate_resize(size(px(1000.0), px(640.0)));
        cx.run_until_parked();

        // Wait for the off-thread preview decode to land.
        let deadline = Instant::now() + Duration::from_secs(5);
        while dialog.read_with(cx, |d, _| d.bg.preview_img.ready_image().is_none()) {
            assert!(
                Instant::now() < deadline,
                "chosen picture should decode into Settings preview"
            );
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }
        let first_img = dialog.read_with(cx, |d, _| {
            assert_eq!(d.bg.preview_img.path.as_deref(), Some(img_path.as_path()));
            d.bg.preview_img.ready_image().expect("ready image")
        });

        // Overwrite the file on disk and invalidate: reloads a fresh RenderImage and retires the old one.
        let img2 = image::RgbaImage::from_pixel(32, 24, image::Rgba([200, 40, 40, 255]));
        img2.save(&img_path).expect("save png 2");
        dialog.update(cx, |d, cx| {
            d.invalidate_bg_preview(cx);
            assert!(!d.bg.preview_img.retired.is_empty());
        });
        cx.run_until_parked();
        let deadline = Instant::now() + Duration::from_secs(5);
        while dialog.read_with(cx, |d, _| d.bg.preview_img.ready_image().is_none()) {
            assert!(Instant::now() < deadline, "replaced picture should reload");
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }
        let second_img = dialog.read_with(cx, |d, _| {
            d.bg.preview_img.ready_image().expect("reloaded image")
        });
        assert!(!std::sync::Arc::ptr_eq(&first_img, &second_img));

        // drop_gpu_images releases active + retired textures and bumps generation.
        dialog.update_in(cx, |d, window, _| {
            d.drop_gpu_images(window);
            assert!(d.bg.preview_img.ready_image().is_none());
            assert!(d.bg.preview_img.retired.is_empty());
            assert!(d.bg.preview_img.path.is_none());
        });

        // A missing/corrupt picture transitions explicitly to Failed (never stuck in Loading).
        let missing_path = dir.path().join("does-not-exist.png");
        dialog.update(cx, |d, cx| {
            d.s.extra.insert(
                bg_image::KEY.to_string(),
                json!(missing_path.to_string_lossy().to_string()),
            );
            let (img, failed) = d.preview_image(false, cx);
            assert!(img.is_none());
            assert!(!failed);
            assert!(matches!(d.bg.preview_img.state, PreviewImageState::Loading));
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !dialog.read_with(cx, |d, _| {
            matches!(d.bg.preview_img.state, PreviewImageState::Failed)
        }) {
            assert!(
                Instant::now() < deadline,
                "missing picture must transition to Failed"
            );
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }
        dialog.update(cx, |d, cx| {
            let (img, failed) = d.preview_image(false, cx);
            assert!(img.is_none());
            assert!(failed);
        });

        // Clearing the picture resets back to Idle cleanly.
        dialog.update(cx, |d, cx| {
            d.s.extra.remove(bg_image::KEY);
            let (img, failed) = d.preview_image(false, cx);
            assert!(img.is_none());
            assert!(!failed);
            assert!(d.bg.preview_img.path.is_none());
            assert!(matches!(d.bg.preview_img.state, PreviewImageState::Idle));
        });

        // Opening Settings on Terminal section does not eagerly decode the background picture.
        let (term_dialog, cx_term): (_, &mut VisualTestContext) =
            cx.add_window_view(|window, cx| {
                SettingsDialog::new(SettingsSection::Terminal, window, cx)
            });
        cx_term.simulate_resize(size(px(1000.0), px(640.0)));
        cx_term.run_until_parked();
        term_dialog.read_with(cx_term, |d, _| {
            assert!(
                d.bg.preview_img.path.is_none(),
                "Terminal section must not eagerly decode background preview"
            );
            assert!(matches!(d.bg.preview_img.state, PreviewImageState::Idle));
        });
    }
}
