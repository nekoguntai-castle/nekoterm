//! Keeping the window's look in step with the settings: the opacity and effect of the window
//! (decided from the active tab's resolved settings, so a profile can be see-through while another
//! is solid), the background picture of each pane (decoded off the main thread) and the colour of
//! each tab. The decisions are `bg_effect`, `bg_image`, `readable` and `tab_tint`; this file
//! gathers the facts and acts.

use super::*;
use crate::bg_effect::{self, Mode, Plan};
use crate::bg_image::{self, Lookup};
use nekoterm_store::profiles::resolve;

/// What the window is in force (after any fallback or failure), for the terminals' fill.
#[derive(Clone, Copy, Debug)]
pub(super) struct WindowLook {
    pub mode: Mode,
    pub alpha: f32,
}

impl WindowLook {
    pub const SOLID: WindowLook = WindowLook {
        mode: Mode::Solid,
        alpha: 1.0,
    };

    pub fn see_through(&self) -> bool {
        self.mode != Mode::Solid
    }
}

/// Set for the settings page: the plan for the active tab and what came of it.
pub struct WindowStatus {
    pub plan: Plan,
}
impl gpui::Global for WindowStatus {}

impl Root {
    /// The resolved settings of a pane (global, profile, the bookmark's overrides).
    fn resolved_for(&self, l: &Layers) -> AppSettings {
        resolve(&self.settings, self.profile_for(l), &l.overrides).values
    }

    fn active_layers(&self) -> Layers {
        self.ws
            .active_pane()
            .map(|(_, p)| p.layers.clone())
            .unwrap_or_default()
    }

    /// Opacity and effect of the window, from the active tab. Applies a change to the window and
    /// remembers what is really in force; a failure leaves the window solid and is shown on the
    /// settings page, and the next call tries again.
    pub(super) fn sync_window_effect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let l = self.active_layers();
        let plan = bg_effect::plan_for(&self.resolved_for(&l));
        if cx
            .try_global::<WindowStatus>()
            .is_none_or(|s| s.plan != plan)
        {
            cx.set_global(WindowStatus { plan });
        }
        if plan.mode == self.window.mode && self.backdrop_failure.is_none() {
            self.window.alpha = plan.alpha();
            return;
        }
        let done = match plan.mode {
            Mode::Solid => crate::backdrop_setting::apply_to_window(
                window,
                nekoterm_core::platform::backdrop::Backdrop::None,
            ),
            Mode::Clear => crate::backdrop_setting::apply_clear(window),
            Mode::Material(b) => crate::backdrop_setting::apply_to_window(window, b),
        };
        let failed = done.failure.is_some();
        self.window = if failed {
            WindowLook::SOLID
        } else {
            WindowLook {
                mode: plan.mode,
                alpha: plan.alpha(),
            }
        };
        if done.failure != self.backdrop_failure {
            self.backdrop_failure = done.failure;
            cx.set_global(crate::backdrop_setting::Failure(
                self.backdrop_failure.clone(),
            ));
            cx.refresh_windows();
        }
    }

    /// Start decoding the pictures the panes ask for (once per file; a changed file is read
    /// again) and say why the active one is not shown, if it is not.
    pub(super) fn ensure_images(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let active = self.active_layers();
        let active_path = bg_image::spec_of(&self.resolved_for(&active)).map(|s| s.path);
        let mut paths: Vec<std::path::PathBuf> = Vec::new();
        for (_, ps) in self.ws.panes() {
            if let Some(s) = bg_image::spec_of(&self.resolved_for(&ps.layers))
                && !paths.contains(&s.path)
            {
                paths.push(s.path);
            }
        }
        let mut shown_failure: Option<String> = None;
        for path in paths {
            match self.bg_cache.lookup(&path) {
                Lookup::Start(stamp) => {
                    let p = path.clone();
                    self._tasks.push(cx.spawn_in(window, async move |this, cx| {
                        let r = cx
                            .background_executor()
                            .spawn(async move { bg_image::load(&p).map(|l| l.image) })
                            .await;
                        let _ = this.update_in(cx, |root, window, cx| {
                            root.bg_cache.finish(stamp, r);
                            root.apply_to_panes(window, cx);
                        });
                    }));
                }
                Lookup::Failed(e) => {
                    if active_path.as_ref() == Some(&path) {
                        shown_failure = Some(e);
                    }
                }
                Lookup::Loading | Lookup::Ready => {}
            }
        }
        let current = cx
            .try_global::<bg_image::Failure>()
            .and_then(|f| f.0.clone());
        if current != shown_failure {
            cx.set_global(bg_image::Failure(shown_failure));
            cx.refresh_windows();
        }
    }

    /// What a pane's mark is (`tab_mark`) and the colour that washes its tab: where the session came
    /// from, the environment label that applies (the bookmark's own, then its folders', then the
    /// profile's), the user's own colour for the bookmark and whether the tab is private. The
    /// bookmark and its folders are read from the sidebar's copy of the tree at every draw, so an
    /// edit shows at once; the values the tab opened with are the fallback.
    pub(super) fn pane_marking(
        &self,
        pane: PaneId,
        cx: &gpui::App,
    ) -> (crate::tab_mark::Mark, Option<nekoterm_store::Color>) {
        use crate::tab_mark::{self, Source};
        use nekoterm_store::env_label;
        let Some(ps) = self.ws.pane(pane) else {
            return (tab_mark::Mark::NONE, None);
        };
        let sidebar = self.sidebar.read(cx);
        let mut layers = ps.layers.clone();
        let (own, folders) = match ps.bookmark_id.as_deref().and_then(|id| sidebar.env_of(id)) {
            Some(env) => {
                layers.tint = env.color.clone();
                (env.label, env.folders)
            }
            None => (
                layers.env_label.clone(),
                sidebar
                    .folder_labels_of(layers.group_id.as_deref())
                    .unwrap_or_default(),
            ),
        };
        let profile = self.profile_for(&layers);
        let resolved = resolve(&self.settings, profile, &layers.overrides);
        let profile_label = resolved
            .values
            .extra
            .get(env_label::PROFILE_KEY)
            .and_then(|v| v.as_str());
        let all = env_label::labels(self.settings.extra.get(env_label::SETTING_KEY));
        let label = tab_mark::label_for(&all, own.as_deref(), &folders, profile_label);
        let own_colour = crate::tab_tint::for_layers(&self.settings, profile, &layers);
        let source = match (&ps.view, ps.bookmark_id.as_deref()) {
            (Pane::Local(_), _) => Source::Local,
            (_, Some(id)) => Source::Bookmark(id),
            (_, None) => Source::Quick,
        };
        let mark = tab_mark::tab_mark(
            source,
            label,
            own_colour,
            self.pane_is_private(pane),
            &self.palette,
        );
        (mark, tab_mark::wash(label, own_colour))
    }

    /// Whether a pane belongs to a private tab, which shows the private style of the mark instead
    /// of the dashed bar. Private tabs come with the quick-connect branch; until it is merged
    /// there are none.
    fn pane_is_private(&self, _pane: PaneId) -> bool {
        false
    }

    /// Everything about the look of one pane that is not font or theme: the fill opacity, the
    /// picture and the minimum contrast (the last goes with the theme, see `pane_look`).
    pub(super) fn pane_background(&self, l: &Layers, s: &mut TermSettings) {
        let r = self.resolved_for(l);
        s.bg_alpha = self.window.alpha;
        let spec = bg_image::spec_of(&r);
        s.bg_image = spec.as_ref().and_then(|sp| {
            self.bg_cache.ready(&sp.path).map(|image| bg_image::Paint {
                image,
                fit: sp.fit,
                position: sp.position,
                dim: f32::from(sp.dim) / 100.0,
            })
        });
        s.min_contrast = crate::readable::effective(
            crate::readable::setting(&r),
            spec.is_some(),
            self.window.see_through(),
        );
    }
}
