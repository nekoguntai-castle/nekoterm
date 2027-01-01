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
    /// The window frame is extended into the client area (a material was applied), so it has to
    /// be given back when the window goes solid or clear.
    pub frame_extended: bool,
}

impl WindowLook {
    pub const SOLID: WindowLook = WindowLook {
        mode: Mode::Solid,
        alpha: 1.0,
        frame_extended: false,
    };

    pub fn see_through(&self) -> bool {
        self.mode != Mode::Solid
    }
}

/// The window for a tab: see-through when any of its panes wants that (the active pane's choice
/// first, else the first other pane that is see-through), solid only when every pane is solid.
pub(super) fn tab_plan(active: Plan, others: &[Plan]) -> Plan {
    if active.mode != Mode::Solid {
        return active;
    }
    others
        .iter()
        .find(|p| p.mode != Mode::Solid)
        .copied()
        .unwrap_or(active)
}

/// The opacity of one pane's fill: solid when its own look is solid, or when the window is not
/// see-through (nothing behind it, or the effect failed); otherwise its own opacity.
pub(super) fn pane_alpha(pane: &Plan, window: &WindowLook) -> f32 {
    if pane.mode == Mode::Solid || !window.see_through() {
        1.0
    } else {
        pane.alpha()
    }
}

/// Put a pane's minimum contrast, the opacity and tint contrast measures against, on its renderer
/// theme. The opacity and tint are only set when contrast uses them
/// (`TermSettings::contrast_bg_alpha`, `contrast_window_tint`), so moving the opacity slider or
/// dragging the tint picker with contrast off does not restyle every row. The theme cache key
/// ([`renderer_theme_key`]) names exactly these.
pub(super) fn apply_pane_look(t: &mut Theme, s: &TermSettings) {
    t.min_contrast = s.min_contrast;
    t.cell_bg_alpha = s.contrast_bg_alpha();
    t.window_tint = s.contrast_window_tint();
}

/// The part of a renderer theme's cache key that comes from the pane: everything
/// [`apply_pane_look`] sets, so two panes that differ only in what contrast measures against
/// never share a theme, and two that differ only in what it ignores do.
pub(super) fn renderer_theme_key(s: &TermSettings) -> String {
    let tint = s.contrast_window_tint().map_or(String::new(), |c| {
        format!("{:02x}{:02x}{:02x}", c.r, c.g, c.b)
    });
    format!(
        "{}\u{0}{}\u{0}{tint}",
        s.min_contrast,
        s.contrast_bg_alpha()
    )
}

/// Which panes a look is pushed to: the ones asked for, or every pane of the tab when the
/// window's own look changed (each pane's fill depends on it).
pub(super) fn panes_to_refresh(
    window_changed: bool,
    wanted: &[PaneId],
    all: &[PaneId],
) -> Vec<PaneId> {
    if window_changed {
        all.to_vec()
    } else {
        wanted.to_vec()
    }
}

/// What follows a change of the panes' layout (a pane closed): the panes are refilled when the
/// window's look changed, otherwise the pictures are looked after.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Follow {
    AllPanes,
    ImagesOnly,
}

pub(super) fn follow(window_changed: bool) -> Follow {
    if window_changed {
        Follow::AllPanes
    } else {
        Follow::ImagesOnly
    }
}

/// What to do with the window frame after the window takes mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FrameStep {
    /// Whether the frame is extended afterwards.
    pub extended: bool,
    /// Give the frame back now (margins to 0).
    pub reset: bool,
}

/// Whether the window must be told about `plan`: the plan differs from what is in force, or a
/// failure from another mode is still shown and applying the plan clears it. A mode that was
/// tried and failed is not tried again until the plan changes (a failure repeated on every tab
/// switch would redo the system call and flicker).
pub(super) fn needs_apply(plan: Mode, in_force: Mode, failed_for: Option<Mode>) -> bool {
    if failed_for == Some(plan) {
        return false;
    }
    plan != in_force || failed_for.is_some()
}

pub(super) fn frame_step(extended: bool, mode: Mode) -> FrameStep {
    match mode {
        Mode::Material(_) => FrameStep {
            extended: true,
            reset: false,
        },
        Mode::Solid | Mode::Clear => FrameStep {
            extended: false,
            reset: extended,
        },
    }
}

/// Set for the settings page: the plan for the active tab and what came of it, with the layer it
/// comes from (the page words a profile's status as that tab's, not as the global settings').
pub struct WindowStatus {
    pub plan: Plan,
    pub layer: bg_effect::Layer,
}
impl gpui::Global for WindowStatus {}

impl Root {
    /// The resolved settings of a pane (global, profile, the bookmark's overrides).
    fn resolved_for(&self, l: &Layers) -> AppSettings {
        resolve(&self.settings, self.profile_for(l), &l.overrides).values
    }

    pub(super) fn active_layers(&self) -> Layers {
        self.ws
            .active_pane()
            .map(|(_, p)| p.layers.clone())
            .unwrap_or_default()
    }

    /// The layer a status of the tab in front comes from. `differs_now` says whether what the
    /// status is about differs from the global settings' for this tab; `differs` says the same of
    /// a resolved set of settings, to tell the profile's part from the bookmark's. The status is
    /// the active pane's (a tab with several panes reports the one in front), so a profile named
    /// here is the active pane's profile.
    fn status_layer(
        &self,
        l: &Layers,
        differs_now: bool,
        differs: impl Fn(&AppSettings) -> bool,
    ) -> bg_effect::Layer {
        let profile = self.profile_for(l);
        let profile_differs = differs_now
            && profile.is_some_and(|p| {
                differs(
                    &resolve(
                        &self.settings,
                        Some(p),
                        &nekoterm_store::profiles::Values::new(),
                    )
                    .values,
                )
            });
        bg_effect::layer_for(
            differs_now,
            profile_differs,
            profile
                .map(|p| crate::ui::display::display_text(&p.name, 40))
                .as_deref(),
        )
    }
    /// Opacity and effect of the window, from the panes of the shown tab (see `tab_plan`).
    /// Applies a change to the window and remembers what is really in force; a failure leaves the
    /// window solid and is shown on the settings page, and the next call tries again. Returns
    /// whether the look the panes are filled for changed.
    pub(super) fn sync_window_effect(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let active_id = self.ws.active_pane_id();
        let (mut active, mut others) = (None, Vec::new());
        for (id, ps) in self.ws.panes_of(self.ws.active) {
            let plan = bg_effect::plan_for(&self.resolved_for(&ps.layers));
            if Some(id) == active_id {
                active = Some(plan);
            } else {
                others.push(plan);
            }
        }
        let active = active.unwrap_or_else(|| {
            bg_effect::plan(
                bg_effect::SOLID,
                bg_effect::chosen_effect(&self.settings),
                &bg_effect::system_support,
            )
        });
        let tab = tab_plan(active, &others);
        self.terminal_see_through = tab.mode != Mode::Solid;
        let chrome = bg_effect::chrome_opacity(&self.settings);
        let plan = bg_effect::window_plan(tab, chrome, tab.wanted, &bg_effect::system_support);
        let before = (self.window.mode, self.window.alpha);
        if self.owns_window_globals(window, cx) {
            let global_tab = bg_effect::plan_for(&self.settings);
            let global = bg_effect::window_plan(
                global_tab,
                chrome,
                global_tab.wanted,
                &bg_effect::system_support,
            );
            let layer = self.status_layer(
                &self.active_layers(),
                bg_effect::effect_differs(&plan, &global),
                |s| bg_effect::effect_differs(&bg_effect::plan_for(s), &global_tab),
            );
            if cx
                .try_global::<WindowStatus>()
                .is_none_or(|s| s.plan != plan || s.layer != layer)
            {
                cx.set_global(WindowStatus { plan, layer });
            }
        }
        if !needs_apply(plan.mode, self.window.mode, self.backdrop_failed_for) {
            if plan.mode == self.window.mode {
                self.window.alpha = plan.alpha();
            }
            self.sync_chrome_alpha(chrome, window, cx);
            return before != (self.window.mode, self.window.alpha);
        }
        let step = frame_step(self.window.frame_extended, plan.mode);
        let done = match plan.mode {
            Mode::Solid => crate::backdrop_setting::apply_to_window(
                window,
                nekoterm_core::platform::backdrop::Backdrop::None,
            ),
            Mode::Clear => crate::backdrop_setting::apply_clear(window),
            Mode::Material(b) => crate::backdrop_setting::apply_to_window(window, b),
        };
        if step.reset {
            crate::backdrop_setting::reset_frame(window);
        }
        let failed = done.failure.is_some();
        self.backdrop_failed_for = failed.then_some(plan.mode);
        // A material that failed may still have extended the frame: stay on the safe side.
        let frame_extended = step.extended || (failed && matches!(plan.mode, Mode::Material(_)));
        self.window = if failed {
            WindowLook {
                frame_extended,
                ..WindowLook::SOLID
            }
        } else {
            WindowLook {
                mode: plan.mode,
                alpha: plan.alpha(),
                frame_extended,
            }
        };
        if self.owns_window_globals(window, cx)
            && cx
                .try_global::<crate::backdrop_setting::Caveat>()
                .map(|c| &c.0)
                != Some(&done.caveat)
        {
            cx.set_global(crate::backdrop_setting::Caveat(done.caveat.clone()));
            cx.refresh_windows();
        }
        if done.failure != self.backdrop_failure {
            self.backdrop_failure = done.failure;
            if self.owns_window_globals(window, cx) {
                cx.set_global(crate::backdrop_setting::Failure(
                    self.backdrop_failure.clone(),
                ));
                cx.refresh_windows();
            }
        } else if self.owns_window_globals(window, cx)
            && cx
                .try_global::<crate::backdrop_setting::Failure>()
                .map(|f| &f.0)
                != Some(&self.backdrop_failure)
        {
            cx.set_global(crate::backdrop_setting::Failure(
                self.backdrop_failure.clone(),
            ));
        }
        self.sync_chrome_alpha(chrome, window, cx);
        before != (self.window.mode, self.window.alpha)
    }

    /// Draw the chrome at its own opacity while the window is see-through (`bg_effect::chrome_alpha`),
    /// and give the palette the ground's opacity: what a pane without a profile of its own (the
    /// Welcome and notice panes) is filled at. The palette works its text colours out from both.
    fn sync_chrome_alpha(&mut self, chrome: u8, window: &mut Window, cx: &mut Context<Self>) {
        let hc = crate::readable::high_contrast_effective(
            &self.settings,
            nekoterm_core::platform::high_contrast(),
        );
        let (alpha, ground) = if hc {
            (1.0, 1.0)
        } else {
            (
                bg_effect::chrome_alpha(self.window.see_through(), chrome),
                pane_alpha(
                    &bg_effect::plan_for(&self.resolved_for(&Layers::default())),
                    &self.window,
                ),
            )
        };
        // This window's sidebar draws with this window's levels, not the global palette's.
        self.sidebar
            .update(cx, |s, cx| s.set_see_through(alpha, ground, cx));
        if self.palette.chrome_alpha == alpha && self.palette.ground_alpha == ground {
            return;
        }
        if !hc {
            self.palette.set_see_through(alpha, ground);
        }
        if self.owns_window_globals(window, cx) {
            cx.set_global(self.palette);
        }
        // The sidebar and other views draw from the palette global: redraw them all.
        cx.refresh_windows();
    }

    /// Show or hide the keyboard focus ring (`Palette::focus_visible`): shown after a key press,
    /// hidden after a mouse press, so a dialog opened with the mouse does not light up its
    /// default button. The global is the one copy that counts (every window reads it); this
    /// window's own copy follows it here and in `render`.
    pub(super) fn set_focus_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        let effective = visible || crate::ui::palette::always_show_focus_ring();
        self.palette.focus_visible = effective;
        crate::ui::palette::set_focus_visible(cx, effective);
    }

    /// Take the focus ring's visibility from the global, which another window may have changed.
    pub(super) fn follow_focus_visible(&mut self, cx: &Context<Self>) {
        if let Some(g) = cx.try_global::<crate::ui::palette::Palette>() {
            self.palette.focus_visible =
                g.focus_visible || crate::ui::palette::always_show_focus_ring();
        }
    }

    /// Start decoding the pictures the panes ask for (once per file) and say why the active one
    /// is not shown, if it is not. Nothing here touches the disk on this thread: the loading task
    /// reads the file's stamp itself, and `recheck_images` looks for changed files.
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
        let max_side = display_max_side(window, cx);
        let mut shown_failure: Option<String> = None;
        for path in &paths {
            match self.bg_cache.lookup_for(path, max_side) {
                Lookup::Start(generation) => {
                    self.start_image_load(path.clone(), generation, window, cx)
                }
                Lookup::Failed(e) => {
                    if active_path.as_ref() == Some(path) {
                        shown_failure = Some(e);
                    }
                }
                Lookup::Loading | Lookup::Ready => {}
            }
        }
        // Pictures no pane uses any more leave the cache and the window's texture memory.
        for old in self.bg_cache.evict(&paths) {
            let _ = window.drop_image(old);
        }
        self.has_active_bg_images = !paths.is_empty();
        if self.owns_window_globals(window, cx) {
            let global_path = bg_image::spec_of(&self.settings).map(|s| s.path);
            let failed_path = active_path.clone().filter(|_| shown_failure.is_some());
            let layer = self.status_layer(&active, active_path != global_path, |s| {
                bg_image::spec_of(s).map(|x| x.path) != global_path
            });
            let unchanged = cx
                .try_global::<bg_image::Failure>()
                .map_or(shown_failure.is_none() && layer.is_global(), |f| {
                    f.why == shown_failure && f.layer == layer && f.path == failed_path
                });
            if !unchanged {
                cx.set_global(bg_image::Failure {
                    why: shown_failure,
                    layer,
                    path: failed_path,
                });
                cx.refresh_windows();
            }
        }
        self.ensure_image_watch(window, cx);
    }

    /// The labels the settings define, worked out once per settings change (not per tab per draw).
    fn env_labels_cached(&self) -> Arc<Vec<nekoterm_store::env_label::EnvLabel>> {
        let mut c = self.label_cache.borrow_mut();
        if let Some((g, l)) = &*c
            && *g == self.look_gen
        {
            return l.clone();
        }
        let l = Arc::new(nekoterm_store::env_label::labels(
            self.settings
                .extra
                .get(nekoterm_store::env_label::SETTING_KEY),
        ));
        *c = Some((self.look_gen, l.clone()));
        l
    }

    /// Forget the marks of panes that no longer exist.
    pub(super) fn prune_marks(&self) {
        self.mark_cache
            .borrow_mut()
            .retain(|p| self.ws.pane(*p).is_some());
        self.last_env
            .borrow_mut()
            .retain(|p, _| self.ws.pane(*p).is_some());
    }

    /// Resolve the effective environment label and bookmark metadata for one [`PaneState`].
    /// Shared by [`Self::pane_marking`] and [`Self::pane_env_label`] so tab marks and Prod Shield
    /// never disagree. When `ps.is_edited(cx)` is true (retargeted via "Edit and retry"), the old
    /// bookmark's `layers.env_label` and folder labels are ignored while any profile label still
    /// applies.
    fn resolve_pane_env_parts(
        &self,
        pane: PaneId,
        ps: &PaneState,
        cx: &gpui::App,
    ) -> (
        crate::sidebar::BookmarkEnv,
        nekoterm_store::profiles::Resolved,
        Arc<Vec<nekoterm_store::env_label::EnvLabel>>,
        Option<nekoterm_store::Destination>,
    ) {
        if let Some(gateway) = self.tmux_gateway_of_pane(pane)
            && gateway != pane
            && let Some(gw_ps) = self.ws.pane(gateway)
        {
            return self.resolve_pane_env_parts(gateway, gw_ps, cx);
        }
        let sidebar = self.sidebar.read(cx);
        let edited = ps.is_edited(cx);
        let live = ps.live_bookmark_id(cx).and_then(|id| sidebar.env_of(id));
        let mut last = self.last_env.borrow_mut();
        if let Some(env) = &live {
            crate::mark_cache::remember_last(&mut last, pane, ps.live_bookmark_id(cx), env);
        }
        let opened = if edited {
            crate::sidebar::BookmarkEnv::default()
        } else {
            crate::sidebar::BookmarkEnv {
                label: ps.layers.env_label.clone(),
                color: ps.layers.tint.clone(),
                folders: sidebar
                    .folder_labels_of(ps.layers.group_id.as_deref())
                    .unwrap_or_default(),
                profile_label: None,
                profile_tint: None,
            }
        };
        let env = crate::mark_cache::env_for(
            live,
            crate::mark_cache::last_for(&last, &pane, ps.live_bookmark_id(cx)),
            opened,
        );
        drop(last);

        let profile = self.profile_for(&ps.layers);
        let resolved = resolve(&self.settings, profile, &ps.layers.overrides);
        let all = self.env_labels_cached();
        (env, resolved, all, Self::pane_destination(ps, cx))
    }

    /// Where a pane's session goes, for matching it against the saved places that carry a label.
    /// Only SSH panes have one (a local shell, telnet, serial and remote desktop tabs do not).
    fn pane_destination(ps: &PaneState, cx: &gpui::App) -> Option<nekoterm_store::Destination> {
        match &ps.view {
            Pane::Ssh(v) => v.read(cx).known_destination(),
            _ => None,
        }
    }

    /// The label state of a pane: what its own levels say, or the strictest label of a saved place
    /// with the same destination when that is stricter (`env_source`).
    fn pane_labelled<'a>(
        &self,
        all: &'a [nekoterm_store::env_label::EnvLabel],
        env: &crate::sidebar::BookmarkEnv,
        profile_label: Option<&str>,
        dest: Option<&nekoterm_store::Destination>,
    ) -> crate::tab_mark::Labelled<'a> {
        let own =
            crate::tab_mark::labelled_for(all, env.label.as_deref(), &env.folders, profile_label);
        crate::env_source::labelled(all, own, &self.labelled_places, dest)
    }

    /// Read the saved places that carry an environment label, off this thread, and swap them in as
    /// a whole. Run whenever the sidebar's tree changes. A tab opened before the answer arrives is
    /// marked again when it does (marks and shields are re-derived).
    pub(super) fn reload_places(&mut self, cx: &mut Context<Self>) {
        self.labelled_places_load += 1;
        let load = self.labelled_places_load;
        crate::app::with_store(
            cx,
            |svc| -> Result<crate::env_source::Places, nekoterm_store::Error> {
                let (_, index) = crate::sidebar::build_nodes(svc.store().tree()?);
                let labelled: Vec<(String, Option<String>, Vec<Option<String>>)> = index
                    .keys()
                    .filter_map(|id| {
                        let env = crate::sidebar::bookmark_env(&index, id)?;
                        (env.label.is_some() || env.folders.iter().any(Option::is_some))
                            .then(|| (id.clone(), env.label, env.folders))
                    })
                    .collect();
                let ids: Vec<String> = labelled.iter().map(|(id, _, _)| id.clone()).collect();
                let docs = svc.store().get_bookmarks(&ids)?;
                Ok(crate::env_source::Places::new(
                    labelled.into_iter().filter_map(|(id, own, folders)| {
                        let b = docs.get(&id)?;
                        matches!(b.session, nekoterm_store::model::Session::Ssh(_)).then(|| {
                            crate::env_source::Place {
                                dest: nekoterm_store::Destination::of_session(&b.session),
                                any_user: matches!(
                                    &b.session,
                                    nekoterm_store::model::Session::Ssh(x)
                                        if x.username.trim().is_empty()
                                ),
                                own,
                                folders,
                            }
                        })
                    }),
                ))
            },
            move |this, answer, cx| {
                if load != this.labelled_places_load {
                    return;
                }
                match crate::env_source::judge(&this.labelled_places, answer) {
                    crate::env_source::Answer::Same => this.labelled_places_failures = 0,
                    crate::env_source::Answer::Replace(places) => {
                        this.labelled_places_failures = 0;
                        this.labelled_places = Arc::new(places);
                        this.labelled_places_gen += 1;
                        // The other windows (and the ones that open later) start from these.
                        cx.set_global(crate::env_source::Shared(this.labelled_places.clone()));
                        this.sync_prod_firewalls(cx);
                        this.sync_files_prod_locks(cx);
                        this.check_broadcast_prod_mix(cx);
                        cx.defer(crate::mcp_bridge::on_env_labels_changed);
                        cx.notify();
                    }
                    // Keep the places there are (an empty list would unshield tabs that only a
                    // place protects), say so, and try again a little later.
                    crate::env_source::Answer::Failed => {
                        this.labelled_places_failures += 1;
                        eprintln!(
                            "could not read the labelled bookmarks (try {}); keeping the earlier list",
                            this.labelled_places_failures
                        );
                        if let Some(wait) =
                            crate::env_source::retry_delay(this.labelled_places_failures)
                        {
                            cx.spawn(async move |this, cx| {
                                cx.background_executor().timer(wait).await;
                                let _ = this.update(cx, |root, cx| root.reload_places(cx));
                            })
                            .detach();
                        } else {
                            // The retries are over: say so, the marks may be out of date.
                            this.toast(
                                ToastLevel::Warning,
                                "Could not read bookmark labels; Production marking may be out of date."
                                    .into(),
                                cx,
                            );
                        }
                    }
                }
            },
        );
    }

    /// Replace the saved places (tests).
    #[cfg(all(test, not(windows)))]
    pub(crate) fn set_places_for_test(
        &mut self,
        places: crate::env_source::Places,
        cx: &mut Context<Self>,
    ) {
        // An answer still on its way would replace them.
        self.labelled_places_load += 1;
        self.labelled_places = Arc::new(places);
        self.labelled_places_gen += 1;
        self.sync_prod_firewalls(cx);
        self.sync_files_prod_locks(cx);
        cx.defer(crate::mcp_bridge::on_env_labels_changed);
        cx.notify();
    }

    /// Resolved environment classification for an arbitrary [`PaneState`] (workspace pane or
    /// docked SFTP browser). For private panes, if a profile sets `ui.env_label = "production"`,
    /// this still reports `Production` (fail-safe).
    pub(super) fn pane_state_env_label(
        &self,
        pane: PaneId,
        ps: &PaneState,
        cx: &gpui::App,
    ) -> crate::prod_shield::PaneEnv {
        let (env, resolved, all, dest) = self.resolve_pane_env_parts(pane, ps, cx);
        let profile_label = resolved
            .values
            .extra
            .get(nekoterm_store::env_label::PROFILE_KEY)
            .and_then(|v| v.as_str());
        match self.pane_labelled(&all, &env, profile_label, dest.as_ref()) {
            crate::tab_mark::Labelled::Known(l) => crate::prod_shield::PaneEnv::from_label(Some(l)),
            _ => crate::prod_shield::PaneEnv::NONE,
        }
    }

    /// Resolved environment classification for a workspace pane (shared source of truth with
    /// [`Self::pane_marking`]). Fail-safe for private panes whose profile sets Production.
    pub(super) fn pane_env_label(
        &self,
        pane: PaneId,
        cx: &gpui::App,
    ) -> crate::prod_shield::PaneEnv {
        let Some(ps) = self.ws.pane(pane) else {
            return crate::prod_shield::PaneEnv::NONE;
        };
        self.pane_state_env_label(pane, ps, cx)
    }

    /// Public cross-window accessor for [`Self::pane_env_label`].
    pub(crate) fn pane_env_public(
        &self,
        pane: PaneId,
        cx: &gpui::App,
    ) -> Option<crate::prod_shield::PaneEnv> {
        let ps = self.ws.pane(pane)?;
        Some(self.pane_state_env_label(pane, ps, cx))
    }

    /// Why Prod Shield's command firewall is limited in this pane, if it is: a Production pane
    /// whose shell has sent no prompt marks, or one that runs a full-screen program
    /// (`prod_shield::firewall_limit`).
    pub(super) fn shield_limit(
        &self,
        pane: PaneId,
        cx: &gpui::App,
    ) -> Option<crate::prod_shield::Limit> {
        let tv = self.ws.pane(pane)?.view.terminal(cx)?;
        let view = tv.read(cx);
        crate::prod_shield::firewall_limit(
            self.pane_env_label(pane, cx).is_production,
            crate::prod_shield::firewall_enabled(&self.settings),
            view.input_marked(),
            view.on_alt_screen(),
        )
    }

    /// [`Self::pane_marking`] as shown: a Production badge of a limited pane says "limited".
    pub(super) fn pane_marking_shown(
        &self,
        pane: PaneId,
        cx: &gpui::App,
    ) -> (crate::tab_mark::Mark, Option<nekoterm_store::Color>) {
        let (mut mark, wash) = self.pane_marking(pane, cx);
        if self.shield_limit(pane, cx).is_some() {
            mark.badge = crate::prod_shield::limited_badge(mark.badge.take());
        }
        (mark, wash)
    }

    /// What a pane's mark is (`tab_mark`) and the colour that washes its tab: where the session came
    /// from, the environment label that applies (the bookmark's own, then its folders', then the
    /// profile's), the user's own colour for the bookmark and whether the tab is private. The
    /// bookmark and its folders are read from the sidebar's copy of the tree; an edit shows at
    /// once because the answer is kept only while nothing it is worked out from has changed (the
    /// settings, the profiles, the theme, the loaded tree, the pane's own layers). A bookmark or
    /// folder that has left the tree keeps the mark it last had (`mark_cache::env_for`).
    pub(super) fn pane_marking(
        &self,
        pane: PaneId,
        cx: &gpui::App,
    ) -> (crate::tab_mark::Mark, Option<nekoterm_store::Color>) {
        use crate::tab_mark::{self, Source};
        let Some(ps) = self.ws.pane(pane) else {
            return (tab_mark::Mark::NONE, None);
        };
        let source_ps = self
            .tmux_gateway_of_pane(pane)
            .and_then(|gateway| self.ws.pane(gateway))
            .unwrap_or(ps);
        let tree_gen = self.sidebar.read(cx).tree_gen();
        let private = self.pane_is_private(pane);
        let edited = source_ps.is_edited(cx);
        let kind: u8 = match (&source_ps.view, source_ps.live_bookmark_id(cx)) {
            (Pane::Local(_), _) => 0,
            (_, Some(_)) => 1,
            (_, None) => 2,
        };
        let dest = Self::pane_destination(source_ps, cx);
        let same = |k: &MarkKey| {
            k.labelled_places_gen == self.labelled_places_gen
                && k.dest == dest
                && k.look_gen == self.look_gen
                && k.tree_gen == tree_gen
                && k.kind == kind
                && k.private == private
                && k.edited == edited
                && k.bookmark.as_deref() == source_ps.live_bookmark_id(cx)
                && k.layers == source_ps.layers
        };
        if let Some(hit) = self.mark_cache.borrow().lookup(pane, same) {
            return hit;
        }

        let (env, resolved, all, dest) = self.resolve_pane_env_parts(pane, ps, cx);
        let profile_label = resolved
            .values
            .extra
            .get(nekoterm_store::env_label::PROFILE_KEY)
            .and_then(|v| v.as_str());
        let labelled = self.pane_labelled(&all, &env, profile_label, dest.as_ref());
        let label = match labelled {
            tab_mark::Labelled::Known(l) => Some(l),
            _ => None,
        };
        let own_colour = crate::tab_tint::for_resolved(env.color.as_deref(), &resolved.values);
        let source = match (&source_ps.view, source_ps.live_bookmark_id(cx)) {
            (Pane::Local(_), _) => Source::Local,
            (_, Some(id)) => Source::Bookmark(id),
            (_, None) => Source::Quick,
        };
        let mark =
            tab_mark::tab_mark_labelled(source, labelled, own_colour, private, &self.palette);
        // A private tab takes no label or bookmark colour, in the bar or the wash.
        let wash = if private {
            None
        } else {
            tab_mark::wash(label, own_colour, &self.palette)
        };
        let answer = (mark, wash);
        let key = MarkKey {
            labelled_places_gen: self.labelled_places_gen,
            dest,
            look_gen: self.look_gen,
            tree_gen,
            kind,
            private,
            edited,
            bookmark: source_ps.live_bookmark_id(cx).map(str::to_string),
            layers: source_ps.layers.clone(),
        };
        self.mark_cache.borrow_mut().fill(pane, key, answer)
    }

    /// Whether a pane belongs to a private tab (some pane of its tab is a private quick connect),
    /// which shows the private style of the mark instead of the dashed bar or a label.
    pub(super) fn pane_is_private(&self, pane: PaneId) -> bool {
        pane_in_private_tab(&self.ws, pane, |p| p.private)
    }

    /// Whether a tab is private: any of its panes is, so the look does not depend on which pane is
    /// active.
    pub(super) fn tab_is_private(&self, tab: &panes::Tab) -> bool {
        tab_has_private_pane(&self.ws, tab, |p| p.private)
    }

    fn start_image_load(
        &mut self,
        path: std::path::PathBuf,
        generation: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let stat = self.bg_cache.stat_fn();
        let max_side = display_max_side(window, cx);
        cx.spawn_in(window, async move |this, cx| {
            let p = path.clone();
            let (stamp, result) = cx
                .background_executor()
                .spawn(async move {
                    let stamp = stat(&p);
                    (stamp, bg_image::load(&p, Some(max_side)))
                })
                .await;
            let _ = this.update_in(cx, move |root, window, cx| {
                let (stored, old) = root
                    .bg_cache
                    .finish_loaded(&path, generation, stamp, result);
                if let Some(old) = old {
                    let _ = window.drop_image(old);
                }
                if stored {
                    root.apply_to_panes(window, cx);
                }
            });
        })
        .detach();
    }

    /// Immediately retry any failed pictures (explicit settings change).
    pub(super) fn retry_failed_images(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.bg_cache.retry_failed() {
            self.apply_to_panes(window, cx);
        }
    }

    /// Look, off this thread, at whether any cached picture's file (ready or failed) changed on
    /// disk, and reload it only when metadata actually changed.
    pub(super) fn recheck_images(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.has_active_bg_images {
            self.image_watch_task = None;
            return;
        }
        let paths = self.bg_cache.to_check();
        if paths.is_empty() {
            return;
        }
        let stat = self.bg_cache.stat_fn();
        cx.spawn_in(window, async move |this, cx| {
            let stamps = cx
                .background_executor()
                .spawn(async move {
                    paths
                        .into_iter()
                        .map(|p| {
                            let s = stat(&p);
                            (p, s)
                        })
                        .collect::<Vec<_>>()
                })
                .await;
            let _ = this.update_in(cx, move |root, window, cx| {
                let mut changed = false;
                for (p, s) in stamps {
                    let (c, old) = root.bg_cache.note_stamp(&p, s);
                    changed |= c;
                    if let Some(old) = old {
                        let _ = window.drop_image(old);
                    }
                }
                if changed {
                    root.apply_to_panes(window, cx);
                    for m in &root.modals {
                        if m.role == ModalRole::Settings
                            && let Ok(d) = m
                                .view
                                .clone()
                                .downcast::<crate::settings_ui::SettingsDialog>()
                        {
                            d.update(cx, |d, cx| d.invalidate_bg_preview(cx));
                        }
                    }
                }
            });
        })
        .detach();
    }

    /// Keep a 30-second re-check timer running only while at least one open pane uses a picture.
    pub(super) fn ensure_image_watch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.has_active_bg_images {
            self.image_watch_task = None;
            return;
        }
        if self.image_watch_task.is_some() {
            return;
        }
        self.image_watch_task = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(30))
                    .await;
                let keep = this.update_in(cx, |root, window, cx| {
                    if !root.has_active_bg_images {
                        root.image_watch_task = None;
                        false
                    } else {
                        root.recheck_images(window, cx);
                        true
                    }
                });
                if !matches!(keep, Ok(true)) {
                    return;
                }
            }
        }));
    }

    /// Everything about the look of one pane that is not font or theme: the fill opacity, the
    /// picture and the minimum contrast (the last goes with the theme, see `pane_look`).
    pub(super) fn pane_background(&self, l: &Layers, s: &mut TermSettings) {
        let r = self.resolved_for(l);
        let alpha = pane_alpha(&bg_effect::plan_for(&r), &self.window);
        s.bg_alpha = alpha;
        let spec = bg_image::spec_of(&r);
        s.bg_image = spec.as_ref().and_then(|sp| {
            self.bg_cache.ready(&sp.path).map(|image| bg_image::Paint {
                image,
                fit: sp.fit,
                position: sp.position,
                dim: f32::from(sp.dim) / 100.0,
            })
        });
        s.window_tint =
            bg_effect::applied_tint(bg_effect::tint(&r), alpha, spec.is_some()).map(|c| {
                alacritty_terminal::vte::ansi::Rgb {
                    r: c.r,
                    g: c.g,
                    b: c.b,
                }
            });
        let hc =
            crate::readable::high_contrast_effective(&r, nekoterm_core::platform::high_contrast());
        s.min_contrast = crate::readable::effective_with_accessibility(
            crate::readable::setting(&r),
            spec.is_some(),
            alpha < 1.0,
            hc,
        );
    }
}

/// Pixel dimension cap for background images on `window`'s active display, clamped to
/// `[MIN_TEXTURE_SIDE, TEXTURE_SIDE]`. Falls back to `TEXTURE_SIDE` if no display is reported.
fn display_max_side(window: &Window, cx: &gpui::App) -> u32 {
    let Some(display) = window.display(cx) else {
        return bg_image::TEXTURE_SIDE;
    };
    let bounds = display.bounds();
    let sf = window.scale_factor().max(1.0);
    let w = (f32::from(bounds.size.width).max(0.0) * sf).ceil() as u32;
    let h = (f32::from(bounds.size.height).max(0.0) * sf).ceil() as u32;
    let longest = w.max(h);
    if longest == 0 {
        bg_image::TEXTURE_SIDE
    } else {
        longest.clamp(bg_image::MIN_TEXTURE_SIDE, bg_image::TEXTURE_SIDE)
    }
}

/// Whether any pane of `tab` is private (`private_of` reads a pane's flag).
pub(super) fn tab_has_private_pane<S>(
    ws: &Workspace<S>,
    tab: &panes::Tab,
    private_of: impl Fn(&S) -> bool,
) -> bool {
    tab.any_pane(|id| ws.pane(id).is_some_and(&private_of))
}

/// Whether `pane` is in a tab that has a private pane. A pane that is in no tab is not private.
pub(super) fn pane_in_private_tab<S>(
    ws: &Workspace<S>,
    pane: PaneId,
    private_of: impl Fn(&S) -> bool,
) -> bool {
    ws.tab_index_of(pane)
        .and_then(|i| ws.tabs.get(i))
        .is_some_and(|t| tab_has_private_pane(ws, t, private_of))
}

/// What a kept tab mark was worked out from (see `pane_marking`).
pub(super) struct MarkKey {
    /// Which saved places the mark was worked out with (`Root::labelled_places_gen`).
    labelled_places_gen: u64,
    /// Where the pane goes (`env_source`): a retarget or a typed user name changes the mark.
    dest: Option<nekoterm_store::Destination>,
    look_gen: u64,
    tree_gen: u64,
    kind: u8,
    private: bool,
    edited: bool,
    bookmark: Option<String>,
    layers: Layers,
}

pub(super) type MarkCacheCell = std::cell::RefCell<
    crate::mark_cache::MarkCache<
        PaneId,
        MarkKey,
        (crate::tab_mark::Mark, Option<nekoterm_store::Color>),
    >,
>;
#[cfg(test)]
mod tests {

    struct Fake {
        title: String,
        private: bool,
    }
    impl PaneEntry for Fake {
        fn pane_title(&self) -> &str {
            &self.title
        }
        fn set_pane_title(&mut self, title: String) {
            self.title = title;
        }
    }
    fn fake(private: bool) -> Fake {
        Fake {
            title: String::new(),
            private,
        }
    }

    #[test]
    fn a_private_pane_gives_the_private_mark_style() {
        use crate::tab_mark::{Source, Style, tab_mark};
        let mut ws: Workspace<Fake> = Workspace::default();
        let (plain, private, other) = (PaneId::alloc(), PaneId::alloc(), PaneId::alloc());
        ws.push_tab(1, "a".into(), plain, fake(false));
        ws.push_tab(2, "b".into(), private, fake(true));
        // A second pane of the private tab, itself not private (a split).
        ws.split_pane(private, Axis::Horizontal, other, fake(false));
        let pal =
            crate::ui::palette::Palette::from_theme(&nekoterm_store::theme::builtin_themes()[0]);
        let style = |pane| {
            let is_private = pane_in_private_tab(&ws, pane, |p| p.private);
            tab_mark(Source::Quick, None, None, is_private, &pal).style
        };
        assert_eq!(style(private), Style::Private);
        assert_eq!(style(other), Style::Private, "the whole tab is private");
        assert_eq!(style(plain), Style::Dashed);
        assert!(tab_has_private_pane(&ws, &ws.tabs[1], |p| p.private));
        assert!(!tab_has_private_pane(&ws, &ws.tabs[0], |p| p.private));
        // A pane that is in no tab is never private.
        assert!(!pane_in_private_tab(&ws, PaneId::alloc(), |p| p.private));
    }
    use super::*;
    use crate::bg_effect::{Effect, plan};
    use nekoterm_core::platform::backdrop::Backdrop;

    fn ok(_: Backdrop) -> Result<(), String> {
        Ok(())
    }
    fn solid() -> Plan {
        plan(100, Effect::Blur, &ok)
    }
    fn see_through(opacity: u8) -> Plan {
        plan(opacity, Effect::Blur, &ok)
    }
    fn look_of(p: &Plan) -> WindowLook {
        WindowLook {
            mode: p.mode,
            alpha: p.alpha(),
            frame_extended: false,
        }
    }

    #[test]
    fn a_changed_window_look_reaches_every_pane_of_the_tab() {
        let all = [PaneId::alloc(), PaneId::alloc(), PaneId::alloc()];
        assert_eq!(
            panes_to_refresh(true, &[all[1]], &all),
            all.to_vec(),
            "the fill of each pane depends on the window"
        );
        assert_eq!(panes_to_refresh(false, &[all[1]], &all), vec![all[1]]);
    }

    #[test]
    fn closing_a_pane_refills_the_panes_when_the_window_look_changed() {
        assert_eq!(follow(true), Follow::AllPanes);
        assert_eq!(follow(false), Follow::ImagesOnly);
    }

    #[test]
    fn a_tab_is_see_through_when_any_pane_wants_it() {
        // The active pane is solid, the other one is not: the window is see-through.
        let t = tab_plan(solid(), &[see_through(70)]);
        assert_eq!(t.mode, Mode::Material(Backdrop::Acrylic));
        assert!((t.alpha() - 0.7).abs() < 1e-6);
        // The active pane's own choice comes first.
        let t = tab_plan(see_through(60), &[see_through(80)]);
        assert_eq!(t.opacity, 60);
        // All solid, or alone and solid: solid.
        assert_eq!(tab_plan(solid(), &[solid(), solid()]).mode, Mode::Solid);
        assert_eq!(tab_plan(solid(), &[]).mode, Mode::Solid);
    }

    #[test]
    fn each_pane_gets_its_own_fill_in_a_split_with_a_solid_and_a_see_through_pane() {
        let (a, b) = (solid(), see_through(70));
        let window = look_of(&tab_plan(a, &[b]));
        assert!(window.see_through());
        assert_eq!(pane_alpha(&a, &window), 1.0, "the solid pane stays solid");
        assert!((pane_alpha(&b, &window) - 0.7).abs() < 1e-6);
        // Switching the active pane does not change either fill.
        let window = look_of(&tab_plan(b, &[a]));
        assert_eq!(pane_alpha(&a, &window), 1.0);
        assert!((pane_alpha(&b, &window) - 0.7).abs() < 1e-6);
        // A window that is not see-through (the effect failed) fills everything solid.
        assert_eq!(pane_alpha(&b, &WindowLook::SOLID), 1.0);
    }

    #[test]
    fn a_failed_mode_is_not_applied_again_until_the_plan_changes() {
        let mica = Mode::Material(Backdrop::Mica);
        // Nothing changed: no call.
        assert!(!needs_apply(Mode::Solid, Mode::Solid, None));
        assert!(!needs_apply(mica, mica, None));
        // A new mode: apply.
        assert!(needs_apply(mica, Mode::Solid, None));
        // Mica failed (the window is solid): switching tabs with the same plan does not retry.
        assert!(!needs_apply(mica, Mode::Solid, Some(mica)));
        // The plan moved to something else: apply it (this also clears the shown failure).
        assert!(needs_apply(Mode::Clear, Mode::Solid, Some(mica)));
        assert!(needs_apply(Mode::Solid, Mode::Solid, Some(mica)));
    }

    #[test]
    fn the_frame_is_given_back_when_the_material_goes_away() {
        let material = Mode::Material(Backdrop::Mica);
        let s = frame_step(false, material);
        assert_eq!(
            s,
            FrameStep {
                extended: true,
                reset: false
            }
        );
        // Material to Clear or Solid: reset once, then not again.
        for next in [Mode::Clear, Mode::Solid] {
            let s = frame_step(true, next);
            assert_eq!(
                s,
                FrameStep {
                    extended: false,
                    reset: true
                },
                "{next:?}"
            );
            let again = frame_step(s.extended, next);
            assert!(!again.reset, "{next:?}");
        }
        // Material to another material keeps the frame; never extended: nothing to give back.
        assert!(!frame_step(true, Mode::Material(Backdrop::Acrylic)).reset);
        assert!(!frame_step(false, Mode::Clear).reset);
        assert!(!frame_step(false, Mode::Solid).reset);
    }

    #[test]
    fn a_tint_or_opacity_change_with_contrast_off_keeps_the_same_theme() {
        use alacritty_terminal::vte::ansi::Rgb;
        let tint = |r| Some(Rgb { r, g: 0, b: 0 });
        let s = |a: f32, t, c: f32| TermSettings {
            bg_alpha: a,
            window_tint: t,
            min_contrast: c,
            ..TermSettings::default()
        };
        // Contrast off: a picker drag or opacity move changes neither the key nor the theme.
        assert_eq!(
            renderer_theme_key(&s(0.8, tint(10), 0.0)),
            renderer_theme_key(&s(0.6, tint(200), 0.0))
        );
        let mut a = Theme::dark();
        let mut b = Theme::dark();
        apply_pane_look(&mut a, &s(0.8, tint(10), 0.0));
        apply_pane_look(&mut b, &s(0.6, None, 0.0));
        assert_eq!(a, b);
        // Contrast on: the tint is measured against, so it is part of both.
        assert_ne!(
            renderer_theme_key(&s(0.8, tint(10), 4.5)),
            renderer_theme_key(&s(0.8, tint(200), 4.5))
        );
        apply_pane_look(&mut a, &s(0.8, tint(10), 4.5));
        assert_eq!(a.window_tint, tint(10));
        assert_eq!(a.cell_bg_alpha, 0.8);
    }
}
