//! Application-global runtime and window registry (`docs/ui-design.md` section 2, item 16).
//!
//! Splits process-wide state (the single SQLite store, services, settings/themes/profiles/keymap
//! snapshots, auto-lock idle timer, keychain watcher, update controller, cross-window broadcast
//! state, and pending file-transfer cleanups) out of [`Root`] so any number of OS windows can
//! share one store and stay synchronized without duplicate timers, sockets, or database handles.

use crate::actions::Keymap;
use crate::app::{
    self, KeymapGlobal, ProfilesGlobal, Services, SettingsGlobal, TemporaryProfile, ThemesGlobal,
};
use crate::main_bounds::{FittedRestore, MainBoundsState, MainWindowBounds};
use crate::root::{Initial, OpenFailure, Opened, Root, open_temporary, take_prefetched_store};
use crate::ui::broadcast::{self, Broadcast, Ended, Stopped};
use crate::ui::palette::Palette;
use crate::ui::panes::{DetachedTab, Layout, PaneId};
use crate::ui::tiles::Dir;
use crate::ui::toast::ToastLevel;
use futures::StreamExt;
use gpui::{
    AnyWindowHandle, App, AppContext, BorrowAppContext, Bounds, Entity, Global, Task, WeakEntity,
    Window, WindowBounds, WindowHandle, WindowId, WindowOptions, px, size,
};
use nekoterm_store::profiles::{Profile, ProfileChange};
use nekoterm_store::settings::AppSettings;
use nekoterm_store::{Store, Theme as StoreTheme};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Offset applied to newly opened windows when another window is already open, so stacked
/// windows stay visibly distinct.
const CASCADE_OFFSET: f32 = 28.0;

/// Minimum OS window size in logical pixels (`Settings` and modals are held to this floor).
pub const MIN_WINDOW_WIDTH: f32 = 640.0;
pub const MIN_WINDOW_HEIGHT: f32 = 480.0;

/// Minimum window size passed to [`WindowOptions::window_min_size`].
pub fn min_window_size() -> gpui::Size<gpui::Pixels> {
    size(px(MIN_WINDOW_WIDTH), px(MIN_WINDOW_HEIGHT))
}

/// Size of a window opened with no other window to copy: three quarters of the screen, at least 1000 x 640
/// (the size the end-to-end scripts look for; their 1280 x 800 screen gives exactly that) and at
/// most 1600 x 1000, never larger than the screen and, when the screen is short, leaving room for a
/// taskbar or dock (`SCREEN_SLACK`). `screen` is the display size in logical
/// pixels, when known.
pub fn first_window_size(screen: Option<(f32, f32)>) -> gpui::Size<gpui::Pixels> {
    const SHARE: f32 = 0.75;
    let (w, h) = match screen {
        Some((sw, sh)) if sw.is_finite() && sh.is_finite() && sw > 0.0 && sh > 0.0 => (
            (sw * SHARE).clamp(FIRST_WIDTH, 1600.0).min(sw),
            (sh * SHARE)
                .clamp(FIRST_HEIGHT, 1000.0)
                .min(sh - crate::main_bounds::SCREEN_SLACK),
        ),
        _ => (FIRST_WIDTH, FIRST_HEIGHT),
    };
    clamp_window_size(size(px(w), px(h)))
}

/// Smallest first-window size (and the size used when the screen size is unknown).
const FIRST_WIDTH: f32 = 1000.0;
const FIRST_HEIGHT: f32 = 640.0;

/// Clamp an initial or cascaded window size so it never falls below the minimum window size.
pub fn clamp_window_size(s: gpui::Size<gpui::Pixels>) -> gpui::Size<gpui::Pixels> {
    let w = f32::from(s.width);
    let h = f32::from(s.height);
    size(
        px(if w.is_finite() {
            w.max(MIN_WINDOW_WIDTH)
        } else {
            MIN_WINDOW_WIDTH
        }),
        px(if h.is_finite() {
            h.max(MIN_WINDOW_HEIGHT)
        } else {
            MIN_WINDOW_HEIGHT
        }),
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowSummary {
    pub id: WindowId,
    pub number: usize,
    pub title: String,
    pub tab_count: usize,
}

/// Pure metadata registry of open windows (unit tested without a display server).
#[derive(Default)]
pub struct RegistryModel {
    order: Vec<WindowId>,
    entries: HashMap<WindowId, WindowSummary>,
    active: Option<WindowId>,
    next_number: usize,
}

impl RegistryModel {
    /// Register a newly opened window, assigning it a sequential display number.
    pub fn register(&mut self, id: WindowId, title: String, tab_count: usize) -> usize {
        if let Some(existing) = self.entries.get(&id) {
            return existing.number;
        }
        self.next_number += 1;
        let number = self.next_number;
        self.order.push(id);
        self.entries.insert(
            id,
            WindowSummary {
                id,
                number,
                title,
                tab_count,
            },
        );
        self.active = Some(id);
        number
    }

    /// Remove a closed window; if it was the active one, fall back to the most recent remaining window.
    pub fn unregister(&mut self, id: WindowId) {
        self.order.retain(|w| *w != id);
        self.entries.remove(&id);
        if self.active == Some(id) {
            self.active = self.order.last().copied();
        }
    }

    pub fn set_active(&mut self, id: WindowId) {
        if self.entries.contains_key(&id) {
            self.active = Some(id);
        }
    }

    pub fn update_summary(&mut self, id: WindowId, title: String, tab_count: usize) {
        if let Some(e) = self.entries.get_mut(&id) {
            e.title = title;
            e.tab_count = tab_count;
        }
    }

    pub fn active(&self) -> Option<WindowId> {
        self.active
            .filter(|id| self.entries.contains_key(id))
            .or_else(|| self.order.last().copied())
    }

    pub fn count(&self) -> usize {
        self.order.len()
    }

    /// The number the OS title of window `id` carries: its "Window N" number while more than one
    /// window is open (a lone window needs no name), else None.
    pub fn title_number(&self, id: WindowId) -> Option<usize> {
        self.entries
            .get(&id)
            .filter(|_| self.order.len() > 1)
            .map(|e| e.number)
    }

    pub fn number(&self, id: WindowId) -> Option<usize> {
        self.entries.get(&id).map(|e| e.number)
    }

    pub fn is_last(&self, id: WindowId) -> bool {
        self.order.len() <= 1 && self.entries.contains_key(&id)
    }

    pub fn ordered_ids(&self) -> Vec<WindowId> {
        self.order.clone()
    }

    /// Other open windows in creation order, formatted for "Move tab to window...".
    pub fn other_windows(&self, excluding: WindowId) -> Vec<WindowSummary> {
        self.order
            .iter()
            .filter(|id| **id != excluding)
            .filter_map(|id| self.entries.get(id).cloned())
            .collect()
    }

    #[cfg(test)]
    pub fn entry(&self, id: WindowId) -> Option<&WindowSummary> {
        self.entries.get(&id)
    }
}

/// Format a window summary for menus ("Window 2 — prod (3 tabs)").
pub fn format_window_label(s: &WindowSummary) -> String {
    let title = crate::ui::display::title_text(&s.title, "NekoTerm");
    if s.tab_count == 1 {
        format!("Window {} — {title}", s.number)
    } else {
        format!("Window {} — {title} ({} tabs)", s.number, s.tab_count)
    }
}

#[derive(Clone)]
pub enum StorePhase {
    Opening,
    Ready {
        profile_existed: bool,
        temporary: bool,
    },
    Failed(OpenFailure),
}

struct LiveWindow {
    handle: AnyWindowHandle,
    root: WeakEntity<Root>,
    bounds: Bounds<gpui::Pixels>,
    last_valid_bounds: Option<MainWindowBounds>,
    bounds_saved_on_close: bool,
    /// The window opened at a stored place that did not fit its display (item 11): while it is
    /// still at the fitted rectangle, both saves of its place (the session's and the app-wide
    /// key) write the stored one. The one owner of that record; the first move or resize ends
    /// it (`cache_live_main_bounds`, `unfit_for_save`).
    fitted: Option<FittedRestore>,
}

/// App-global runtime state stored as a GPUI `Global`.
pub struct AppRuntime {
    pub registry: RegistryModel,
    windows: HashMap<WindowId, LiveWindow>,
    pub store_phase: StorePhase,
    store_open_gen: u64,
    store_open_task: Option<Task<()>>,
    store_watcher_tasks: Vec<Task<()>>,
    pub settings: Arc<AppSettings>,
    pub themes: Arc<Vec<StoreTheme>>,
    pub profiles: Arc<Vec<Profile>>,
    pub layouts: Vec<nekoterm_store::layouts::SavedLayout>,
    pub keymap: Keymap,
    pub palette: Palette,
    read_gen: u64,
    /// Whether settings reloads are failing, so the warning comes once per outage.
    reload_health: ReloadHealth,
    applied_gen: u64,
    pending_restore: Option<(Option<PathBuf>, crate::update::restore::Taken)>,
    initial_restore_taken: bool,
    pub update: Option<Entity<crate::update::UpdateController>>,
    /// The one broadcast of the app and the window that started it (`ui/broadcast.rs`).
    pub broadcast: broadcast::Owner<WindowId>,
    /// App-wide Live Broadcast Fleet Diff store (`ui/fleet_diff.rs`).
    pub fleet_diff: crate::ui::fleet_diff::FleetDiffStore,
    window_prod_panes: HashMap<WindowId, std::collections::HashSet<PaneId>>,
    last_activity: Instant,
    idle_locked: bool,
    lock_task: Option<Task<()>>,
    pub keychain_waiting: bool,
    /// Where an app quit is (`crate::quit`).
    pub quit: crate::quit::Quit,
    pub startup_custom_titlebar: bool,
    /// True during non-interactive runs (`--selftest`, automated test runtimes) where first-run
    /// onboarding tabs such as Welcome must never open in front of the default terminal.
    pub non_interactive: bool,
    main_bounds: MainBoundsState,
    /// Set while the restored first window still has the rectangle fitted to a small display.
    /// Where the first window of the session to restore was (read before the first window
    /// opens; taken by it).
    startup_place: Option<MainWindowBounds>,
    main_bounds_commit_seq: Arc<std::sync::Mutex<u64>>,
    pub sync_auto: crate::sync_auto::AutoSyncGuard,
    sync_dialog_windows: HashMap<WindowId, usize>,
    manual_apply_in_flight: usize,
    sync_auto_poll_task: Option<Task<()>>,
    sync_auto_debounce_task: Option<Task<()>>,
    sync_auto_settle_task: Option<Task<()>>,
    cleanups: Vec<futures::channel::oneshot::Receiver<bool>>,
    pub(crate) mcp_bridge: crate::mcp_bridge::BridgeRuntime,
    pub mcp_clients: Arc<nekoterm_core::mcp::McpClientManager>,
    pub kube_port_forwards: Arc<nekoterm_core::containers::KubePortForwardManager>,
    mcp_idle_task: Option<Task<()>>,
    /// Top-anchored drop-down visor window id and visibility state (`crate::visor`).
    pub visor_window: Option<WindowId>,
    pub visor_visible: bool,
    /// Desktop system tray handle (`None` in headless CI, tests, or unsupported OS).
    tray: Option<crate::tray::TrayController>,
    /// A test has no desktop tray: this stands in for one.
    #[cfg(test)]
    tray_for_test: bool,
    /// Windows hidden to the system tray (restored on tray click).
    tray_hidden_windows: std::collections::HashSet<WindowId>,
    _subs: Vec<gpui::Subscription>,
    _tasks: Vec<Task<()>>,
}

impl Global for AppRuntime {}

impl Default for AppRuntime {
    fn default() -> Self {
        let settings = Arc::new(AppSettings::default());
        let themes = Arc::new(nekoterm_store::theme::builtin_themes());
        let palette = effective_palette(
            &themes[0],
            &settings,
            nekoterm_core::platform::high_contrast(),
        );
        let keymap = Keymap::from_overrides(&settings.keybindings);
        AppRuntime {
            registry: RegistryModel::default(),
            windows: HashMap::new(),
            store_phase: StorePhase::Opening,
            store_open_gen: 0,
            store_open_task: None,
            store_watcher_tasks: Vec::new(),
            settings,
            themes,
            profiles: Arc::new(Vec::new()),
            layouts: Vec::new(),
            keymap,
            palette,
            read_gen: 0,
            reload_health: ReloadHealth::default(),
            applied_gen: 0,
            pending_restore: None,
            initial_restore_taken: false,
            update: None,
            broadcast: broadcast::Owner::default(),
            fleet_diff: crate::ui::fleet_diff::FleetDiffStore::new(),
            window_prod_panes: HashMap::new(),
            last_activity: Instant::now(),
            idle_locked: false,
            lock_task: None,
            keychain_waiting: false,
            quit: crate::quit::Quit::default(),
            startup_custom_titlebar: true,
            non_interactive: false,
            main_bounds: MainBoundsState::default(),
            startup_place: None,
            main_bounds_commit_seq: Arc::new(std::sync::Mutex::new(0)),
            sync_auto: crate::sync_auto::AutoSyncGuard::default(),
            sync_dialog_windows: HashMap::new(),
            manual_apply_in_flight: 0,
            sync_auto_poll_task: None,
            sync_auto_debounce_task: None,
            sync_auto_settle_task: None,
            cleanups: Vec::new(),
            mcp_bridge: crate::mcp_bridge::BridgeRuntime::default(),
            mcp_clients: Arc::new(nekoterm_core::mcp::McpClientManager::new()),
            kube_port_forwards: Arc::new(nekoterm_core::containers::KubePortForwardManager::new()),
            mcp_idle_task: None,
            visor_window: None,
            visor_visible: false,
            tray: None,
            #[cfg(test)]
            tray_for_test: false,
            tray_hidden_windows: std::collections::HashSet::new(),
            _subs: Vec::new(),
            _tasks: Vec::new(),
        }
    }
}

/// Build the effective chrome [`Palette`] for `theme`, applying high-contrast adaptation when
/// `ui.high_contrast` (or the OS high-contrast flag under `"auto"`) is active.
pub fn effective_palette(
    theme: &StoreTheme,
    settings: &AppSettings,
    os_high_contrast: bool,
) -> Palette {
    let base = Palette::from_theme(theme);
    if crate::readable::high_contrast_effective(settings, os_high_contrast) {
        base.with_high_contrast()
    } else {
        base
    }
}

/// Ensure `AppRuntime` and base GPUI globals exist (safe to call from tests or `main`).
pub fn ensure_runtime(cx: &mut App) {
    if cx.try_global::<AppRuntime>().is_some() {
        return;
    }
    let mut rt = AppRuntime::default();
    let update = cx.new(|_| crate::update::UpdateController::new());
    let sub = cx.subscribe(&update, |_u, ev: &crate::update::UpdateEvent, cx| {
        on_update_event(ev, cx);
    });
    rt._subs.push(sub);
    rt.update = Some(update);
    // Fades on or off before the first window draws (a toast or dialog can come before any
    // window is activated); read again on each activation (`Root::sync_window_globals`).
    crate::ui::motion::set_reduced(nekoterm_core::platform::reduce_motion());
    cx.set_global(rt.palette);
    cx.set_global(SettingsGlobal(rt.settings.clone()));
    cx.set_global(ThemesGlobal(rt.themes.clone()));
    cx.set_global(ProfilesGlobal(rt.profiles.clone()));
    cx.set_global(KeymapGlobal(rt.keymap.clone()));
    cx.set_global(crate::sync_auto::SyncAutoGlobal::default());
    crate::ui::focus::FocusHost::register(cx, crate::view_window::is_view_window, |cx| {
        active_root(cx).map(|(id, _, _)| id)
    });
    cx.set_global(rt);
}

/// Initialize the app runtime from `main`, recording the startup title bar preference,
/// peeked main window bounds, and non-interactive (`--selftest`) mode, and starting keychain watch
/// and store open.
pub fn init_with_startup(
    custom_titlebar: bool,
    startup_main_bounds: Option<MainWindowBounds>,
    startup_place: Option<MainWindowBounds>,
    non_interactive: bool,
    cx: &mut App,
) {
    ensure_runtime(cx);
    cx.update_global::<AppRuntime, _>(|rt, _| {
        rt.startup_custom_titlebar = custom_titlebar;
        rt.non_interactive = non_interactive;
        rt.main_bounds.seed_startup_peek(startup_main_bounds);
        rt.startup_place = startup_place;
    });
    watch_keychain(cx);
    start_store_open(cx);
    if !non_interactive {
        crate::tray::TrayController::start_async(cx, |tray, cx| {
            if let Some(tray) = tray
                && cx.try_global::<AppRuntime>().is_some()
                && !is_quitting(cx)
            {
                cx.update_global::<AppRuntime, _>(|rt, _| {
                    rt.tray = Some(tray);
                });
            }
        });
    }
}

/// Whether a live desktop system tray icon is currently registered.
pub fn tray_active(cx: &App) -> bool {
    #[cfg(test)]
    if cx
        .try_global::<AppRuntime>()
        .is_some_and(|rt| rt.tray_for_test)
    {
        return true;
    }
    cx.try_global::<AppRuntime>()
        .is_some_and(|rt| rt.tray.is_some())
}

#[cfg(all(test, not(windows)))]
pub(crate) fn set_tray_active_for_test(cx: &mut App) {
    ensure_runtime(cx);
    cx.update_global::<AppRuntime, _>(|rt, _| rt.tray_for_test = true);
}

/// Hide or minimize `window` into the system tray without closing it.
pub fn hide_window_to_tray(window: &mut Window, cx: &mut App) {
    let wid = window.window_handle().window_id();
    if cx.try_global::<AppRuntime>().is_some() {
        cx.update_global::<AppRuntime, _>(|rt, _| {
            rt.tray_hidden_windows.insert(wid);
            if rt.visor_window == Some(wid) {
                rt.visor_visible = false;
            }
        });
    }
    if let Some(hwnd) = crate::native_window::hwnd_of(window) {
        nekoterm_core::platform::window_vis::hide(hwnd);
    } else {
        #[cfg(not(test))]
        window.minimize_window();
    }
}

/// Show a window that was hidden or minimized to the system tray.
fn show_window_from_tray(handle: AnyWindowHandle, cx: &mut App) {
    let wid = handle.window_id();
    if cx.try_global::<AppRuntime>().is_some() {
        cx.update_global::<AppRuntime, _>(|rt, _| {
            rt.tray_hidden_windows.remove(&wid);
            if rt.visor_window == Some(wid) {
                rt.visor_visible = true;
            }
        });
    }
    cx.activate(true);
    let _ = handle.update(cx, |_, window, _| {
        if let Some(hwnd) = crate::native_window::hwnd_of(window) {
            nekoterm_core::platform::window_vis::show(hwnd);
        }
        window.activate_window();
    });
}

/// Unhide `handle` if it is currently hidden in the system tray or minimized, so hand-over
/// requests and Quit confirmation dialogs are always presented on a visible window.
fn unhide_if_tray_hidden(handle: AnyWindowHandle, cx: &mut App) {
    let wid = handle.window_id();
    let hidden = cx
        .try_global::<AppRuntime>()
        .is_some_and(|rt| rt.tray_hidden_windows.contains(&wid));
    let minimized = handle
        .update(cx, |_, window, _| {
            crate::native_window::is_minimized(window)
        })
        .unwrap_or(false);
    if hidden || minimized {
        show_window_from_tray(handle, cx);
    }
}

/// Restore all non-visor windows currently hidden in the tray (called when `ui.minimize_to_tray`
/// is turned off so windows never remain stranded off-screen).
fn restore_tray_hidden_windows(cx: &mut App) {
    let handles: Vec<AnyWindowHandle> = cx
        .try_global::<AppRuntime>()
        .map(|rt| {
            rt.tray_hidden_windows
                .iter()
                .filter(|id| rt.visor_window != Some(**id))
                .filter_map(|id| rt.windows.get(id).map(|w| w.handle))
                .collect()
        })
        .unwrap_or_default();
    for h in handles {
        show_window_from_tray(h, cx);
    }
}

/// Toggle visibility of the main terminal window from the system tray.
#[cfg_attr(test, allow(dead_code))]
pub fn toggle_main_window_from_tray(cx: &mut App) {
    let hidden: Vec<AnyWindowHandle> = cx
        .try_global::<AppRuntime>()
        .map(|rt| {
            rt.tray_hidden_windows
                .iter()
                .filter(|id| rt.visor_window != Some(**id))
                .filter_map(|id| rt.windows.get(id).map(|w| w.handle))
                .collect()
        })
        .unwrap_or_default();
    if !hidden.is_empty() {
        for h in hidden {
            show_window_from_tray(h, cx);
        }
        return;
    }
    if let Some(handle) = target_terminal_window(cx) {
        let is_active = handle
            .update(cx, |_, window, _| {
                window.is_window_active() && !crate::native_window::is_minimized(window)
            })
            .unwrap_or(false);
        if is_active {
            let _ = handle.update(cx, |_, window, cx| hide_window_to_tray(window, cx));
        } else {
            show_window_from_tray(handle, cx);
        }
    } else {
        let _ = open_new_window(Vec::new(), cx);
    }
}

/// Request an explicit application quit from the system tray menu.
#[cfg_attr(test, allow(dead_code))]
pub fn request_quit_from_tray(cx: &mut App) {
    if let Some(anchor) = active_window_id(cx).or_else(|| terminal_window_ids(cx).first().copied())
    {
        request_app_quit(false, anchor, cx);
    } else {
        quit_now_all(false, cx);
    }
}

/// Toggle the top-anchored drop-down visor terminal window. Opens one if none exists yet;
/// otherwise hides it when visible or restores and activates it when hidden.
/// Honors `ui.visor_enabled` (shows a helpful toast if disabled).
pub fn toggle_visor(cx: &mut App) -> Option<WindowHandle<Root>> {
    ensure_runtime(cx);
    prune_closed_windows(cx);
    let visor_enabled = cx
        .try_global::<AppRuntime>()
        .is_some_and(|rt| crate::visor::enabled(&rt.settings));
    if !visor_enabled {
        toast_active(
            ToastLevel::Info,
            "Enable Drop-down visor in Settings > Window first.".into(),
            cx,
        );
        return None;
    }
    let existing = cx.try_global::<AppRuntime>().and_then(|rt| {
        let id = rt.visor_window?;
        let w = rt.windows.get(&id)?;
        Some((id, w.handle, rt.visor_visible))
    });
    if let Some((id, handle, visible)) = existing {
        if visible {
            cx.update_global::<AppRuntime, _>(|rt, _| {
                rt.visor_visible = false;
                rt.tray_hidden_windows.insert(id);
            });
            let _ = handle.update(cx, |_, window, _| {
                if let Some(hwnd) = crate::native_window::hwnd_of(window) {
                    nekoterm_core::platform::window_vis::hide(hwnd);
                } else {
                    #[cfg(not(test))]
                    window.minimize_window();
                }
            });
        } else {
            show_window_from_tray(handle, cx);
        }
        return handle.downcast::<Root>();
    }

    let height_pct = cx
        .try_global::<AppRuntime>()
        .map_or(crate::visor::DEFAULT_HEIGHT_PCT, |rt| {
            crate::visor::height_pct(&rt.settings)
        });
    let display = cx.primary_display();
    let display_id = display.as_ref().map(|d| d.id());
    let disp_bounds = display.map_or_else(
        || Bounds::new(gpui::point(px(0.0), px(0.0)), size(px(1280.0), px(800.0))),
        |d| d.bounds(),
    );
    let bounds = crate::visor::visor_bounds(disp_bounds, height_pct);
    let custom_titlebar = effective_custom_titlebar(cx);
    let os = crate::ui::titlebar::TitlebarOs::current();
    let opened = cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            display_id,
            window_min_size: Some(min_window_size()),
            titlebar: Some(crate::ui::titlebar::titlebar_options(os, custom_titlebar)),
            window_decorations: crate::ui::titlebar::window_decorations(os, custom_titlebar),
            ..Default::default()
        },
        move |window, cx| cx.new(|cx| Root::new(window, cx, Vec::new(), custom_titlebar)),
    );
    match opened {
        Ok(h) => {
            let wid = h.window_id();
            cx.update_global::<AppRuntime, _>(|rt, _| {
                rt.visor_window = Some(wid);
                rt.visor_visible = true;
            });
            cx.activate(true);
            let _ = h.update(cx, |_, window, _| window.activate_window());
            Some(h)
        }
        Err(e) => {
            eprintln!("nekoterm: could not open visor window: {e}");
            None
        }
    }
}

/// Whether the process is running non-interactively (`--selftest` or automated test runtime).
pub fn is_non_interactive(cx: &App) -> bool {
    cx.try_global::<AppRuntime>()
        .is_some_and(|rt| rt.non_interactive)
}

#[allow(dead_code)]
/// Initialize the app runtime from `main`, recording the startup title bar preference and
/// starting keychain watch and store open.
pub fn init_with_titlebar(custom_titlebar: bool, cx: &mut App) {
    init_with_startup(custom_titlebar, None, None, false, cx);
}

#[allow(dead_code)]
/// Initialize the app runtime from `main` with default title bar preference.
pub fn init(cx: &mut App) {
    init_with_titlebar(true, cx);
}

fn effective_custom_titlebar(cx: &App) -> bool {
    cx.try_global::<AppRuntime>()
        .map(|rt| match rt.store_phase {
            StorePhase::Opening => rt.startup_custom_titlebar,
            _ => crate::ui::titlebar::enabled(&rt.settings),
        })
        .unwrap_or(true)
}

/// Initialize the app runtime in tests with an already-opened in-memory store (never touching disk
/// or the OS keychain).
#[cfg(all(test, not(windows)))]
pub fn init_for_test(store: Store, cx: &mut App) {
    let snap = store.load_startup_snapshot().expect("snapshot");
    let layouts = store.list_layouts().unwrap_or_default();
    let sftp_resume_key = store.sftp_resume_key().ok();
    let opened = Opened {
        store,
        settings: snap.settings,
        themes: snap.themes,
        profiles: snap.profiles,
        layouts,
        trust_key: Arc::new(crate::binding_trust::TrustKey::ephemeral()),
        sftp_resume_key,
        profile_existed: snap.profile_existed,
        restore: (None, crate::update::restore::Taken::NoFile),
    };
    ensure_runtime(cx);
    cx.update_global::<AppRuntime, _>(|rt, _| {
        rt.non_interactive = true;
    });
    on_store_opened(Ok(opened), cx);
}

/// Which window does the first start's work (update-restart tabs, the opt-in restore, What's
/// new or Welcome): the oldest live window still waiting for it. `order` is the live windows in
/// creation order; a window not in it yet (being made) is the youngest. Stated here, so it does
/// not depend on the order windows hear that the store opened (audit 2 G8 review).
pub fn gets_start_work<I: Copy + PartialEq>(
    me: I,
    order: &[I],
    waiting: impl Fn(I) -> bool,
) -> bool {
    order
        .iter()
        .copied()
        .take_while(|&id| id != me)
        .all(|id| !waiting(id))
}

/// [`take_startup_restore`] for window `me`, by the rule of [`gets_start_work`]. `me`'s own root
/// is being updated by the caller and is not read.
pub fn take_startup_restore_for(
    me: WindowId,
    cx: &mut App,
) -> Option<(Option<PathBuf>, crate::update::restore::Taken)> {
    let windows = live_windows(cx);
    let order: Vec<WindowId> = windows.iter().map(|(id, _, _)| *id).collect();
    let waiting: Vec<WindowId> = windows
        .iter()
        .filter(|(id, _, _)| *id != me)
        .filter(|(_, _, root)| {
            root.upgrade()
                .is_some_and(|r| r.read(cx).start_work_waiting())
        })
        .map(|(id, _, _)| *id)
        .collect();
    if !gets_start_work(me, &order, |id| waiting.contains(&id)) {
        return None;
    }
    take_startup_restore(cx)
}

/// Take the startup restore snapshot once for the very first window only.
pub fn take_startup_restore(
    cx: &mut App,
) -> Option<(Option<PathBuf>, crate::update::restore::Taken)> {
    cx.try_global::<AppRuntime>()?;
    cx.update_global::<AppRuntime, _>(|rt, _| {
        if rt.initial_restore_taken {
            None
        } else {
            rt.initial_restore_taken = true;
            rt.pending_restore.take()
        }
    })
}

pub fn is_quitting(cx: &App) -> bool {
    cx.try_global::<AppRuntime>()
        .is_some_and(|rt| rt.quit.is_quitting())
}

pub fn keychain_waiting(cx: &App) -> bool {
    cx.try_global::<AppRuntime>()
        .is_some_and(|rt| rt.keychain_waiting)
}

pub fn other_windows(excluding: WindowId, cx: &App) -> Vec<WindowSummary> {
    cx.try_global::<AppRuntime>()
        .map(|rt| rt.registry.other_windows(excluding))
        .unwrap_or_default()
}

/// Run `f` after the platform's window callback that is on the stack has returned.
///
/// A window's close button reaches `Window::on_window_should_close` from inside the X11 client
/// (gpui 0.2.2 holds the client state borrowed while it calls it). `cx.defer` does not leave
/// that call: gpui runs deferred work at the end of the same update, still inside it, and
/// anything there that asks the platform (quit, appearance, executors) panics with "RefCell
/// already borrowed" and, in a release build, aborts the app. Work started from such a callback
/// goes through here instead: it runs from the main-thread executor, on a later turn of the loop.
pub fn after_platform_callback(cx: &mut App, f: impl FnOnce(&mut App) + 'static) {
    cx.spawn(async move |cx| {
        let _ = cx.update(f);
    })
    .detach();
}

pub fn is_last_window(id: WindowId, cx: &App) -> bool {
    cx.try_global::<AppRuntime>()
        .is_none_or(|rt| rt.registry.is_last(id))
}

pub fn active_window_id(cx: &App) -> Option<WindowId> {
    cx.try_global::<AppRuntime>()?.registry.active()
}

pub fn active_window_handle(cx: &App) -> Option<AnyWindowHandle> {
    let rt = cx.try_global::<AppRuntime>()?;
    let id = rt.registry.active()?;
    rt.windows.get(&id).map(|w| w.handle)
}

/// The OS window of the terminal window `id`, while it is open.
pub fn handle_of(id: WindowId, cx: &App) -> Option<AnyWindowHandle> {
    cx.try_global::<AppRuntime>()?
        .windows
        .get(&id)
        .map(|w| w.handle)
}

/// The terminal windows, in the order they opened.
pub fn terminal_window_ids(cx: &App) -> Vec<WindowId> {
    cx.try_global::<AppRuntime>()
        .map_or_else(Vec::new, |rt| rt.registry.ordered_ids())
}

/// The root of the terminal window used last (the registry's active one), else of the first
/// open one: whose views a view in its own window shows.
pub fn active_root(cx: &App) -> Option<(WindowId, AnyWindowHandle, Entity<Root>)> {
    let rt = cx.try_global::<AppRuntime>()?;
    rt.registry
        .active()
        .into_iter()
        .chain(rt.registry.ordered_ids())
        .find_map(|id| {
            let w = rt.windows.get(&id)?;
            Some((id, w.handle, w.root.upgrade()?))
        })
}

pub fn current_read_gen(cx: &App) -> u64 {
    cx.try_global::<AppRuntime>().map_or(0, |rt| rt.read_gen)
}

pub fn window_count(cx: &App) -> usize {
    cx.try_global::<AppRuntime>()
        .map_or(0, |rt| rt.registry.count())
}

/// 1-based sequential display number of terminal window `id` (falls back to 1 if unregistered).
pub(crate) fn window_number(id: WindowId, cx: &App) -> usize {
    cx.try_global::<AppRuntime>()
        .and_then(|rt| rt.registry.number(id))
        .unwrap_or(1)
}

/// Should `window` update single-instance GPUI globals (the toast host, palette,
/// `WindowStatus`, etc.; not the keyboard gate, which is per window)? Background windows redrawing (e.g. terminal output)
/// must not overwrite globals owned by the active window.
pub fn is_active_window_for_globals(window: &Window, cx: &App) -> bool {
    if window.is_window_active() || window_count(cx) <= 1 {
        return true;
    }
    active_window_id(cx) == Some(window.window_handle().window_id())
}

/// Keep `AppRuntime`'s cached settings and `SettingsGlobal` in sync after an optimistic local
/// settings update (before the SQLite write event cycles back).
pub fn update_settings_optimistic(settings: Arc<AppSettings>, cx: &mut App) {
    let mut tray_turned_off = false;
    if cx.try_global::<AppRuntime>().is_some() {
        cx.update_global::<AppRuntime, _>(|rt, _| {
            tray_turned_off = crate::visor::minimize_to_tray(&rt.settings)
                && !crate::visor::minimize_to_tray(&settings);
            rt.settings = settings.clone();
        });
    }
    cx.set_global(SettingsGlobal(settings));
    if tray_turned_off {
        restore_tray_hidden_windows(cx);
    }
    crate::mcp_bridge::sync_from_runtime(cx);
    reconcile_mcp_clients(cx);
}

/// Build the request-time Streamable HTTP Bearer auth resolver for `AppRuntime::mcp_clients`.
///
/// Reads `Env` variables fresh and leases `Vault` tokens via `Store::lease_mcp_server_token`
/// immediately before each HTTP request so locking the vault blocks subsequent requests without
/// caching plaintext tokens long-lived.
fn build_mcp_http_auth_resolver(svc: Services) -> nekoterm_core::mcp::McpHttpAuthResolver {
    Arc::new(move |cfg: &nekoterm_core::mcp::McpServerConfig| {
        let nekoterm_core::mcp::McpTransportKind::StreamableHttp { auth_source, .. } =
            &cfg.transport
        else {
            return Ok(None);
        };
        match auth_source {
            nekoterm_core::mcp::McpAuthSource::None => Ok(None),
            nekoterm_core::mcp::McpAuthSource::Env { var } => match std::env::var(var) {
                Ok(v) => {
                    let trimmed = v.trim();
                    if trimmed.is_empty() {
                        Err(nekoterm_core::mcp::McpClientError::InvalidConfig(format!(
                            "Environment variable '{var}' is empty."
                        )))
                    } else if trimmed.chars().any(char::is_control) {
                        Err(nekoterm_core::mcp::McpClientError::InvalidConfig(format!(
                            "Environment variable '{var}' contains invalid control characters."
                        )))
                    } else {
                        Ok(Some(zeroize::Zeroizing::new(trimmed.to_string())))
                    }
                }
                Err(std::env::VarError::NotPresent) => {
                    Err(nekoterm_core::mcp::McpClientError::InvalidConfig(format!(
                        "Environment variable '{var}' is not set."
                    )))
                }
                Err(std::env::VarError::NotUnicode(_)) => {
                    Err(nekoterm_core::mcp::McpClientError::InvalidConfig(format!(
                        "Environment variable '{var}' is not valid UTF-8."
                    )))
                }
            },
            nekoterm_core::mcp::McpAuthSource::Vault => {
                let read_lease = || {
                    let secrets = svc.secret_store()?;
                    svc.store().lease_mcp_server_token(&*secrets, &cfg.id)
                };
                let lease_res = match read_lease() {
                    Err(nekoterm_store::Error::BackendChanged) => {
                        svc.forget_secret_store();
                        read_lease()
                    }
                    r => r,
                };
                match lease_res {
                    Ok(Some(lease)) => match lease.with(|v| v.clone()) {
                        Some(tok) => {
                            let trimmed = tok.trim();
                            if trimmed.is_empty() {
                                Err(nekoterm_core::mcp::McpClientError::InvalidConfig(
                                    "Saved MCP auth token is empty. Update it in Manage MCP servers."
                                        .into(),
                                ))
                            } else if trimmed.chars().any(char::is_control) {
                                Err(nekoterm_core::mcp::McpClientError::InvalidConfig(
                                    "Saved MCP auth token contains invalid control characters. Update it in Manage MCP servers."
                                        .into(),
                                ))
                            } else {
                                Ok(Some(zeroize::Zeroizing::new(trimmed.to_string())))
                            }
                        }
                        None => Err(nekoterm_core::mcp::McpClientError::Io(
                            "The password vault locked before the MCP request could be sent."
                                .into(),
                        )),
                    },
                    Ok(None) => Err(nekoterm_core::mcp::McpClientError::InvalidConfig(
                        "No auth token is saved in the vault for this MCP server. Save one in Manage MCP servers."
                            .into(),
                    )),
                    Err(e) => Err(nekoterm_core::mcp::McpClientError::Io(
                        crate::app::describe_store_error_for(&svc, &e),
                    )),
                }
            }
        }
    })
}

/// Immediately bump the vault epoch synchronously and evict strictly Vault-authenticated HTTP
/// MCP sessions created before that epoch off the UI thread when the password vault locks.
pub fn evict_mcp_vault_sessions(cx: &App) {
    let Some(mgr) = cx
        .try_global::<AppRuntime>()
        .map(|rt| rt.mcp_clients.clone())
    else {
        return;
    };
    let epoch = mgr.bump_vault_epoch();
    if !mgr.has_any_slots() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("mcp-vault-evict".into())
        .stack_size(nekoterm_core::IO_THREAD_STACK)
        .spawn(move || {
            mgr.evict_vault_sessions_before(epoch);
        });
}

/// Evict/stop one pooled MCP server off the UI thread (used when rotating or clearing a Vault
/// auth token so an existing `Mcp-Session-Id` is never reused with stale credentials).
pub fn stop_mcp_server_bg(server_id: String, cx: &App) {
    let Some(mgr) = cx
        .try_global::<AppRuntime>()
        .map(|rt| rt.mcp_clients.clone())
    else {
        return;
    };
    if !mgr.has_any_slots() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("mcp-server-stop".into())
        .stack_size(nekoterm_core::IO_THREAD_STACK)
        .spawn(move || {
            mgr.restart(&server_id);
        });
}

/// Shared persistent external MCP client manager (`None` only in isolated unit tests that never
/// initialized `AppRuntime`).
pub fn mcp_clients(cx: &App) -> Option<Arc<nekoterm_core::mcp::McpClientManager>> {
    cx.try_global::<AppRuntime>()
        .map(|rt| rt.mcp_clients.clone())
}

/// Evict pooled MCP clients whose configuration was removed, disabled, or modified, using the
/// given freshly saved `servers` snapshot. Reserves a monotonic sequence number synchronously on
/// the UI thread before spawning the background reconcile so delayed snapshots never overwrite
/// newer ones.
pub fn reconcile_mcp_clients_with(servers: Vec<nekoterm_core::mcp::McpServerConfig>, cx: &App) {
    let Some(mgr) = cx
        .try_global::<AppRuntime>()
        .map(|rt| rt.mcp_clients.clone())
    else {
        return;
    };
    if !mgr.has_any_slots() {
        return;
    }
    let seq = mgr.next_reconcile_seq();
    let _ = std::thread::Builder::new()
        .name("mcp-reconcile".into())
        .stack_size(nekoterm_core::IO_THREAD_STACK)
        .spawn(move || {
            mgr.reconcile_versioned(seq, &servers);
        });
}

/// Evict pooled MCP clients against the current `AppRuntime::settings` snapshot.
pub fn reconcile_mcp_clients(cx: &App) {
    let Some(servers) = cx
        .try_global::<AppRuntime>()
        .map(|rt| crate::mcp_modal::load_servers(&rt.settings))
    else {
        return;
    };
    reconcile_mcp_clients_with(servers, cx);
}

/// Run blocking external-MCP `work` on the background executor, ALWAYS arming the idle eviction
/// sweep on the UI thread when `work` finishes (even on `Err(Rpc)`, after `clear_history`, or if
/// the calling view was dropped mid-call), then deliver the result to `done` if the view is alive.
pub fn run_mcp_client_bg<V: 'static, T: Send + 'static>(
    cx: &mut gpui::Context<V>,
    work: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(&mut V, T, &mut gpui::Context<V>) + 'static,
) {
    cx.spawn(async move |this, cx| {
        let r = cx.background_spawn(async move { work() }).await;
        let _ = cx.update(ensure_mcp_idle_sweep);
        let _ = this.update(cx, |v, cx| done(v, r, cx));
    })
    .detach();
}

/// Ensure a periodic 60 s idle-eviction sweep is running while at least one external MCP server
/// process is active. Stops automatically as soon as zero live sessions remain so idle wakeups
/// stay at zero when no MCP servers are running.
pub fn ensure_mcp_idle_sweep(cx: &mut App) {
    let should_start = cx
        .try_global::<AppRuntime>()
        .is_some_and(|rt| rt.mcp_idle_task.is_none() && rt.mcp_clients.has_live_sessions());
    if !should_start {
        return;
    }
    let task = cx.spawn(async move |cx| {
        loop {
            cx.background_executor()
                .timer(Duration::from_secs(60))
                .await;
            let mgr = match cx.update(|cx| {
                cx.try_global::<AppRuntime>()
                    .map(|rt| rt.mcp_clients.clone())
            }) {
                Ok(Some(mgr)) => mgr,
                _ => break,
            };
            let mgr_bg = mgr.clone();
            let remaining = cx
                .background_executor()
                .spawn(async move {
                    mgr_bg.evict_idle();
                    mgr_bg.has_live_sessions()
                })
                .await;
            if !remaining {
                let done = cx
                    .update(|cx| {
                        if cx.try_global::<AppRuntime>().is_some() {
                            cx.update_global::<AppRuntime, _>(|rt, _| {
                                if !rt.mcp_clients.has_live_sessions() {
                                    rt.mcp_idle_task = None;
                                    true
                                } else {
                                    false
                                }
                            })
                        } else {
                            true
                        }
                    })
                    .unwrap_or(true);
                if done {
                    break;
                }
            }
        }
    });
    if cx.try_global::<AppRuntime>().is_some() {
        cx.update_global::<AppRuntime, _>(|rt, _| {
            rt.mcp_idle_task = Some(task);
        });
    }
}

fn stop_mcp_clients_in_background(
    cx: &mut App,
) -> Option<futures::channel::oneshot::Receiver<bool>> {
    let mgr = cx
        .try_global::<AppRuntime>()
        .map(|rt| rt.mcp_clients.clone())?;
    cx.update_global::<AppRuntime, _>(|rt, _| {
        rt.mcp_idle_task = None;
    });
    if !mgr.has_any_slots() {
        // Fast synchronous mark so no late caller can spawn a new MCP child during quit.
        mgr.shutdown_all();
        return None;
    }
    let (tx, rx) = futures::channel::oneshot::channel();
    let mgr_bg = mgr.clone();
    match std::thread::Builder::new()
        .name("mcp-clients-stop".into())
        .stack_size(nekoterm_core::IO_THREAD_STACK)
        .spawn(move || {
            mgr_bg.shutdown_all();
            let _ = tx.send(true);
        }) {
        Ok(_) => Some(rx),
        Err(_) => {
            mgr.shutdown_all();
            None
        }
    }
}

fn stop_kube_port_forwards_in_background(
    cx: &mut App,
) -> Option<futures::channel::oneshot::Receiver<bool>> {
    let mgr = cx
        .try_global::<AppRuntime>()
        .map(|rt| rt.kube_port_forwards.clone())?;
    if !mgr.has_live_forwards() {
        // Fast synchronous mark so no late caller can start a new port-forward during quit.
        mgr.shutdown_all();
        return None;
    }
    let (tx, rx) = futures::channel::oneshot::channel();
    let mgr_bg = mgr.clone();
    match std::thread::Builder::new()
        .name("kube-pf-stop".into())
        .stack_size(nekoterm_core::IO_THREAD_STACK)
        .spawn(move || {
            mgr_bg.shutdown_all();
            let _ = tx.send(true);
        }) {
        Ok(_) => Some(rx),
        Err(_) => {
            mgr.shutdown_all();
            None
        }
    }
}

/// Access the process-wide `kubectl port-forward` manager.
pub fn kube_port_forwards(
    cx: &App,
) -> Option<Arc<nekoterm_core::containers::KubePortForwardManager>> {
    cx.try_global::<AppRuntime>()
        .map(|rt| rt.kube_port_forwards.clone())
}

/// Look up the split layout and pane header heights of `tab_id` inside `win_id` (used when
/// checking cross-window dock drops).
pub fn tab_layout_and_headers_in_window(
    win_id: WindowId,
    tab_id: u64,
    cx: &App,
) -> Option<(Option<Layout>, HashMap<PaneId, f32>)> {
    let rt = cx.try_global::<AppRuntime>()?;
    let root = rt.windows.get(&win_id)?.root.upgrade()?;
    root.read(cx).tab_layout_and_headers_if_movable(tab_id, cx)
}

fn live_windows(cx: &App) -> Vec<(WindowId, AnyWindowHandle, WeakEntity<Root>)> {
    let Some(rt) = cx.try_global::<AppRuntime>() else {
        return Vec::new();
    };
    rt.registry
        .ordered_ids()
        .into_iter()
        .filter_map(|id| rt.windows.get(&id).map(|w| (id, w.handle, w.root.clone())))
        .collect()
}

/// The terminal windows and their roots, in the order they opened.
pub fn live_roots(cx: &App) -> Vec<(WindowId, AnyWindowHandle, WeakEntity<Root>)> {
    live_windows(cx)
}

/// The terminal window used last, else the first one open: where something with no window of
/// its own (a hand-off from a second instance, a toast, a prompt) is shown. Never a view
/// window (those draw a terminal window's views, and have no tabs, dialogs or toasts).
pub fn target_terminal_window(cx: &App) -> Option<AnyWindowHandle> {
    active_window_handle(cx).or_else(|| live_windows(cx).first().map(|(_, h, _)| *h))
}

/// Register a newly constructed `Root` window.
pub fn register_window(window: &Window, root: WeakEntity<Root>, cx: &mut App) {
    ensure_runtime(cx);
    let handle = window.window_handle();
    let id = handle.window_id();
    let bounds = window.bounds();
    cx.update_global::<AppRuntime, _>(|rt, _| {
        rt.registry.register(id, "NekoTerm".into(), 0);
        rt.windows.insert(
            id,
            LiveWindow {
                handle,
                root,
                bounds,
                last_valid_bounds: None,
                bounds_saved_on_close: false,
                fitted: None,
            },
        );
    });
    retitle_windows_later(cx);
}

/// The "Window N" number the OS title of `window` carries: Some while more than one window is
/// open (the number the Move-to-window menu shows), else None.
pub fn window_title_number(window: &Window, cx: &App) -> Option<usize> {
    let id = window.window_handle().window_id();
    cx.try_global::<AppRuntime>()?.registry.title_number(id)
}

/// Every terminal window sets its OS title again, after the window count changed (a lone window
/// carries no number, two or more do). Deferred: the caller is inside a window's own update.
fn retitle_windows_later(cx: &mut App) {
    crate::view_window::later(
        |cx| {
            for (_, h, root) in live_roots(cx) {
                let _ = h.update(cx, |_, window, cx| {
                    if let Some(r) = root.upgrade() {
                        r.update(cx, |r, cx| r.sync_os_title(window, cx));
                    }
                });
            }
        },
        cx,
    );
}

pub fn update_window_meta(window: &Window, title: String, tab_count: usize, cx: &mut App) {
    let id = window.window_handle().window_id();
    let bounds = window.bounds();
    if cx.try_global::<AppRuntime>().is_none() {
        return;
    }
    cx.update_global::<AppRuntime, _>(|rt, _| {
        rt.registry.update_summary(id, title, tab_count);
        if let Some(w) = rt.windows.get_mut(&id) {
            w.bounds = bounds;
        }
    });
}

pub fn update_window_bounds(window: &Window, cx: &mut App) {
    let id = window.window_handle().window_id();
    let bounds = window.bounds();
    if cx.try_global::<AppRuntime>().is_none() {
        return;
    }
    cx.update_global::<AppRuntime, _>(|rt, _| {
        if let Some(w) = rt.windows.get_mut(&id) {
            w.bounds = bounds;
        }
    });
}

pub fn note_window_activated(window: &Window, cx: &mut App) {
    let id = window.window_handle().window_id();
    let bounds = window.bounds();
    if cx.try_global::<AppRuntime>().is_none() {
        return;
    }
    let moved = cx.update_global::<AppRuntime, _>(|rt, _| {
        let moved = rt.registry.active() != Some(id);
        rt.registry.set_active(id);
        rt.tray_hidden_windows.remove(&id);
        if rt.visor_window == Some(id) {
            rt.visor_visible = true;
        }
        if let Some(w) = rt.windows.get_mut(&id) {
            w.bounds = bounds;
        }
        moved
    });
    // Views in their own windows follow the terminal window used last (its data, and on Windows
    // its ownership). Deferred: this runs inside that window's own update.
    if moved {
        cx.defer(crate::view_window::follow_active);
    }
}

/// Remove closed windows from the registry (called from `cx.on_window_closed` and `Root` drop).
pub fn prune_closed_windows(cx: &mut App) {
    if cx.try_global::<AppRuntime>().is_none() {
        return;
    }
    let live_ids: std::collections::HashSet<WindowId> =
        cx.windows().into_iter().map(|h| h.window_id()).collect();
    let (gone, sync_resumed, lost_bounds) = cx.update_global::<AppRuntime, _>(|rt, _| {
        let gone: Vec<WindowId> = rt
            .registry
            .ordered_ids()
            .into_iter()
            .filter(|id| !live_ids.contains(id))
            .collect();
        let mut sync_resumed = false;
        let mut lost_bounds = None;
        let prev_active = rt.registry.active();
        let mut removed_entries = Vec::with_capacity(gone.len());
        for id in &gone {
            rt.registry.unregister(*id);
            rt.window_prod_panes.remove(id);
            rt.tray_hidden_windows.remove(id);
            if rt.visor_window == Some(*id) {
                rt.visor_window = None;
                rt.visor_visible = false;
            }
            if let Some(removed) = rt.windows.remove(id) {
                removed_entries.push((*id, removed));
            }
            if record_sync_dialog_window_gone(&mut rt.sync_dialog_windows, &mut rt.sync_auto, *id) {
                sync_resumed = true;
            }
        }
        let remaining = rt.windows.len();
        for (id, removed) in removed_entries {
            let was_active = prev_active == Some(id);
            if let Some(b) = crate::main_bounds::prune_fallback_bounds(
                rt.quit.is_quitting(),
                removed.bounds_saved_on_close,
                was_active,
                remaining,
                removed.last_valid_bounds,
                rt.main_bounds.value,
            ) {
                lost_bounds = Some(FittedRestore::to_save(removed.fitted, b).0);
            }
        }
        let sync_resumed = sync_resumed && rt.manual_apply_in_flight == 0;
        (gone, sync_resumed, lost_bounds)
    });
    if let Some(b) = lost_bounds {
        let _ = save_main_bounds_now_sync(b, cx);
    }
    for id in &gone {
        crate::ui::tooltip::clear_live_group_for_owner(id.as_u64());
    }
    if !gone.is_empty() {
        for id in &gone {
            broadcast_window_closed(*id, cx);
        }
        reconcile_broadcast(None, cx);
        // Any pane that belonged to a closed window is no longer live: scrub Private pane outputs
        // across all rounds and mark active pending/running panes disconnected.
        let live_panes: std::collections::HashSet<PaneId> =
            all_panes_across_windows_with_local(None, cx)
                .into_iter()
                .collect();
        let fleet_changed = cx.update_global::<AppRuntime, _>(|rt, _| {
            let mut missing: Vec<PaneId> = Vec::new();
            for round in rt.fleet_diff.rounds() {
                for entry in &round.panes {
                    if !live_panes.contains(&entry.pane_id) && !missing.contains(&entry.pane_id) {
                        missing.push(entry.pane_id);
                    }
                }
            }
            let mut any = false;
            for pid in missing {
                if rt.fleet_diff.handle_pane_ended(pid, false) {
                    any = true;
                }
            }
            any
        });
        if fleet_changed {
            notify_all_windows_excluding(None, cx);
        }
        if let Some(handle) = target_terminal_window(cx) {
            let _ = handle.update(cx, |view, window, cx| {
                if let Ok(root) = view.downcast::<Root>() {
                    root.update(cx, |r, cx| {
                        r.sync_window_globals(window, cx);
                        r.sync_focus(window, cx);
                    });
                }
            });
        }
    }
    if sync_resumed {
        sync_auto_reconcile(true, cx);
    }
    if !gone.is_empty() {
        retitle_windows_later(cx);
    }
    // A view window that went (closed by the system) or whose terminal windows all went.
    crate::view_window::prune(cx);
}

/// Forward pending file-browser cleanup receivers from a closing non-last window so an app quit
/// still waits for them.
pub fn add_cleanups(cleanups: Vec<futures::channel::oneshot::Receiver<bool>>, cx: &mut App) {
    if cleanups.is_empty() || cx.try_global::<AppRuntime>().is_none() {
        return;
    }
    cx.update_global::<AppRuntime, _>(|rt, _| rt.cleanups.extend(cleanups));
}

/// Open a brand-new OS window running `Root`.
pub fn open_new_window(initial: Vec<Initial>, cx: &mut App) -> Option<WindowHandle<Root>> {
    ensure_runtime(cx);
    let screen = cx.primary_display().map(|d| {
        let s = d.bounds().size;
        (f32::from(s.width), f32::from(s.height))
    });
    // A window of a restored session opens at its own place (J1); see `opening_bounds`.
    let restored_place = match initial.as_slice() {
        [Initial::RestoredWindow(w)] => w.place(),
        _ => None,
    };
    let (window_bounds, display_id, fitted) = opening_bounds(restored_place, screen, cx);
    let custom_titlebar = effective_custom_titlebar(cx);
    let os = crate::ui::titlebar::TitlebarOs::current();
    let opened = cx.open_window(
        WindowOptions {
            window_bounds: Some(window_bounds),
            display_id,
            window_min_size: Some(min_window_size()),
            titlebar: Some(crate::ui::titlebar::titlebar_options(os, custom_titlebar)),
            window_decorations: crate::ui::titlebar::window_decorations(os, custom_titlebar),
            ..Default::default()
        },
        move |window, cx| cx.new(|cx| Root::new(window, cx, initial, custom_titlebar)),
    );
    match opened {
        Ok(h) => {
            if fitted.is_some() {
                cx.update_global::<AppRuntime, _>(|rt, _| {
                    if let Some(w) = rt.windows.get_mut(&h.window_id()) {
                        w.fitted = fitted;
                    }
                });
            }
            let _ = h.update(cx, |_, window, _| window.activate_window());
            Some(h)
        }
        Err(e) => {
            eprintln!("nekoterm: could not open a window: {e}");
            None
        }
    }
}

fn display_rects(cx: &App) -> Vec<crate::view_window::Rect> {
    cx.displays()
        .iter()
        .map(|d| crate::view_window::rect_of(d.bounds()))
        .collect()
}

/// Bounds for a window cascaded from `source`, fitted to the display that hosts it, with that
/// display's id (so gpui does not fall back to the primary display for a secondary one).
fn cascaded_bounds(
    source: Bounds<gpui::Pixels>,
    cx: &App,
) -> (Bounds<gpui::Pixels>, Option<gpui::DisplayId>) {
    let (r, idx) = crate::main_bounds::cascade_bounds(
        crate::view_window::rect_of(source),
        CASCADE_OFFSET,
        &display_rects(cx),
    );
    let display_id = idx.and_then(|i| cx.displays().get(i).map(|d| d.id()));
    (
        Bounds::new(gpui::point(px(r.x), px(r.y)), size(px(r.w), px(r.h))),
        display_id,
    )
}

/// Where a window opens, for every window: a restored window at its own `place` (J1), fitted to
/// the display that hosts it (`main_bounds::resolve_opening_bounds`, as every restored window);
/// a place on no connected display, or none, opens as a new window does: cascaded from the
/// window used last, or the first window where `opening_main_window_bounds` says. Also the
/// fitting record, kept by the window (`LiveWindow::fitted`).
fn opening_bounds(
    place: Option<MainWindowBounds>,
    screen: Option<(f32, f32)>,
    cx: &mut App,
) -> (WindowBounds, Option<gpui::DisplayId>, Option<FittedRestore>) {
    if let Some(r) = place.and_then(|p| fitted_opening(p, cx)) {
        return r;
    }
    if let Some(active) = active_window_handle(cx) {
        let mut bounds = Bounds::centered(None, first_window_size(screen), cx);
        let mut display_id = None;
        if let Ok(b) = active.update(cx, |_, window, _| window.bounds()) {
            (bounds, display_id) = cascaded_bounds(b, cx);
        }
        return (WindowBounds::Windowed(bounds), display_id, None);
    }
    opening_main_window_bounds(screen, cx)
}

/// `place` fitted to the display that hosts it, with the display's id and the fitting record;
/// None when it meets no display.
fn fitted_opening(
    place: MainWindowBounds,
    cx: &App,
) -> Option<(WindowBounds, Option<gpui::DisplayId>, Option<FittedRestore>)> {
    let displays = cx.displays();
    let o = crate::main_bounds::resolve_opening_bounds(Some(place), &display_rects(cx))?;
    Some((
        o.bounds.to_gpui(),
        o.display.and_then(|i| displays.get(i).map(|d| d.id())),
        FittedRestore::of(&o),
    ))
}

/// The first window's bounds: where the first window of the session being restored was
/// (`AppRuntime::startup_place`, J1), else the app-wide `ui.main_window_bounds`, which means
/// only "where a brand-new first window opens"; each fitted to a display, and the next one
/// tried when it meets none; else centered.
fn opening_main_window_bounds(
    screen: Option<(f32, f32)>,
    cx: &mut App,
) -> (WindowBounds, Option<gpui::DisplayId>, Option<FittedRestore>) {
    let (session, stored) = if cx.try_global::<AppRuntime>().is_some() {
        cx.update_global::<AppRuntime, _>(|rt, _| (rt.startup_place.take(), rt.main_bounds.value))
    } else {
        (None, None)
    };
    if let Some(r) = session
        .and_then(|p| fitted_opening(p, cx))
        .or_else(|| stored.and_then(|p| fitted_opening(p, cx)))
    {
        return r;
    }
    (
        WindowBounds::Windowed(Bounds::centered(None, first_window_size(screen), cx)),
        None,
        None,
    )
}

fn can_persist_main_bounds(cx: &App) -> bool {
    if app::is_temporary(cx) {
        return false;
    }
    !matches!(
        cx.try_global::<AppRuntime>().map(|rt| &rt.store_phase),
        Some(StorePhase::Ready {
            temporary: true,
            ..
        })
    )
}

fn parse_main_bounds(settings: &AppSettings) -> Option<MainWindowBounds> {
    settings
        .extra
        .get(crate::main_bounds::KEY)
        .and_then(|v| v.as_str())
        .and_then(MainWindowBounds::parse)
}

/// Cache the most recent settled, non-minimized/non-fullscreen bounds on `LiveWindow` so an
/// external close or minimize-before-close still remembers where the window was.
pub(crate) fn cache_live_main_bounds(id: WindowId, bounds: MainWindowBounds, cx: &mut App) {
    if cx.try_global::<AppRuntime>().is_none() {
        return;
    }
    cx.update_global::<AppRuntime, _>(|rt, _| {
        if let Some(w) = rt.windows.get_mut(&id) {
            w.last_valid_bounds = Some(bounds);
            w.fitted = FittedRestore::after_capture(w.fitted, bounds);
        }
    });
}

/// Record a settled, debounced terminal window bounds change and schedule the single-writer pump.
pub(crate) fn save_main_bounds_debounced(id: WindowId, bounds: MainWindowBounds, cx: &mut App) {
    if !can_persist_main_bounds(cx) || cx.try_global::<AppRuntime>().is_none() {
        return;
    }
    let bounds = unfit_for_save(id, bounds, cx);
    let changed = cx.update_global::<AppRuntime, _>(|rt, _| rt.main_bounds.record_change(bounds));
    if changed {
        pump_main_bounds(cx);
    }
}

/// Immediately persist a closing terminal window's bounds synchronously (when it is the active or
/// last remaining terminal window) and mark it saved so `prune_closed_windows` never reverts it.
pub(crate) fn save_window_main_bounds_now(window: &Window, settled: bool, cx: &mut App) {
    if !can_persist_main_bounds(cx) {
        return;
    }
    let id = window.window_handle().window_id();
    let live = crate::main_bounds::capture_window(window);
    let (cached, has_saved, should_persist) =
        cx.try_global::<AppRuntime>()
            .map_or((None, false, false), |rt| {
                let is_active_or_last = rt.windows.len() <= 1 || rt.registry.active() == Some(id);
                (
                    rt.windows.get(&id).and_then(|w| w.last_valid_bounds),
                    rt.main_bounds.value.is_some(),
                    is_active_or_last,
                )
            });
    let candidate = if settled || !has_saved {
        live.or(cached)
    } else {
        cached
    };
    if cx.try_global::<AppRuntime>().is_some() {
        cx.update_global::<AppRuntime, _>(|rt, _| {
            if let Some(w) = rt.windows.get_mut(&id) {
                w.bounds_saved_on_close = true;
                if let Some(b) = candidate {
                    w.last_valid_bounds = Some(b);
                }
            }
        });
    }
    if should_persist && let Some(bounds) = candidate {
        let bounds = unfit_for_save(id, bounds, cx);
        let _ = save_main_bounds_now_sync(bounds, cx);
    }
}

/// Immediately persist the active (or last remaining) terminal window's bounds synchronously on app
/// quit and mark all open windows as saved so teardown pruning cannot overwrite them.
pub fn save_all_main_bounds_now(cx: &mut App) -> Result<(), String> {
    if !can_persist_main_bounds(cx) {
        return Ok(());
    }
    let Some((id, handle, cached, has_saved)) = cx.try_global::<AppRuntime>().and_then(|rt| {
        let id = rt
            .registry
            .active()
            .or_else(|| rt.registry.ordered_ids().last().copied())?;
        let w = rt.windows.get(&id)?;
        Some((
            id,
            w.handle,
            w.last_valid_bounds,
            rt.main_bounds.value.is_some(),
        ))
    }) else {
        return Ok(());
    };
    if cx.try_global::<AppRuntime>().is_some() {
        cx.update_global::<AppRuntime, _>(|rt, _| {
            for w in rt.windows.values_mut() {
                w.bounds_saved_on_close = true;
            }
        });
    }
    let live_info = handle
        .update(cx, |view, window, cx| {
            let settled = view
                .downcast::<Root>()
                .ok()
                .is_some_and(|r| r.read(cx).bounds_settled());
            (settled, crate::main_bounds::capture_window(window))
        })
        .ok();
    let candidate = match live_info {
        Some((settled, live)) if settled || !has_saved => live.or(cached),
        Some(_) => cached,
        None => cached.or_else(|| {
            cx.try_global::<AppRuntime>()
                .and_then(|rt| rt.windows.get(&id).and_then(|w| w.last_valid_bounds))
        }),
    };
    if let Some(bounds) = candidate {
        let bounds = unfit_for_save(id, bounds, cx);
        return save_main_bounds_now_sync(bounds, cx);
    }
    Ok(())
}

/// What to write for window `id` at `captured`: the stored rectangle while the window opened at
/// a stored place that did not fit its display still has the fitted one (`LiveWindow::fitted`,
/// the record the session save uses too); the record is dropped once the window changes.
fn unfit_for_save(id: WindowId, captured: MainWindowBounds, cx: &mut App) -> MainWindowBounds {
    cx.update_global::<AppRuntime, _>(|rt, _| {
        let Some(w) = rt.windows.get_mut(&id) else {
            return captured;
        };
        w.fitted = FittedRestore::after_capture(w.fitted, captured);
        FittedRestore::to_save(w.fitted, captured).0
    })
}

/// Write `bounds` (already unfitted by the caller: `unfit_for_save`) as the app-wide key now.
fn save_main_bounds_now_sync(bounds: MainWindowBounds, cx: &mut App) -> Result<(), String> {
    if !can_persist_main_bounds(cx) || cx.try_global::<AppRuntime>().is_none() {
        return Ok(());
    }
    let Some(svc) = app::services(cx) else {
        return Ok(());
    };
    let (already_saved, commit_seq, read_gen) = cx.update_global::<AppRuntime, _>(|rt, _| {
        let clean_match =
            rt.main_bounds.value == Some(bounds) && !rt.main_bounds.is_dirty_or_writing();
        (clean_match, rt.main_bounds_commit_seq.clone(), rt.read_gen)
    });
    if already_saved {
        return Ok(());
    }
    let seq = cx.update_global::<AppRuntime, _>(|rt, _| rt.main_bounds.begin_sync_write(bounds));
    let text = bounds.to_text();
    let res = crate::main_bounds::commit_if_newer(&commit_seq, seq, || {
        svc.store()
            .update_settings(|st| {
                st.extra
                    .insert(crate::main_bounds::KEY.to_string(), text.clone().into());
            })
            .map(|_| ())
    });
    let described = res.as_ref().err().map(crate::app::describe_store_error);
    if let Some(why) = &described {
        eprintln!(
            "nekoterm: could not save {}: {}",
            crate::main_bounds::KEY,
            why
        );
    }
    cx.update_global::<AppRuntime, _>(|rt, _| {
        rt.main_bounds.finish_sync_write(seq, res.is_ok(), read_gen);
    });
    described.map_or(Ok(()), Err)
}

fn pump_main_bounds(cx: &mut App) {
    if !can_persist_main_bounds(cx) || cx.try_global::<AppRuntime>().is_none() {
        return;
    }
    let Some(svc) = app::services(cx) else {
        return;
    };
    let Some((value, write_seq, commit_seq)) = cx.update_global::<AppRuntime, _>(|rt, _| {
        let (value, seq) = rt.main_bounds.start_write()?;
        Some((value, seq, rt.main_bounds_commit_seq.clone()))
    }) else {
        return;
    };
    let text = value.to_text();
    let write = cx.background_executor().spawn(async move {
        crate::main_bounds::commit_if_newer(&commit_seq, write_seq, || {
            svc.store()
                .update_settings(|st| {
                    st.extra
                        .insert(crate::main_bounds::KEY.to_string(), text.clone().into());
                })
                .map(|_| ())
        })
        .map(|_| ())
        .map_err(|e| crate::app::describe_store_error(&e))
    });
    cx.spawn(async move |cx| {
        let res = write.await;
        let _ = cx.update(|cx| {
            let read_gen = current_read_gen(cx);
            let outcome = cx.update_global::<AppRuntime, _>(|rt, _| {
                rt.main_bounds.write_done(res.is_ok(), write_seq, read_gen)
            });
            match outcome {
                crate::main_bounds::WriteOutcome::Succeeded
                | crate::main_bounds::WriteOutcome::Superseded => pump_main_bounds(cx),
                crate::main_bounds::WriteOutcome::RetryableFailure => {
                    if let Err(why) = res {
                        eprintln!(
                            "nekoterm: could not save {}: {why}",
                            crate::main_bounds::KEY
                        );
                    }
                    cx.spawn(async move |cx| {
                        cx.background_executor().timer(Duration::from_secs(2)).await;
                        let _ = cx.update(pump_main_bounds);
                    })
                    .detach();
                }
                crate::main_bounds::WriteOutcome::BackedOff => {
                    if let Err(why) = res {
                        eprintln!(
                            "nekoterm: could not save {}: {why}",
                            crate::main_bounds::KEY
                        );
                    }
                }
            }
        });
    })
    .detach();
}

// ---------------------------------------------------------------- the panel (app-wide)

/// The panel layout and what the panel remembers with it: one value for the whole app
/// ([`crate::left_panel::AppPanel`], the owner's decision 1), kept here with its one writer.
/// `commit_seq` orders the writes (the quit's write is never overwritten by an older one still
/// in flight).
#[derive(Default)]
struct PanelGlobal {
    hub: crate::left_panel::PanelHub,
    commit_seq: Arc<std::sync::Mutex<u64>>,
}

impl Global for PanelGlobal {}

fn with_panel<R>(cx: &mut App, f: impl FnOnce(&mut PanelGlobal) -> R) -> R {
    if cx.try_global::<PanelGlobal>().is_none() {
        cx.set_global(PanelGlobal::default());
    }
    cx.update_global::<PanelGlobal, _>(|g, _| f(g))
}

/// The app's panel value and its version (None before the settings were read).
pub(crate) fn panel(cx: &App) -> Option<(crate::left_panel::AppPanel, u64)> {
    cx.try_global::<PanelGlobal>().and_then(|g| g.hub.value())
}

/// A terminal window read the settings (`read_gen`: the generation the read started at; None:
/// the settings the app holds, as a new window reads them): the layout and memory in them are
/// taken when the hub takes the read ([`crate::left_panel::PanelHub::on_read`]); every window
/// then follows the value. A write that waits (one that failed before) is tried again.
pub(crate) fn panel_on_read(
    stored: crate::left_panel::Docking,
    memory: Option<crate::left_panel::PanelMemory>,
    read_gen: Option<u64>,
    cx: &mut App,
) {
    let changed = with_panel(cx, |g| g.hub.on_read(stored, memory, read_gen));
    if changed {
        panel_follow_later(cx);
    }
    pump_panel(cx);
}

/// A terminal window changed its copy of the panel from `before` to `after`, and asks for the
/// sides' widths in `widths` to be saved with it: the change is applied to the app's value part
/// by part (never the window's whole copy), which is saved; every other window follows it
/// (deferred: this runs inside a window's update). Refused before the first read (a window does
/// not send one then: `Root::panel_or_later`).
pub(crate) fn panel_change(
    before: crate::left_panel::AppPanel,
    after: crate::left_panel::AppPanel,
    widths: [Option<f32>; 2],
    cx: &mut App,
) -> bool {
    let changed = with_panel(cx, |g| g.hub.change(before, after, widths));
    if changed {
        panel_follow_later(cx);
    }
    pump_panel(cx);
    changed
}

/// An operation on the app's panel value (`f` applied to what it holds, never a window's copy):
/// saved, and every window follows.
pub(crate) fn panel_update(
    f: impl FnOnce(crate::left_panel::AppPanel) -> crate::left_panel::AppPanel,
    cx: &mut App,
) {
    let Some((cur, _)) = panel(cx) else {
        return;
    };
    panel_change(cur, f(cur), [None, None], cx);
}

/// Write the panel value again although it did not change (a layout read in an old form).
pub(crate) fn panel_write_again(cx: &mut App) {
    with_panel(cx, |g| g.hub.write_again());
    pump_panel(cx);
}

/// Every terminal window whose copy is of another version follows the app's value.
fn panel_follow_later(cx: &mut App) {
    crate::view_window::later(
        |cx| {
            if is_quitting(cx) {
                return;
            }
            for (_, h, root) in live_roots(cx) {
                let _ = h.update(cx, |_, window, cx| {
                    if let Some(r) = root.upgrade() {
                        r.update(cx, |r, cx| r.panel_follow(window, cx));
                    }
                });
            }
        },
        cx,
    );
}

/// Ask for a settings reload after a write of ours landed: its generation, the first one whose
/// read carries the write (a read asked for after the write cannot predate it). Without the
/// runtime (tests of one view), the next generation.
pub(crate) fn reload_after_write(cx: &mut App) -> u64 {
    if cx.try_global::<AppRuntime>().is_some()
        && app::services(cx).is_some()
        && let Some(g) = reload_all(false, None, cx)
    {
        return g;
    }
    current_read_gen(cx) + 1
}

/// The panel the settings `st` hold (the views in windows: `floats`), read as the hub reads it
/// over `disk` (a memory that is not there or does not read is derived as at a load).
fn held_panel(
    st: &nekoterm_store::settings::AppSettings,
    disk: crate::left_panel::AppPanel,
    floats: crate::left_panel::Floats,
) -> crate::left_panel::AppPanel {
    use crate::left_panel::{Docking, PanelMemory, keys};
    let s = |k: &str| st.extra.get(k).and_then(|v| v.as_str()).map(str::to_string);
    let f = |k: &str| st.extra.get(k).and_then(|v| v.as_f64());
    let stored = Docking::from_settings_using(s, f, |_| floats);
    let memory = s(keys::MEMORY)
        .as_deref()
        .and_then(|w| PanelMemory::parse(w, stored.sides));
    disk.read(stored, memory)
}

/// Do panel write `w` in one settings update, if no newer write was committed (`commit_seq`):
/// what the settings hold is read in the update and only the parts `w` changes are applied to
/// it ([`crate::left_panel::PanelWrite::onto`]: a part an import changed meanwhile stays). Then
/// every panel key (the views in windows left out of the sides, as their own list says), the
/// memory, the retired keys' removal and the widths are written.
fn write_panel(
    svc: &Services,
    commit_seq: &std::sync::Mutex<u64>,
    w: crate::left_panel::PanelWrite,
    floats: crate::left_panel::Floats,
) -> Result<(), String> {
    use crate::left_panel::keys;
    let width_keys = [app::ui_keys::SIDEBAR_WIDTH, keys::RIGHT_WIDTH];
    crate::main_bounds::commit_if_newer(commit_seq, w.seq, || {
        svc.store()
            .update_settings(|st| {
                let next = w.onto(held_panel(st, w.disk, floats));
                let mut kept = next.layout;
                kept.floats = floats;
                for (k, v) in kept.to_settings() {
                    match v {
                        Some(v) => {
                            st.extra.insert(k.to_string(), v);
                        }
                        None => {
                            st.extra.remove(k);
                        }
                    }
                }
                let memory = next.memory.to_setting(floats.strip(next.layout.sides));
                st.extra.insert(keys::MEMORY.to_string(), memory.into());
                for k in crate::left_panel::keys_retired() {
                    st.extra.remove(k);
                }
                for (k, w) in width_keys.into_iter().zip(w.widths) {
                    if let Some(w) = w {
                        st.extra.insert(k.to_string(), serde_json::json!(w));
                    }
                }
            })
            .map(|_| ())
    })
    .map(|_| ())
    .map_err(|e| app::describe_store_error(&e))
}

/// The panel's one writer: one write at a time, of the latest value. A write that fails asks for
/// one retry ([`crate::left_panel::PanelWriteDone::retry_in`]: 2 s, then 30 s once the user was
/// told, at `PANEL_WRITE_TRIES` failures in a row); changes made until it is due wait with the
/// rest and start no write. Nothing starts once the app quits (`flush_panel_now` writes then).
fn pump_panel(cx: &mut App) {
    if is_quitting(cx) {
        return;
    }
    let Some(svc) = app::services(cx) else {
        return;
    };
    let Some((w, commit_seq)) =
        with_panel(cx, |g| Some((g.hub.start_write()?, g.commit_seq.clone())))
    else {
        return;
    };
    let floats = crate::view_window::floats(cx);
    let write = cx
        .background_executor()
        .spawn(async move { write_panel(&svc, &commit_seq, w, floats) });
    cx.spawn(async move |cx| {
        let res = write.await;
        let _ = cx.update(|cx| {
            let fresh = if res.is_ok() {
                reload_after_write(cx)
            } else {
                0
            };
            let done = with_panel(cx, |g| g.hub.write_done(&w, res.is_ok(), fresh));
            if let Err(why) = &res {
                eprintln!("nekoterm: could not save the panel layout: {why}");
                if done.tell {
                    toast_active(
                        ToastLevel::Warning,
                        format!(
                            "The panel layout could not be saved: {why} It is tried again, and kept until it is saved."
                        ),
                        cx,
                    );
                }
            }
            if let Some(wait) = done.retry_in {
                cx.spawn(async move |cx| {
                    cx.background_executor().timer(wait).await;
                    let _ = cx.update(|cx| {
                        with_panel(cx, |g| g.hub.retry_due());
                        pump_panel(cx);
                    });
                })
                .detach();
            } else {
                pump_panel(cx);
            }
        });
    })
    .detach();
}

/// At quit: write the panel value now if anything waits or is in flight (numbered after every
/// write started, so an older one still in flight cannot land over it). This write runs on the
/// UI thread, the one exception to "nothing blocks the UI thread on SQLite" with the main
/// window's bounds (`save_all_main_bounds_now`): the app is quitting and must not exit first.
fn flush_panel_now(cx: &mut App) -> Result<(), String> {
    let Some(svc) = app::services(cx) else {
        return Ok(());
    };
    let Some((w, commit_seq)) =
        with_panel(cx, |g| Some((g.hub.take_for_quit()?, g.commit_seq.clone())))
    else {
        return Ok(());
    };
    let floats = crate::view_window::floats(cx);
    let ok = write_panel(&svc, &commit_seq, w, floats);
    if let Err(why) = &ok {
        eprintln!("nekoterm: could not save the panel layout at quit: {why}");
    }
    with_panel(cx, |g| g.hub.write_done(&w, ok.is_ok(), 0));
    ok
}

/// Deliver a single-instance / deep-link handoff: toggles the visor when `req.toggle_visor` is
/// set, opens a new window when `req.new_window` is set, otherwise routes to the active (or first)
/// open window.
pub fn handle_handoff(req: crate::single_instance::Request, cx: &mut App) {
    if req.toggle_visor {
        let _ = toggle_visor(cx);
        return;
    }
    if req.new_window {
        let initial = crate::root::initial_from_handoff(req);
        open_new_window(initial, cx);
        return;
    }
    if let Some(handle) = target_terminal_window(cx) {
        unhide_if_tray_hidden(handle, cx);
        let _ = handle.update(cx, |view, window, cx| {
            if let Ok(root) = view.downcast::<Root>() {
                root.update(cx, |r, cx| r.on_handoff(req, window, cx));
            }
        });
    } else {
        let initial = crate::root::initial_from_handoff(req);
        open_new_window(initial, cx);
    }
}

/// Find another open NekoTerm window whose global bounds contain `global_pt`.
pub fn window_at_global_point(
    global_pt: gpui::Point<gpui::Pixels>,
    excluding: WindowId,
    cx: &App,
) -> Option<WindowId> {
    let rt = cx.try_global::<AppRuntime>()?;
    // Check in reverse order (most recently registered/activated on top first).
    let active = rt.registry.active();
    if let Some(id) = active
        && id != excluding
        && let Some(w) = rt.windows.get(&id)
        && w.bounds.contains(&global_pt)
    {
        return Some(id);
    }
    rt.registry.ordered_ids().into_iter().rev().find(|id| {
        *id != excluding
            && rt
                .windows
                .get(id)
                .is_some_and(|w| w.bounds.contains(&global_pt))
    })
}

/// Show a toast on the active (or first) window.
pub fn toast_active(level: ToastLevel, text: String, cx: &mut App) {
    if let Some(handle) = target_terminal_window(cx) {
        let _ = handle.update(cx, |view, _, cx| {
            if let Ok(root) = view.downcast::<Root>() {
                root.update(cx, |r, cx| r.toast_public(level, text, cx));
            }
        });
    }
}

pub fn toast_active_with_action(level: ToastLevel, text: String, action: String, cx: &mut App) {
    if let Some(handle) = target_terminal_window(cx) {
        let _ = handle.update(cx, |view, _, cx| {
            if let Ok(root) = view.downcast::<Root>() {
                root.update(cx, |r, cx| {
                    r.toast_with_action_public(level, text, action, cx)
                });
            }
        });
    }
}

// ---------------------------------------------------------------- store & global lifecycle

pub fn start_store_open(cx: &mut App) {
    ensure_runtime(cx);
    let open_gen = cx.update_global::<AppRuntime, _>(|rt, _| {
        if matches!(rt.store_phase, StorePhase::Ready { .. }) {
            return None;
        }
        rt.store_open_gen = rt.store_open_gen.wrapping_add(1);
        rt.store_open_task = None;
        rt.store_phase = StorePhase::Opening;
        Some(rt.store_open_gen)
    });
    let Some(open_gen) = open_gen else {
        return;
    };
    let mut rx = match take_prefetched_store() {
        Some(rx) => rx,
        None => match crate::root::spawn_store_open_public() {
            Ok(rx) => rx,
            Err(e) => {
                on_store_opened_with_temp(
                    Err(OpenFailure {
                        path: PathBuf::new(),
                        message: format!("could not start the storage thread: {e}"),
                        newer_version: false,
                    }),
                    false,
                    open_gen,
                    cx,
                );
                return;
            }
        },
    };
    match rx.try_recv() {
        Ok(Some(r)) => {
            on_store_opened_with_temp(r, false, open_gen, cx);
            return;
        }
        Ok(None) => {}
        Err(_) => {
            on_store_opened_with_temp(
                Err(OpenFailure {
                    path: PathBuf::new(),
                    message: "the storage thread stopped".into(),
                    newer_version: false,
                }),
                false,
                open_gen,
                cx,
            );
            return;
        }
    }
    let task = cx.spawn(async move |cx| {
        let r = rx.await.unwrap_or_else(|_| {
            Err(OpenFailure {
                path: PathBuf::new(),
                message: "the storage thread stopped".into(),
                newer_version: false,
            })
        });
        let _ = cx.update(|cx| on_store_opened_with_temp(r, false, open_gen, cx));
    });
    cx.update_global::<AppRuntime, _>(|rt, _| {
        if rt.store_open_gen == open_gen {
            rt.store_open_task = Some(task);
        }
    });
}

pub fn activate_temporary_profile(cx: &mut App) -> Result<(), String> {
    ensure_runtime(cx);
    let o = open_temporary()?;
    let open_gen = cx.update_global::<AppRuntime, _>(|rt, _| {
        rt.store_open_gen = rt.store_open_gen.wrapping_add(1);
        rt.store_open_task = None;
        rt.store_open_gen
    });
    on_store_opened_with_temp(Ok(o), true, open_gen, cx);
    Ok(())
}

#[cfg(all(test, not(windows)))]
pub fn on_store_opened(r: Result<Opened, OpenFailure>, cx: &mut App) {
    ensure_runtime(cx);
    let open_gen = cx.global::<AppRuntime>().store_open_gen;
    on_store_opened_with_temp(r, false, open_gen, cx);
}

fn on_store_opened_with_temp(
    r: Result<Opened, OpenFailure>,
    temporary: bool,
    expected_gen: u64,
    cx: &mut App,
) {
    crate::stats::trace("store-opened");
    ensure_runtime(cx);
    let accept = cx.update_global::<AppRuntime, _>(|rt, _| {
        let ok = expected_gen == rt.store_open_gen
            && !matches!(rt.store_phase, StorePhase::Ready { .. });
        if ok {
            rt.store_open_task = None;
        }
        ok
    });
    if !accept {
        return;
    }
    if temporary {
        cx.set_global(TemporaryProfile);
    }
    match r {
        Err(f) => {
            eprintln!(
                "nekoterm: storage unavailable: {} ({})",
                f.message,
                f.path.display()
            );
            cx.update_global::<AppRuntime, _>(|rt, _| {
                rt.store_phase = StorePhase::Failed(f.clone());
            });
            for (_, handle, _) in live_windows(cx) {
                let _ = handle.update(cx, |view, window, cx| {
                    if let Ok(root) = view.downcast::<Root>() {
                        root.update(cx, |r, cx| r.on_runtime_store_failed(f.clone(), window, cx));
                    }
                });
            }
        }
        Ok(o) => {
            let services = Services::new(o.store.clone())
                .with_trust_key(o.trust_key.clone())
                .with_sftp_resume_key(if temporary { None } else { o.sftp_resume_key });
            let mcp_auth_resolver = build_mcp_http_auth_resolver(services.clone());
            cx.set_global(services);

            // Subscribe ONCE on the shared Store for settings, profiles, and vault lock.
            let (tx, mut rx) = futures::channel::mpsc::unbounded::<Vec<String>>();
            o.store.subscribe_settings(move |c| {
                let _ = tx.unbounded_send(c.keys.clone());
            });
            let settings_task = cx.spawn(async move |cx| {
                while let Some(keys) = rx.next().await {
                    while rx.try_recv().is_ok() {}
                    let _ = keys;
                    let ok = cx.update(|cx| reload_all(true, None, cx));
                    if ok.is_err() {
                        break;
                    }
                }
            });

            let (ptx, mut prx) = futures::channel::mpsc::unbounded::<ProfileChange>();
            o.store.subscribe_profiles(move |c| {
                let _ = ptx.unbounded_send(c.clone());
            });
            let profiles_task = cx.spawn(async move |cx| {
                while let Some(change) = prx.next().await {
                    let ok = cx.update(|cx| reload_all(false, Some(change), cx));
                    if ok.is_err() {
                        break;
                    }
                }
            });

            let (ltx, mut lrx) = futures::channel::mpsc::unbounded::<bool>();
            let store_for_lock = o.store.clone();
            let lock_task = cx.spawn(async move |cx| {
                let arm = |store: &Store| {
                    let token = store.lock_token();
                    let (tx, t2) = (ltx.clone(), token.clone());
                    store.watch_lock(&token, move || {
                        let _ = tx.unbounded_send(t2.lost_to_another_handle());
                    })
                };
                let mut _watch = arm(&store_for_lock);
                while let Some(changed) = lrx.next().await {
                    while lrx.try_recv().is_ok() {}
                    _watch = arm(&store_for_lock);
                    let ok = cx.update(|cx| broadcast_vault_locked_by_store(changed, cx));
                    if ok.is_err() {
                        break;
                    }
                }
            });

            let (etx, mut erx) = futures::channel::mpsc::unbounded::<nekoterm_store::StoreEvent>();
            let _events_sub = o.store.subscribe_events(move |ev| {
                let _ = etx.unbounded_send(ev.clone());
            });
            let events_task = cx.spawn(async move |cx| {
                let _keep_sub = _events_sub;
                while let Some(ev) = erx.next().await {
                    if crate::sync_auto::store_event_triggers_sync(&ev) {
                        let ok = cx.update(on_local_store_changed_for_sync);
                        if ok.is_err() {
                            break;
                        }
                    }
                }
            });

            let settings = Arc::new(o.settings);
            let themes = Arc::new(o.themes);
            let profiles = Arc::new(o.profiles);
            let keymap = Keymap::from_overrides(&settings.keybindings);
            let cid = crate::appearance::chrome_theme_id(&settings);
            let palette = effective_palette(
                crate::appearance::find_theme(&themes, &cid),
                &settings,
                nekoterm_core::platform::high_contrast(),
            );

            cx.set_global(SettingsGlobal(settings.clone()));
            cx.set_global(ThemesGlobal(themes.clone()));
            cx.set_global(ProfilesGlobal(profiles.clone()));
            cx.set_global(KeymapGlobal(keymap.clone()));
            cx.set_global(palette);

            let update_ctl = cx.update_global::<AppRuntime, _>(|rt, _| {
                rt.mcp_clients
                    .set_http_auth_resolver(Some(mcp_auth_resolver));
                rt.store_phase = StorePhase::Ready {
                    profile_existed: o.profile_existed,
                    temporary,
                };
                rt.settings = settings.clone();
                rt.themes = themes.clone();
                rt.profiles = profiles.clone();
                rt.layouts = o.layouts;
                rt.keymap = keymap.clone();
                rt.palette = palette;
                rt.pending_restore = Some(o.restore);
                if !temporary {
                    rt.main_bounds.on_read(parse_main_bounds(&settings), None);
                }
                rt.store_watcher_tasks = vec![settings_task, profiles_task, lock_task, events_task];
                rt.update.clone()
            });

            if let Some(u) = update_ctl {
                u.update(cx, |u, cx| u.apply_settings(&settings, cx));
            }
            schedule_auto_lock(cx);
            sync_auto_reconcile(true, cx);
            pump_main_bounds(cx);
            crate::mcp_bridge::sync_from_runtime(cx);
            reconcile_mcp_clients(cx);

            for (_, handle, _) in live_windows(cx) {
                let _ = handle.update(cx, |view, window, cx| {
                    if let Ok(root) = view.downcast::<Root>() {
                        root.update(cx, |r, cx| r.on_runtime_store_ready(window, cx));
                    }
                });
            }
        }
    }
}

/// Whether settings reloads are working. A reload that failed is retried once; one that fails
/// twice is warned about once, until a read works again (the windows keep the copy they have).
/// Results are tagged with their read generation: one that started before the last good read
/// says nothing about now.
#[derive(Default)]
pub(crate) struct ReloadHealth {
    warned: bool,
    last_ok_gen: u64,
}

impl ReloadHealth {
    /// The read of generation `generation` worked: the next outage is news again.
    fn succeeded(&mut self, generation: u64) {
        self.last_ok_gen = self.last_ok_gen.max(generation);
        self.warned = false;
    }

    /// The read of generation `generation` failed on both tries. `true`: warn now (the first of
    /// this outage, and not older than a read that worked). Nothing is recorded until the
    /// warning was really shown ([`ReloadHealth::warned`]).
    fn should_warn(&self, generation: u64) -> bool {
        !self.warned && generation > self.last_ok_gen
    }

    /// The warning was shown.
    fn warned(&mut self) {
        self.warned = true;
    }
}

/// `read`, and once more after `pause` if it failed. Every failure goes to `log`. The second
/// answer, good or not, is the result.
fn read_with_one_retry<T>(
    mut read: impl FnMut() -> Result<T, String>,
    mut pause: impl FnMut(),
    mut log: impl FnMut(&str),
) -> Result<T, String> {
    match read() {
        Ok(v) => Ok(v),
        Err(e) => {
            log(&e);
            pause();
            read().inspect_err(|e| log(e))
        }
    }
}

/// Reload settings, themes, and profiles once off-thread, then apply to `AppRuntime` and every
/// live window. Returns the reload's generation (`None` without a store): a reload with this
/// generation or a later one is read after this call.
pub fn reload_all(full: bool, profile_change: Option<ProfileChange>, cx: &mut App) -> Option<u64> {
    let svc = app::services(cx)?;
    let generation = cx.update_global::<AppRuntime, _>(|rt, _| {
        rt.read_gen += 1;
        rt.read_gen
    });
    cx.spawn(async move |cx| {
        let res = cx
            .background_spawn(async move {
                let st = svc.store().clone();
                let read = read_with_one_retry(
                    || {
                        let settings = st
                            .settings()
                            .map_err(|e| format!("the settings could not be read: {e}"))?;
                        let themes = st
                            .list_themes()
                            .map_err(|e| format!("the themes could not be read: {e}"))?;
                        Ok((settings, themes))
                    },
                    || std::thread::sleep(Duration::from_millis(250)),
                    |e| eprintln!("nekoterm: settings reload failed: {e}"),
                );
                read.map(|(settings, themes)| {
                    let profiles = match st.list_profiles() {
                        Ok(p) => Some(p),
                        Err(e) => {
                            crate::profile_events::log_read_failure(&e);
                            None
                        }
                    };
                    (settings, themes, profiles)
                })
            })
            .await;
        let (settings, themes, profiles) = match res {
            Ok(r) => {
                let _ = cx.update(|cx| {
                    cx.update_global::<AppRuntime, _>(|rt, _| rt.reload_health.succeeded(generation))
                });
                r
            }
            Err(_) => {
                // The windows keep the copy they have; say so once instead of staying silent.
                let _ = cx.update(|cx| {
                    let warn = cx.global::<AppRuntime>().reload_health.should_warn(generation);
                    // Only a warning that could be shown counts as given (no window: try again).
                    if warn && target_terminal_window(cx).is_some() {
                        toast_active(
                            ToastLevel::Warning,
                            "Settings could not be read from the store, even after a retry. Windows keep the settings they already have; changes made elsewhere may not show until a read works.".into(),
                            cx,
                        );
                        cx.update_global::<AppRuntime, _>(|rt, _| rt.reload_health.warned());
                    }
                });
                return;
            }
        };
        let _ = cx.update(|cx| {
            apply_reloaded(
                full,
                profile_change,
                generation,
                settings,
                themes,
                profiles,
                cx,
            );
        });
    })
    .detach();
    Some(generation)
}

fn apply_reloaded(
    full: bool,
    profile_change: Option<ProfileChange>,
    generation: u64,
    mut settings: AppSettings,
    themes: Vec<StoreTheme>,
    profiles: Option<Vec<Profile>>,
    cx: &mut App,
) {
    let kill_pending = cx
        .try_global::<AppRuntime>()
        .is_some_and(|rt| rt.mcp_bridge.should_suppress_reloaded_mode(generation));
    crate::mcp_bridge::apply_kill_guard_to_reloaded(&mut settings, kill_pending);
    let settings = Arc::new(settings);
    let themes = Arc::new(themes);
    let temporary = app::is_temporary(cx);

    let (
        accepted,
        changed,
        keymap,
        palette,
        profiles_arc,
        update_ctl,
        sync_path_changed,
        sync_toggle_changed,
        tray_turned_off,
    ) = cx.update_global::<AppRuntime, _>(|rt, _| {
        if !crate::profile_events::accept_read(&mut rt.applied_gen, generation) {
            return (
                false,
                false,
                rt.keymap.clone(),
                rt.palette,
                rt.profiles.clone(),
                rt.update.clone(),
                false,
                false,
                false,
            );
        }
        let profiles_arc = profiles
            .map(Arc::new)
            .unwrap_or_else(|| rt.profiles.clone());
        let changed = full || *settings != *rt.settings || *themes != *rt.themes;
        let mut sync_path_changed = false;
        let mut sync_toggle_changed = false;
        if changed {
            sync_path_changed = crate::sync_ui::sync_path_of(&settings)
                != crate::sync_ui::sync_path_of(&rt.settings);
            sync_toggle_changed = crate::sync_ui::sync_auto_sync_of(&settings)
                != crate::sync_ui::sync_auto_sync_of(&rt.settings);
            if settings.keybindings != rt.settings.keybindings
                || rt.keymap.overrides() != settings.keybindings
            {
                rt.keymap = Keymap::from_overrides(&settings.keybindings);
            }
            let cid = crate::appearance::chrome_theme_id(&settings);
            rt.palette = effective_palette(
                crate::appearance::find_theme(&themes, &cid),
                &settings,
                nekoterm_core::platform::high_contrast(),
            );
            rt.settings = settings.clone();
            rt.themes = themes.clone();
            if !temporary {
                rt.main_bounds
                    .on_read(parse_main_bounds(&settings), Some(generation));
            }
        }
        let tray_turned_off = changed
            && !crate::visor::minimize_to_tray(&settings)
            && !rt.tray_hidden_windows.is_empty();
        rt.profiles = profiles_arc.clone();
        (
            true,
            changed,
            rt.keymap.clone(),
            rt.palette,
            profiles_arc,
            rt.update.clone(),
            sync_path_changed,
            sync_toggle_changed,
            tray_turned_off,
        )
    });

    if accepted {
        cx.set_global(ProfilesGlobal(profiles_arc.clone()));
        if changed {
            cx.set_global(SettingsGlobal(settings.clone()));
            cx.set_global(ThemesGlobal(themes.clone()));
            cx.set_global(KeymapGlobal(keymap));
            // The theme changes here, not how see-through the window is: keep that (the root
            // that owns the globals sets it, `Root::sync_chrome_alpha`), except when high
            // contrast mode is active (which disables translucency).
            let hc = crate::readable::high_contrast_effective(
                &settings,
                nekoterm_core::platform::high_contrast(),
            );
            let mut palette = palette;
            if let Some(cur) = cx.try_global::<Palette>() {
                if !hc {
                    palette.set_see_through(cur.chrome_alpha, cur.ground_alpha);
                }
                palette.focus_visible =
                    cur.focus_visible || hc || crate::readable::always_show_focus_ring(&settings);
            }
            cx.set_global(palette);
            if tray_turned_off {
                restore_tray_hidden_windows(cx);
            }
            if let Some(u) = update_ctl {
                u.update(cx, |u, cx| u.apply_settings(&settings, cx));
            }
            schedule_auto_lock(cx);
            crate::mcp_bridge::sync_from_runtime(cx);
            reconcile_mcp_clients(cx);
            if sync_path_changed
                && cx.try_global::<AppRuntime>().is_some_and(|rt| {
                    rt.sync_auto
                        .should_reset_path_tracking(&crate::sync_ui::sync_path_of(&settings))
                })
            {
                cx.update_global::<AppRuntime, _>(|rt, _| {
                    rt.sync_auto.reset_path_tracking();
                });
                if cx
                    .try_global::<crate::sync_auto::SyncAutoGlobal>()
                    .is_some()
                {
                    cx.update_global::<crate::sync_auto::SyncAutoGlobal, _>(|g, _| {
                        g.reset_for_path_change();
                    });
                }
                sync_auto_reconcile(true, cx);
            } else if sync_toggle_changed {
                cx.update_global::<AppRuntime, _>(|rt, _| {
                    rt.sync_auto.bump_generation();
                });
                sync_auto_reconcile(true, cx);
            }
        }
        if changed || profile_change.is_some() {
            crate::mcp_bridge::on_env_labels_changed(cx);
        }
    }

    for (_, handle, _) in live_windows(cx) {
        let pc = profile_change.clone();
        let _ = handle.update(cx, |view, window, cx| {
            if let Ok(root) = view.downcast::<Root>() {
                root.update(cx, |r, cx| {
                    r.on_global_reloaded(accepted, changed, pc, Some(generation), window, cx);
                });
            }
        });
    }
}

pub fn broadcast_bookmarks_changed(cx: &mut App) {
    crate::mcp_bridge::on_env_labels_changed(cx);
    for (_, handle, _) in live_windows(cx) {
        let _ = handle.update(cx, |view, window, cx| {
            if let Ok(root) = view.downcast::<Root>() {
                root.update(cx, |r, cx| r.on_bookmarks_changed(window, cx));
            }
        });
    }
}

/// Passwords were moved between the stores in the window `source`: the other windows' open
/// dialogs show where saved passwords are, so they look again.
pub fn broadcast_secrets_moved(source: WindowId, cx: &mut App) {
    for (id, handle, _) in live_windows(cx) {
        if id == source {
            continue;
        }
        let _ = handle.update(cx, |view, window, cx| {
            if let Ok(root) = view.downcast::<Root>() {
                root.update(cx, |r, cx| r.notify_storage_changed(window, cx));
            }
        });
    }
}

pub fn update_runtime_layouts(layouts: Vec<nekoterm_store::layouts::SavedLayout>, cx: &mut App) {
    if cx.try_global::<AppRuntime>().is_some() {
        cx.update_global::<AppRuntime, _>(|rt, _| rt.layouts = layouts);
    }
}

/// A window that closes kept unsent edits: say so in another open window, then clear the
/// folder's marker. Nothing is said while the app quits (every window is going, one that has not
/// started closing yet would take the toast down with it) and with no other window; the marker
/// stays, and the next start says it. Deferred, because the closing window is being updated now.
pub(crate) fn announce_kept_on_close(text: String, dir: std::path::PathBuf, cx: &mut App) {
    cx.defer(move |cx| {
        if !is_quitting(cx) && toast_open_folder_any_window(&text, &dir, cx) {
            crate::files::edit::mark_announced(&dir);
        }
    });
}

/// Show a toast with Open folder in the first open window. False when no window is open.
pub fn toast_open_folder_any_window(text: &str, dir: &std::path::Path, cx: &mut App) -> bool {
    for (_, handle, _) in live_windows(cx) {
        let (t, d) = (text.to_string(), dir.to_path_buf());
        let shown = handle
            .update(cx, |view, _, cx| match view.downcast::<Root>() {
                // A window that is closing would take the toast down with it.
                Ok(root) if !root.read(cx).is_closing() => {
                    root.update(cx, |r, cx| {
                        r.toast_open_folder(crate::ui::toast::ToastLevel::Warning, t, d, cx)
                    });
                    true
                }
                Ok(_) => false,
                Err(_) => false,
            })
            .unwrap_or(false);
        if shown {
            return true;
        }
    }
    false
}

pub fn broadcast_layouts_changed(excluding: Option<WindowId>, cx: &mut App) {
    for (id, handle, _) in live_windows(cx) {
        if excluding == Some(id) {
            continue;
        }
        let _ = handle.update(cx, |view, _, cx| {
            if let Ok(root) = view.downcast::<Root>() {
                root.update(cx, |r, cx| r.on_layouts_changed(cx));
            }
        });
    }
}

/// The background pack's files changed: every window reloads the pictures cached for them.
pub fn broadcast_picture_files_changed(excluding: Option<WindowId>, cx: &mut App) {
    for (id, handle, _) in live_windows(cx) {
        if excluding == Some(id) {
            continue;
        }
        let _ = handle.update(cx, |view, window, cx| {
            if let Ok(root) = view.downcast::<Root>() {
                root.update(cx, |r, cx| r.on_picture_files_changed(window, cx));
            }
        });
    }
}

pub fn broadcast_quick_commands_changed(excluding: Option<WindowId>, cx: &mut App) {
    for (id, handle, _) in live_windows(cx) {
        if excluding == Some(id) {
            continue;
        }
        let _ = handle.update(cx, |view, _, cx| {
            if let Ok(root) = view.downcast::<Root>() {
                root.update(cx, |r, cx| r.on_quick_commands_changed(cx));
            }
        });
    }
}

pub fn broadcast_recent_changed(excluding: Option<WindowId>, cx: &mut App) {
    for (id, handle, _) in live_windows(cx) {
        if excluding == Some(id) {
            continue;
        }
        let _ = handle.update(cx, |view, _, cx| {
            if let Ok(root) = view.downcast::<Root>() {
                root.update(cx, |r, cx| r.reload_sidebar_only(cx));
            }
        });
    }
}

/// Notify all other open windows that live transfer state or active transfer counts changed so
/// their status bar badges, Widgets panels, History tabs and transfer strips refresh immediately.
pub fn broadcast_transfers_changed(excluding: Option<WindowId>, cx: &mut App) {
    for (id, handle, _) in live_windows(cx) {
        if excluding == Some(id) {
            continue;
        }
        let _ = handle.update(cx, |view, _, cx| {
            if let Ok(root) = view.downcast::<Root>() {
                root.update(cx, |r, cx| r.refresh_transfers_from_other_window(cx));
            }
        });
    }
}

pub fn broadcast_vault_locked(toast_msg: Option<String>, cx: &mut App) {
    crate::mcp_bridge::on_vault_locked(cx);
    evict_mcp_vault_sessions(cx);
    on_sync_auto_vault_locked(cx);
    for (_, handle, _) in live_windows(cx) {
        let _ = handle.update(cx, |view, _, cx| {
            if let Ok(root) = view.downcast::<Root>() {
                root.update(cx, |r, cx| r.on_vault_locked_global(cx));
            }
        });
    }
    if let Some(msg) = toast_msg {
        toast_active(ToastLevel::Info, msg, cx);
    }
}

fn broadcast_vault_locked_by_store(changed: bool, cx: &mut App) {
    crate::mcp_bridge::on_vault_locked(cx);
    evict_mcp_vault_sessions(cx);
    on_sync_auto_vault_locked(cx);
    for (_, handle, _) in live_windows(cx) {
        let _ = handle.update(cx, |view, _, cx| {
            if let Ok(root) = view.downcast::<Root>() {
                root.update(cx, |r, cx| r.on_vault_locked_global(cx));
            }
        });
    }
    if changed {
        toast_active(
            ToastLevel::Warning,
            "The password vault was locked: another NekoTerm window or process changed or reset it. Unlock it again with the current master password.".into(),
            cx,
        );
    }
}

pub fn broadcast_vault_unlocked(source_window: WindowId, cx: &mut App) {
    if cx.try_global::<AppRuntime>().is_some() {
        cx.update_global::<AppRuntime, _>(|rt, _| {
            rt.idle_locked = false;
            rt.last_activity = Instant::now();
        });
        schedule_auto_lock(cx);
        on_sync_auto_vault_unlocked(cx);
    }
    for (id, handle, _) in live_windows(cx) {
        if id == source_window {
            continue;
        }
        let _ = handle.update(cx, |view, window, cx| {
            if let Ok(root) = view.downcast::<Root>() {
                root.update(cx, |r, cx| r.on_vault_unlocked_elsewhere(window, cx));
            }
        });
    }
}

// ---------------------------------------------------------------- auto-lock & keychain

const ACTIVITY_THROTTLE: Duration = Duration::from_secs(1);

pub fn touch_activity(cx: &mut App) {
    let Some(rt) = cx.try_global::<AppRuntime>() else {
        return;
    };
    let now = Instant::now();
    let need_reschedule = rt.idle_locked;
    if !need_reschedule && now.saturating_duration_since(rt.last_activity) < ACTIVITY_THROTTLE {
        return;
    }
    cx.update_global::<AppRuntime, _>(|rt, _| {
        rt.last_activity = now;
        if rt.idle_locked {
            rt.idle_locked = false;
        }
    });
    if need_reschedule {
        schedule_auto_lock(cx);
    }
}

#[cfg(all(test, not(windows)))]
pub(crate) fn set_idle_state_for_test(last_activity: Instant, idle_locked: bool, cx: &mut App) {
    ensure_runtime(cx);
    cx.update_global::<AppRuntime, _>(|rt, _| {
        rt.last_activity = last_activity;
        rt.idle_locked = idle_locked;
    });
}

#[cfg(all(test, not(windows)))]
pub(crate) fn idle_state_for_test(cx: &App) -> (Instant, bool) {
    let rt = cx.global::<AppRuntime>();
    (rt.last_activity, rt.idle_locked)
}

pub fn schedule_auto_lock(cx: &mut App) {
    let Some(rt) = cx.try_global::<AppRuntime>() else {
        return;
    };
    let minutes = nekoterm_store::settings::clamp_auto_lock_minutes(rt.settings.auto_lock_minutes);
    let ready = matches!(rt.store_phase, StorePhase::Ready { .. });
    let idle_locked = rt.idle_locked;
    let Some(limit) =
        crate::secrets_ui::auto_lock_duration(minutes, crate::update::hooks::autolock_seconds())
    else {
        cx.update_global::<AppRuntime, _>(|rt, _| rt.lock_task = None);
        return;
    };
    if !ready || idle_locked {
        cx.update_global::<AppRuntime, _>(|rt, _| rt.lock_task = None);
        return;
    }
    let task = cx.spawn(async move |cx| {
        loop {
            let state = cx.update(|cx| {
                let rt = cx.try_global::<AppRuntime>()?;
                Some((rt.last_activity, rt.idle_locked))
            });
            let Ok(Some((last_activity, locked))) = state else {
                return;
            };
            if locked {
                return;
            }
            let now = Instant::now();
            if crate::secrets_ui::auto_lock_due(last_activity, now, Some(limit)) {
                let _ = cx.update(|cx| {
                    cx.update_global::<AppRuntime, _>(|rt, _| rt.idle_locked = true);
                    lock_vault_global(true, cx);
                });
                return;
            }
            let idle = now.saturating_duration_since(last_activity);
            cx.background_executor()
                .timer(
                    limit
                        .saturating_sub(idle)
                        .saturating_add(Duration::from_millis(50)),
                )
                .await;
        }
    });
    cx.update_global::<AppRuntime, _>(|rt, _| rt.lock_task = Some(task));
}

pub fn lock_vault_global(idle: bool, cx: &mut App) {
    let Some(svc) = app::services(cx) else {
        return;
    };
    cx.spawn(async move |cx| {
        let (was, busy, chosen, vault_exists) = cx
            .background_spawn(async move {
                let v = svc.store().vault();
                let was = v.is_unlocked();
                v.lock();
                // An unlock (or init, or password change) running now ends locked because of this
                // lock, and its own message says so: not "nothing to lock". Read after the lock,
                // so one that started meanwhile counts too.
                let busy = v.key_operation_running();
                let s = svc.store().settings().ok();
                (
                    was,
                    busy,
                    s.map(|s| (s.secret_backend, s.secret_backend_resolved)),
                    svc.store().vault().is_initialised().ok(),
                )
            })
            .await;
        let _ = cx.update(|cx| {
            if was {
                let msg = if idle {
                    "The password vault was locked after being idle."
                } else {
                    "The password vault is locked."
                };
                broadcast_vault_locked(Some(msg.into()), cx);
            } else if !idle && !busy {
                toast_active(
                    ToastLevel::Info,
                    match chosen {
                        Some((choice, resolved)) => {
                            crate::settings_ui::secrets_where::nothing_to_lock_text(
                                choice,
                                resolved,
                                vault_exists,
                                nekoterm_core::platform::keychain_names(),
                            )
                        }
                        None => "Nothing to lock: the password vault is not unlocked.".to_string(),
                    },
                    cx,
                );
            }
        });
    })
    .detach();
}

fn watch_keychain(cx: &mut App) {
    let notify = Arc::new(tokio::sync::Notify::new());
    let weak = Arc::downgrade(&notify);
    let hook = nekoterm_store::keychain::add_activity_hook(Arc::new(move || {
        if let Some(n) = weak.upgrade() {
            n.notify_one();
        }
    }));
    let task = cx.spawn(async move |cx| {
        let _hook = hook;
        let mut last_waiting = false;
        loop {
            let mut notified = std::pin::pin!(notify.notified());
            notified.as_mut().enable();
            let waiting = nekoterm_store::keychain::waiting_for().is_some();
            let late = nekoterm_store::keychain::take_late_notices();
            if waiting != last_waiting || !late.is_empty() {
                last_waiting = waiting;
                let alive = cx.update(|cx| {
                    if let Some(rt) = cx.try_global::<AppRuntime>() {
                        let changed = rt.keychain_waiting != waiting;
                        if changed {
                            cx.update_global::<AppRuntime, _>(|rt, _| {
                                rt.keychain_waiting = waiting;
                            });
                            for (_, handle, _) in live_windows(cx) {
                                let _ = handle.update(cx, |view, _, cx| {
                                    cx.notify(view.entity_id());
                                });
                            }
                        }
                        if !late.is_empty() {
                            notify_late_keychain(late, cx);
                        }
                        true
                    } else {
                        false
                    }
                });
                if !matches!(alive, Ok(true)) {
                    return;
                }
            }
            if nekoterm_store::keychain::has_active_waits() {
                futures::future::select(
                    notified,
                    std::pin::pin!(cx.background_executor().timer(Duration::from_millis(250))),
                )
                .await;
            } else {
                notified.await;
            }
        }
    });
    cx.update_global::<AppRuntime, _>(|rt, _| rt._tasks.push(task));
}

pub fn cancel_keychain_wait(excluding: Option<WindowId>, cx: &mut App) {
    nekoterm_store::keychain::cancel_waiting();
    if cx.try_global::<AppRuntime>().is_some() {
        cx.update_global::<AppRuntime, _>(|rt, _| rt.keychain_waiting = false);
    }
    for (id, handle, _) in live_windows(cx) {
        if excluding == Some(id) {
            continue;
        }
        let _ = handle.update(cx, |view, _, cx| {
            cx.notify(view.entity_id());
        });
    }
}

fn notify_late_keychain(late: Vec<nekoterm_store::keychain::LateNotice>, cx: &mut App) {
    let svc = app::services(cx);
    cx.spawn(async move |cx| {
        let msgs = cx
            .background_spawn(async move {
                late.into_iter()
                    .map(|n| {
                        let title = svc
                            .as_ref()
                            .and_then(|s| s.store().get_bookmark(&n.key.owner).ok())
                            .map(|b| b.title)
                            .unwrap_or_else(|| "a bookmark".into());
                        let what = crate::secrets_ui::slot_kind(&n.key.slot);
                        if n.unverified {
                            format!("The system keychain answered late. The {what} for \"{title}\" could not be verified; enter it again.")
                        } else {
                            format!("The system keychain answered late, after the save was reported as failed. The {what} for \"{title}\" was not kept; enter it again.")
                        }
                    })
                    .collect::<Vec<_>>()
            })
            .await;
        let _ = cx.update(|cx| {
            for m in msgs {
                toast_active(ToastLevel::Warning, m, cx);
            }
        });
    })
    .detach();
}

fn on_update_event(ev: &crate::update::UpdateEvent, cx: &mut App) {
    use crate::update::UpdateEvent;
    match ev {
        UpdateEvent::Toast(level, text) => toast_active(*level, text.clone(), cx),
        UpdateEvent::OpenDetails => {
            if let Some(handle) = target_terminal_window(cx) {
                let _ = handle.update(cx, |view, window, cx| {
                    if let Ok(root) = view.downcast::<Root>() {
                        root.update(cx, |r, cx| r.open_update_details_public(window, cx));
                    }
                });
            }
        }
        UpdateEvent::InstallNow => {
            if let Some(handle) = target_terminal_window(cx) {
                request_app_quit(true, handle.window_id(), cx);
            }
        }
        UpdateEvent::DownloadReady => {
            let mut on_top_window = None;
            for (id, handle, _) in live_windows(cx) {
                let is_top = handle
                    .update(cx, |view, _, cx| {
                        view.downcast::<Root>()
                            .ok()
                            .is_some_and(|r| r.read(cx).update_dialog_is_top())
                    })
                    .unwrap_or(false);
                if is_top {
                    on_top_window = Some(id);
                    break;
                }
            }
            let quitting = is_quitting(cx);
            if crate::update::state::proceed_after_download(on_top_window.is_some(), quitting)
                && let Some(id) = on_top_window
            {
                request_app_quit(true, id, cx);
            } else {
                toast_active(
                    ToastLevel::Info,
                    "The update is downloaded and ready. Open Details and click Install and close."
                        .into(),
                    cx,
                );
            }
        }
    }
}

// ---------------------------------------------------------------- app-wide quit

/// The quit question: what it says, and whether unfinished transfers are in it (then Enter does
/// not confirm).
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct QuitQuestion {
    pub(crate) message: String,
    pub(crate) has_transfers: bool,
    /// The sessions quitting ends, by title (the first few, then how many more).
    pub(crate) details: Vec<crate::binding_trust::DetailLine>,
}

/// The one decision of whether quitting asks, from everything the windows add up to. Any
/// unfinished transfer, of any kind, asks whatever "confirm on close" says. An attached tmux
/// gateway counts as a session: quitting detaches it (its tmux session lives on).
pub(crate) fn quit_question(
    install: bool,
    confirm_on_close: bool,
    live: &[String],
    tmux: usize,
    unfinished: &crate::root::UnfinishedTransfers,
) -> Option<QuitQuestion> {
    let transfers = unfinished.note();
    let ask_for_sessions =
        crate::update::state::ask_about_sessions(install, confirm_on_close, live.len() + tmux);
    if !ask_for_sessions && transfers.is_none() {
        return None;
    }
    let mut message = crate::root::quit_message(live.len(), tmux);
    if let Some(note) = &transfers {
        message = format!("{message} {note}").trim().to_string();
    }
    Some(QuitQuestion {
        message,
        has_transfers: transfers.is_some(),
        details: crate::root::running_detail_lines(live),
    })
}

#[cfg(test)]
mod quit_question_tests {
    use super::*;
    use crate::root::UnfinishedTransfers;

    fn unfinished(sftp_queued: usize, inband: usize) -> UnfinishedTransfers {
        UnfinishedTransfers {
            sftp: vec![crate::files::board::CloseDecision::Close.with_extra_queued(sftp_queued)],
            inband,
        }
    }

    fn titles(n: usize) -> Vec<String> {
        (1..=n).map(|i| format!("session {i}")).collect()
    }

    /// Audit 3 N1: the quit question lists what it counts: as many lines as sessions in the text.
    #[test]
    fn the_quit_question_lists_the_sessions_it_counts() {
        let q = quit_question(false, true, &titles(3), 0, &unfinished(0, 0)).expect("asks");
        assert!(q.message.contains("3 sessions"), "{}", q.message);
        let texts: Vec<_> = q.details.iter().map(|d| d.text.as_str()).collect();
        assert_eq!(texts, ["session 1", "session 2", "session 3"]);
        let many = quit_question(false, true, &titles(10), 0, &unfinished(0, 0)).expect("asks");
        assert!(many.message.contains("10 sessions"), "{}", many.message);
        assert_eq!(many.details.len(), 9);
        assert_eq!(many.details[8].text, "and 2 more");
    }

    /// Audit 3 N2: in-band only, "confirm on close" off: quit still asks and names it.
    #[test]
    fn inband_only_with_confirm_off_asks_and_mentions_it() {
        let q = quit_question(false, false, &[], 0, &unfinished(0, 1)).expect("asks");
        assert!(q.message.contains("in-band"), "{}", q.message);
        assert!(q.has_transfers);
    }

    #[test]
    fn nothing_with_confirm_off_does_not_ask() {
        assert_eq!(quit_question(false, false, &[], 0, &unfinished(0, 0)), None);
        assert_eq!(
            quit_question(false, false, &titles(3), 0, &unfinished(0, 0)),
            None
        );
    }

    #[test]
    fn sftp_and_inband_are_both_in_the_text() {
        let q = quit_question(false, false, &[], 0, &unfinished(2, 1)).expect("asks");
        assert!(q.message.contains("2 waiting"), "{}", q.message);
        assert!(q.message.contains("in-band"), "{}", q.message);
    }

    #[test]
    fn sessions_alone_ask_only_with_confirm_on() {
        let q = quit_question(false, true, &titles(1), 0, &unfinished(0, 0)).expect("asks");
        assert!(!q.has_transfers);
        assert!(q.message.contains("One session"), "{}", q.message);
    }
}

pub fn request_app_quit(install: bool, anchor_window: WindowId, cx: &mut App) {
    if is_quitting(cx) {
        return;
    }
    let windows = live_windows(cx);
    if windows.is_empty() {
        cx.quit();
        return;
    }
    let mut live_titles: Vec<String> = Vec::new();
    let mut tmux_count = 0usize;
    let mut unfinished = crate::root::UnfinishedTransfers::default();
    for (_, handle, _) in &windows {
        let _ = handle.update(cx, |view, _, cx| {
            if let Ok(root) = view.downcast::<Root>() {
                let r = root.read(cx);
                live_titles.extend(r.live_session_titles(None, cx));
                tmux_count += r.tmux_detached_count();
                unfinished.add(r.unfinished_transfers(cx));
            }
        });
    }
    let confirm_on_close = cx
        .try_global::<AppRuntime>()
        .is_none_or(|rt| rt.settings.confirm_on_close);
    if let Some(question) = quit_question(
        install,
        confirm_on_close,
        &live_titles,
        tmux_count,
        &unfinished,
    ) {
        let message = question.message;
        let details = question.details;
        let transfers_unfinished = question.has_transfers;
        let (title, confirm_label) = if install {
            (
                "Install the update and close NekoTerm?",
                "Install and close",
            )
        } else {
            ("Quit NekoTerm?", "Quit")
        };
        let target_handle = cx
            .try_global::<AppRuntime>()
            .and_then(|rt| rt.windows.get(&anchor_window).map(|w| w.handle))
            .or_else(|| target_terminal_window(cx));
        if let Some(handle) = target_handle {
            unhide_if_tray_hidden(handle, cx);
            let _ = handle.update(cx, |view, window, cx| {
                if let Ok(root) = view.downcast::<Root>() {
                    root.update(cx, |r, cx| {
                        r.open_quit_confirm(
                            title.into(),
                            message,
                            confirm_label.into(),
                            install,
                            // The user asked to quit: Enter quits, unless transfers would be cut.
                            !transfers_unfinished,
                            details,
                            window,
                            cx,
                        );
                    });
                }
            });
        }
    } else {
        quit_now_all(install, cx);
    }
}

/// What to do with `session-restore.json` given every live window: one snapshot of all of them,
/// in window order. Windows that are closing, still starting or on a temporary profile are left
/// out. The setting is read from the runtime (not one window's copy). `final_write` is the app
/// quit, where "no tabs anywhere" or "setting off" removes the file; see `plan_save`.
pub fn session_save_action(final_write: bool, cx: &App) -> crate::session_restore::SaveAction {
    use crate::layouts_ui::StartupRestoreMode;
    use crate::session_restore::{SaveAction, plan_save};
    let Some(rt) = cx.try_global::<AppRuntime>() else {
        return SaveAction::Skip;
    };
    if app::is_temporary(cx) {
        return SaveAction::Skip;
    }
    let mut any_ready = false;
    let mut windows = Vec::new();
    for (id, _, root) in live_windows(cx) {
        let Some(root) = root.upgrade() else {
            continue;
        };
        let root = root.read(cx);
        if !root.session_save_ready() {
            continue;
        }
        any_ready = true;
        // Each window's own place goes with its tabs (J1).
        windows.extend(root.session_window(cx).map(|mut w| {
            w.bounds = session_place(rt, id).map(MainWindowBounds::to_text);
            w
        }));
    }
    plan_save(
        StartupRestoreMode::from_settings(&rt.settings) == StartupRestoreMode::LastSession,
        any_ready.then_some(windows),
        final_write,
    )
}

/// Where window `id` is, as its session snapshot keeps it: its last settled place (cached on
/// every move and resize), or, while it is still at a rectangle fitted to a smaller display, the
/// place it was restored to (`FittedRestore`).
fn session_place(rt: &AppRuntime, id: WindowId) -> Option<MainWindowBounds> {
    let w = rt.windows.get(&id)?;
    let b = w.last_valid_bounds?;
    Some(FittedRestore::to_save(w.fitted, b).0)
}

/// Write `session-restore.json` right away with every open window (app quit).
fn write_session_snapshot_now(cx: &App) {
    use crate::session_restore::{self as sr, SaveAction};
    let action = session_save_action(true, cx);
    if matches!(action, SaveAction::Skip) {
        return;
    }
    let step = match action {
        SaveAction::Write(_) => sr::SessionStep::Write,
        _ => sr::SessionStep::Remove,
    };
    let dir = match nekoterm_store::default_data_dir() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("nekoterm: could not save session-restore snapshot: {e}");
            record_session_write(step, Err(e.to_string()), cx);
            return;
        }
    };
    let save_gen = sr::next_save_gen();
    let result = match action {
        SaveAction::Skip => return,
        SaveAction::Remove => sr::remove_gen(&dir, save_gen),
        SaveAction::Write(snap) => sr::sync_file_gen(&dir, Some(&snap), save_gen),
    };
    if let Err(e) = &result {
        eprintln!("nekoterm: could not save session-restore snapshot: {e}");
    }
    record_session_write(step, result.map_err(|e| e.to_string()), cx);
}

/// Leave the quit's session-file result where the next start can read it: a failure (with its
/// reason) as `session.write_failed`, a step that worked removes an earlier record. Written
/// straight to the store, which is still open at this step of the quit; if the data folder is
/// what failed, this write can fail too (stderr is then all there is).
fn record_session_write(
    step: crate::session_restore::SessionStep,
    result: Result<(), String>,
    cx: &App,
) {
    let recorded = cx.try_global::<AppRuntime>().is_some_and(|rt| {
        rt.settings
            .extra
            .contains_key(crate::session_restore::WRITE_FAILED_KEY)
    });
    if result.is_ok() && !recorded {
        return;
    }
    let Some(svc) = app::services(cx) else {
        return;
    };
    if let Err(e) = svc.store().update_settings(|s| {
        crate::session_restore::record_write_result(
            &mut s.extra,
            step,
            result.as_ref().map(|_| ()).map_err(String::as_str),
        );
    }) {
        eprintln!("nekoterm: could not record the session-file result: {e}");
    }
}

/// A window was closed while the app keeps running: have another open window save the session
/// without it (a closing window is already left out of the snapshot).
pub fn schedule_session_save_after_close(cx: &mut App) {
    for (_, handle, root) in live_windows(cx) {
        let Some(entity) = root.upgrade() else {
            continue;
        };
        if !entity.read(cx).session_save_ready() || entity.read(cx).session_window_closing() {
            continue;
        }
        let _ = handle.update(cx, |_, _, cx| {
            entity.update(cx, |r, cx| r.schedule_session_save(cx));
        });
        return;
    }
}

/// The real steps of a quit (`crate::quit::start` runs them in order).
struct AppQuit<'a> {
    cx: &'a mut App,
    install: bool,
}

impl crate::quit::Effects for AppQuit<'_> {
    /// The tabs for an update restart (install only), read before any window shuts down.
    type Snap = Option<Vec<crate::update::restore::TabRecord>>;
    type Waits = Vec<futures::channel::oneshot::Receiver<bool>>;

    fn commit_install(&mut self) -> Result<(), String> {
        let cx = &mut *self.cx;
        match cx
            .try_global::<AppRuntime>()
            .and_then(|rt| rt.update.clone())
        {
            Some(u) => u.update(cx, |u, cx| u.commit_install_quit(cx)),
            None => Ok(()),
        }
    }

    fn snapshot(&mut self) -> Self::Snap {
        let cx = &mut *self.cx;
        // The session-restore snapshot (all windows) is flushed before any window shuts down:
        // its tabs, tmux gateways included, are intact.
        write_session_snapshot_now(cx);
        // The tabs for an update restart, read now: once a window shuts down its tmux gateways are
        // gone from it, and its tmux panes would be written as plain shells.
        let restart_tabs = self.install.then(|| collect_restart_records(cx));
        // Where the view windows are, saved now (a move less than the save delay ago is in no
        // write yet, and a background write could be cut off by the exit).
        let views = crate::view_window::save_all_bounds_now(cx);
        let bounds = save_all_main_bounds_now(cx);
        // Changes not on disk yet (a write that failed or is still on its way): the panel's and
        // each window's open folders.
        let panel = flush_panel_now(cx);
        // A failed layout write is told at the next start, in the record the session file uses.
        if let Err(why) = views.and(bounds).and(panel) {
            record_session_write(crate::session_restore::SessionStep::Layout, Err(why), cx);
        }
        for (_, handle, _) in live_windows(cx) {
            let _ = handle.update(cx, |view, _, cx| {
                if let Ok(root) = view.downcast::<Root>() {
                    root.update(cx, |r, cx| r.flush_folders_now(cx));
                }
            });
        }
        restart_tabs
    }

    fn teardown(&mut self, _proof: &crate::quit::SnapshotTaken<Self::Snap>) -> Self::Waits {
        let cx = &mut *self.cx;
        crate::mcp_bridge::stop_bridge(cx);
        let mcp_wait = stop_mcp_clients_in_background(cx);
        let pf_wait = stop_kube_port_forwards_in_background(cx);
        let mut waits = cx.update_global::<AppRuntime, _>(|rt, _| std::mem::take(&mut rt.cleanups));
        if let Some(wait) = mcp_wait {
            waits.push(wait);
        }
        if let Some(wait) = pf_wait {
            waits.push(wait);
        }
        for (_, handle, _) in live_windows(cx) {
            let _ = handle.update(cx, |view, _, cx| {
                if let Ok(root) = view.downcast::<Root>() {
                    root.update(cx, |r, cx| waits.extend(r.begin_window_shutdown(cx)));
                }
            });
        }
        waits
    }
}

pub fn quit_now_all(install: bool, cx: &mut App) {
    use crate::quit::Start;
    let Some(quit) = cx.try_global::<AppRuntime>().map(|rt| rt.quit.clone()) else {
        return;
    };
    let (taken, waits) = match crate::quit::start(&quit, install, &mut AppQuit { cx, install }) {
        Start::Already => return,
        Start::Refused(why) => {
            toast_active(ToastLevel::Error, why, cx);
            return;
        }
        Start::Began { taken, waits } => (taken, waits),
    };
    if waits.is_empty() {
        finish_app_quit(taken, &quit, cx);
        return;
    }
    let bound = crate::files::SHUTDOWN_BOUND + Duration::from_secs(1);
    cx.spawn(async move |cx| {
        let all = Box::pin(futures::future::join_all(waits));
        let timer = Box::pin(cx.background_executor().timer(bound));
        futures::future::select(all, timer).await;
        let _ = cx.update(|cx| finish_app_quit(taken, &quit, cx));
    })
    .detach();
}

/// The snapshot holds `Some` tabs for an update install: taken before any window shut down.
fn finish_app_quit(
    taken: crate::quit::SnapshotTaken<Option<Vec<crate::update::restore::TabRecord>>>,
    quit: &crate::quit::Quit,
    cx: &mut App,
) {
    if let Some(tabs) = taken.exit(quit) {
        let restart_file = write_all_windows_restore_snapshot(tabs, cx);
        if let Some(u) = cx
            .try_global::<AppRuntime>()
            .and_then(|rt| rt.update.clone())
        {
            let started = u.update(cx, |u, cx| u.start_installer(restart_file, cx));
            if let Err(why) = started {
                if let Ok(dir) = nekoterm_store::default_data_dir() {
                    crate::update::restore::remove(&dir);
                }
                toast_active(
                    ToastLevel::Error,
                    format!("{why} NekoTerm closes in a few seconds."),
                    cx,
                );
                cx.spawn(async move |cx| {
                    cx.background_executor().timer(Duration::from_secs(8)).await;
                    let _ = cx.update(|cx| cx.quit());
                })
                .detach();
                return;
            }
        }
    }
    crate::mcp_bridge::stop_bridge(cx);
    let _ = stop_mcp_clients_in_background(cx);
    let _ = stop_kube_port_forwards_in_background(cx);
    if let Some(svc) = app::services(cx) {
        svc.ssh_pool().close_all_in_background();
    }
    if cx.try_global::<AppRuntime>().is_some() {
        cx.update_global::<AppRuntime, _>(|rt, _| {
            rt.tray = None;
        });
    }
    cx.quit();
}

/// The tabs of every window, in window order, as the update restart file records them.
fn collect_restart_records(cx: &App) -> Vec<crate::update::restore::TabRecord> {
    let mut tabs = Vec::new();
    if let Some(rt) = cx.try_global::<AppRuntime>() {
        for id in rt.registry.ordered_ids() {
            if let Some(w) = rt.windows.get(&id)
                && let Some(root) = w.root.upgrade()
            {
                tabs.extend(root.read(cx).restore_records_public(cx));
            }
        }
    }
    tabs
}

/// Write the update restart file (or remove an old one). The result goes into the pending-update
/// row (`start_installer`), so the next start can say when the tabs were not saved.
fn write_all_windows_restore_snapshot(
    tabs: Vec<crate::update::restore::TabRecord>,
    cx: &App,
) -> crate::update::restore::RestartFile {
    use crate::update::restore::{self, RestartFile, Snapshot};
    let Some(rt) = cx.try_global::<AppRuntime>() else {
        return RestartFile::NotWanted;
    };
    if matches!(
        rt.store_phase,
        StorePhase::Ready {
            temporary: true,
            ..
        }
    ) || app::is_temporary(cx)
    {
        return RestartFile::NotWanted;
    }
    let install_version = rt
        .update
        .as_ref()
        .and_then(|u| u.read(cx).install_version());
    let snap = match install_version {
        Some(version) if rt.settings.reopen_tabs_after_update => Some((
            version.clone(),
            Snapshot::build(&version, tabs, crate::update::now_secs()),
        )),
        _ => None,
    };
    let tab_count = snap.as_ref().map(|(_, s)| s.tab_count());
    let written = nekoterm_store::default_data_dir()
        .map_err(|e| e.to_string())
        .and_then(|dir| {
            restore::sync_file(&dir, snap.as_ref().map(|(_, s)| s)).map_err(|e| e.to_string())
        });
    match (&written, &snap) {
        (Ok(()), Some((version, s))) => eprintln!(
            "nekoterm: update: saved {} tab(s) for the restart into {version}",
            s.tab_count()
        ),
        (Ok(()), None) => eprintln!("nekoterm: update: no tabs are saved for the restart"),
        (Err(e), _) => eprintln!("nekoterm: update: could not save the tabs for the restart: {e}"),
    }
    RestartFile::after_write(tab_count, written)
}

// ---------------------------------------------------------------- cross-window tab transfer

/// Tear a tab out of `source_win` into a brand-new OS window.
/// Refuses single-tab windows or windows blocked by modals / shutdown.
pub fn tear_off_tab_to_new_window(source_win: WindowId, tab_id: u64, cx: &mut App) -> bool {
    if is_quitting(cx) {
        return false;
    }
    let Some(src_handle) = cx
        .try_global::<AppRuntime>()
        .and_then(|rt| rt.windows.get(&source_win).map(|w| w.handle))
    else {
        return false;
    };
    if refuse_tab_move(src_handle, tab_id, cx) {
        return false;
    }
    let can_tear = src_handle
        .update(cx, |view, _, cx| {
            let Ok(root) = view.downcast::<Root>() else {
                return false;
            };
            root.read(cx).can_tear_off_tab(tab_id)
        })
        .unwrap_or(false);
    if !can_tear {
        return false;
    }

    let extracted = src_handle
        .update(cx, |view, window, cx| {
            let Ok(root) = view.downcast::<Root>() else {
                return None;
            };
            root.update(cx, |r, cx| r.detach_tab_for_transfer(tab_id, window, cx))
        })
        .ok()
        .flatten();
    let Some((bundle, _)) = extracted else {
        return false;
    };
    let moved_panes: Vec<PaneId> = bundle.detached.tab.all_panes();

    let mut bounds = Bounds::centered(None, clamp_window_size(size(px(1000.0), px(640.0))), cx);
    let mut display_id = None;
    if let Ok(b) = src_handle.update(cx, |_, window, _| window.bounds()) {
        (bounds, display_id) = cascaded_bounds(b, cx);
    }

    let custom_titlebar = effective_custom_titlebar(cx);
    let os = crate::ui::titlebar::TitlebarOs::current();
    let payload = std::rc::Rc::new(std::cell::RefCell::new(Some(bundle)));
    let payload_in = payload.clone();
    let opened = cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            display_id,
            window_min_size: Some(min_window_size()),
            titlebar: Some(crate::ui::titlebar::titlebar_options(os, custom_titlebar)),
            window_decorations: crate::ui::titlebar::window_decorations(os, custom_titlebar),
            ..Default::default()
        },
        move |window, cx| {
            let bundle = payload_in
                .borrow_mut()
                .take()
                .expect("open_window runs builder once");
            cx.new(|cx| Root::new_with_detached(window, cx, bundle, custom_titlebar))
        },
    );
    match opened {
        Ok(h) => {
            let _ = h.update(cx, |_, window, _| window.activate_window());
            broadcast_transfer_end(&moved_panes, cx);
            true
        }
        Err(e) => {
            eprintln!("nekoterm: could not open a tear-off window: {e}");
            if let Some(bundle) = payload.borrow_mut().take() {
                let _ = src_handle.update(cx, |view, window, cx| {
                    if let Ok(root) = view.downcast::<Root>() {
                        root.update(cx, |r, cx| {
                            let _ = r.adopt_detached_tab(bundle, None, None, window, cx);
                        });
                    }
                });
            }
            broadcast_transfer_end(&moved_panes, cx);
            false
        }
    }
}

/// A tab that may not leave its window (`tab_move::refusal`: tmux) is refused with a toast in that
/// window saying why. Returns true when refused.
fn refuse_tab_move(src: AnyWindowHandle, tab_id: u64, cx: &mut App) -> bool {
    let why = src
        .update(cx, |view, _, cx| match view.downcast::<Root>() {
            Ok(root) => root.read(cx).tab_move_refusal(tab_id),
            Err(_) => None,
        })
        .ok()
        .flatten();
    match why {
        Some(why) => {
            toast_in(src, why.message(), cx);
            true
        }
        None => false,
    }
}

/// An info toast in the window of `handle`.
fn toast_in(handle: AnyWindowHandle, text: String, cx: &mut App) {
    let _ = handle.update(cx, |view, _, cx| {
        if let Ok(root) = view.downcast::<Root>() {
            root.update(cx, |r, cx| r.toast_public(ToastLevel::Info, text, cx));
        }
    });
}

/// Transfer `tab_id` from `source_win` into `dest_win` (either at strip `slot`, or docked beside
/// `dock` pane/dir, or appended when both are `None`). Closes `source_win` cleanly if that was its
/// last tab.
pub fn transfer_tab_to_window(
    source_win: WindowId,
    tab_id: u64,
    dest_win: WindowId,
    slot: Option<usize>,
    dock: Option<(PaneId, Dir)>,
    cx: &mut App,
) -> bool {
    if source_win == dest_win || is_quitting(cx) {
        return false;
    }
    let (src_handle, dst_handle) = {
        let Some(rt) = cx.try_global::<AppRuntime>() else {
            return false;
        };
        let (Some(s), Some(d)) = (rt.windows.get(&source_win), rt.windows.get(&dest_win)) else {
            return false;
        };
        (s.handle, d.handle)
    };

    if refuse_tab_move(src_handle, tab_id, cx) {
        return false;
    }
    // Refuse moving the last tab out of a window that still has active docked SFTP transfers.
    let blocked_by_docked_transfers = src_handle
        .update(cx, |view, _, cx| {
            let Ok(root) = view.downcast::<Root>() else {
                return false;
            };
            let blocked = root.read(cx).has_active_docked_transfers_on_last_tab(cx);
            if blocked {
                root.update(cx, |r, cx| {
                    r.toast_public(
                        ToastLevel::Info,
                        "Finish or cancel active file transfers before moving the last tab out of this window.".into(),
                        cx,
                    );
                });
            }
            blocked
        })
        .unwrap_or(false);
    if blocked_by_docked_transfers {
        return false;
    }

    // Validate both windows are ready and not blocked by modals/shutdown.
    let src_movable = src_handle
        .update(cx, |view, _, cx| {
            let Ok(root) = view.downcast::<Root>() else {
                return None;
            };
            root.read(cx).tab_layout_and_headers_if_movable(tab_id, cx)
        })
        .ok()
        .flatten();
    let Some((src_layout, src_headers)) = src_movable else {
        return false;
    };

    // The docked browsers that would come along (`tab_move`): one with running transfers is not
    // closed here in favour of this window's own browser of the same host.
    let travelling = src_handle
        .update(cx, |view, _, cx| match view.downcast::<Root>() {
            Ok(root) => root.read(cx).travelling_docks(tab_id, cx),
            Err(_) => Vec::new(),
        })
        .unwrap_or_default();
    let dst_refusal = dst_handle
        .update(cx, |view, _, cx| match view.downcast::<Root>() {
            Ok(root) => root.read(cx).dock_arrival_refusal(&travelling),
            Err(_) => None,
        })
        .ok()
        .flatten();
    if let Some(why) = dst_refusal {
        toast_in(src_handle, why.message(), cx);
        return false;
    }

    let dst_ok = dst_handle
        .update(cx, |view, window, cx| {
            let Ok(root) = view.downcast::<Root>() else {
                return false;
            };
            root.update(cx, |r, cx| {
                r.can_accept_transferred_tab(&src_layout, &src_headers, dock, window, cx)
            })
        })
        .unwrap_or(false);
    if !dst_ok {
        return false;
    }

    let extracted = src_handle
        .update(cx, |view, window, cx| {
            let Ok(root) = view.downcast::<Root>() else {
                return None;
            };
            root.update(cx, |r, cx| r.detach_tab_for_transfer(tab_id, window, cx))
        })
        .ok()
        .flatten();
    let Some((bundle, pending_toast)) = extracted else {
        return false;
    };
    let moved_panes: Vec<PaneId> = bundle.detached.tab.all_panes();

    let payload = std::rc::Rc::new(std::cell::RefCell::new(Some(bundle)));
    let payload_in = payload.clone();
    let adopted = dst_handle
        .update(cx, |view, window, cx| {
            let Ok(root) = view.downcast::<Root>() else {
                return false;
            };
            root.update(cx, |r, cx| {
                if !r.is_accepting_transfer() {
                    return false;
                }
                let Some(bundle) = payload_in.borrow_mut().take() else {
                    return false;
                };
                match r.adopt_detached_tab(bundle, slot, dock, window, cx) {
                    Ok(_) => {
                        window.activate_window();
                        true
                    }
                    Err(rollback_bundle) => {
                        *payload_in.borrow_mut() = Some(*rollback_bundle);
                        false
                    }
                }
            })
        })
        .unwrap_or(false);
    if !adopted {
        if let Some(bundle) = payload.borrow_mut().take() {
            let _ = src_handle.update(cx, |view, window, cx| {
                if let Ok(root) = view.downcast::<Root>() {
                    root.update(cx, |r, cx| {
                        let _ = r.adopt_detached_tab(bundle, None, None, window, cx);
                    });
                }
            });
        }
        if let Some(msg) = pending_toast {
            toast_active(ToastLevel::Info, msg, cx);
        }
        broadcast_transfer_end(&moved_panes, cx);
        return false;
    }

    // If source became empty, close only that source window (never quitting the app since dest exists).
    let _ = src_handle.update(cx, |view, window, cx| {
        if let Ok(root) = view.downcast::<Root>() {
            root.update(cx, |r, cx| {
                if r.is_workspace_empty() {
                    r.close_window_preserving_app(window, cx);
                }
            });
        }
    });

    broadcast_transfer_end(&moved_panes, cx);
    if let Some(msg) = pending_toast {
        toast_active(ToastLevel::Info, msg, cx);
    }
    true
}

// ---------------------------------------------------------------- cross-window broadcast

// The one broadcast of the app lives in `AppRuntime::broadcast` (`ui/broadcast.rs`, `Owner`). Every
// change below goes through it, then tells the window whose broadcast ended why (`announce_stop`)
// and re-derives every pane's flag (`sync_all_broadcast_views`). `caller` is the window that is
// inside its own update right now: it cannot be updated again from here, so its reason is
// returned for it to toast itself.

/// Tell the window whose broadcast ended why. Returns the reason when the caller must show it.
fn announce_stop(
    stopped: Option<Stopped<WindowId>>,
    caller: Option<WindowId>,
    cx: &mut App,
) -> Option<Ended> {
    let s = stopped?;
    // A broadcast of all tabs belongs to the whole app: the window where the cause happened says
    // why (unless another window replaced it: then the window it was started in is told).
    if s.scope == broadcast::Scope::All && s.why != Ended::StartedElsewhere && caller.is_some() {
        return Some(s.why);
    }
    if let Some(w) = s.window {
        if Some(w) == caller {
            return Some(s.why);
        }
        if let Some((_, handle, _)) = live_windows(cx).into_iter().find(|(id, _, _)| *id == w) {
            let msg = s.why.message().to_string();
            let _ = handle.update(cx, |view, _, cx| {
                if let Ok(root) = view.downcast::<Root>() {
                    root.update(cx, |r, cx| r.toast_public(ToastLevel::Info, msg, cx));
                }
            });
            return None;
        }
    }
    // No window of its own left: the window in front says it.
    if caller.is_some() {
        return Some(s.why);
    }
    toast_active(ToastLevel::Info, s.why.message().into(), cx);
    None
}

/// The running broadcast, whichever window started it.
pub fn global_broadcast(cx: &App) -> Broadcast {
    cx.try_global::<AppRuntime>()
        .map(|rt| rt.broadcast.current().clone())
        .unwrap_or_default()
}

/// The broadcast as `window` sees it: a broadcast of one tab concerns the window that started it
/// only; one of all tabs concerns every window.
pub fn broadcast_for(window: WindowId, cx: &App) -> Broadcast {
    let Some(rt) = cx.try_global::<AppRuntime>() else {
        return Broadcast::default();
    };
    let o = &rt.broadcast;
    if o.current().scope() == Some(broadcast::Scope::Tab) && o.origin() != Some(window) {
        return Broadcast::default();
    }
    o.current().clone()
}

/// The window that owns the running broadcast, if any.
pub fn broadcast_origin(cx: &App) -> Option<WindowId> {
    cx.try_global::<AppRuntime>()
        .and_then(|rt| rt.broadcast.origin())
}

/// Whether the currently active broadcast was explicitly confirmed to mix Production and
/// non-Production panes.
pub fn broadcast_mixed_prod_approved(cx: &App) -> bool {
    cx.try_global::<AppRuntime>()
        .is_some_and(|rt| rt.broadcast.mixed_prod_approved())
}

/// The toggle actions from `window` (`Owner::toggle`), optionally filtering `exclude` panes out of
/// the eligible set (used by the cross-environment broadcast guard's "Exclude PROD panes" choice).
#[allow(clippy::too_many_arguments)]
pub fn toggle_broadcast_with_exclusions(
    window: WindowId,
    scope: broadcast::Scope,
    tab_id: u64,
    shown_tab: &[PaneId],
    local_all: &[PaneId],
    local_eligible: &[PaneId],
    exclude: &[PaneId],
    mixed_prod_approved: bool,
    cx: &mut App,
) -> (broadcast::Toggled, Option<Ended>) {
    ensure_runtime(cx);
    let (all, mut eligible) = if scope == broadcast::Scope::All {
        (
            all_panes_across_windows_with_local(Some((window, local_all)), cx),
            eligible_panes_across_windows_with_local(Some((window, local_eligible)), cx),
        )
    } else {
        (local_all.to_vec(), local_eligible.to_vec())
    };
    if !exclude.is_empty() {
        eligible.retain(|p| !exclude.contains(p));
    }
    let (res, replaced) = cx.update_global::<AppRuntime, _>(|rt, _| {
        let r = rt
            .broadcast
            .toggle(scope, window, tab_id, shown_tab, &all, &eligible);
        if matches!(r.0, broadcast::Toggled::Started(_)) && mixed_prod_approved {
            rt.broadcast.set_mixed_prod_approved(true);
        }
        if matches!(r.0, broadcast::Toggled::Stopped) || r.1.is_some() {
            rt.fleet_diff.freeze_active();
        }
        r
    });
    let ended = announce_stop(replaced, Some(window), cx);
    sync_all_broadcast_views(Some(window), cx);
    (res, ended)
}

/// The stop action and the Stop button, from any window. True when one was running.
pub fn stop_broadcast(caller: Option<WindowId>, cx: &mut App) -> bool {
    ensure_runtime(cx);
    let was = cx.update_global::<AppRuntime, _>(|rt, _| {
        let was = match caller {
            Some(w) => rt.broadcast.stop_from(w),
            None => rt.broadcast.stop(),
        };
        if was {
            rt.fleet_diff.freeze_active();
        }
        was
    });
    if was {
        sync_all_broadcast_views(caller, cx);
    }
    was
}

fn broadcast_is_on(cx: &App) -> bool {
    cx.try_global::<AppRuntime>()
        .is_some_and(|rt| rt.broadcast.current().is_on())
}

/// The calling window: its id, all its panes, those at their terminal, its shown tab.
pub type LocalPanes<'a> = (WindowId, &'a [PaneId], &'a [PaneId], Option<u64>);

/// Apply mid-round broadcast membership drops (dead panes vs. newly ineligible panes such as
/// Observe mode, `NO BCAST`, or SSH password prompts) and freeze the active round if broadcast
/// stopped. Pure helper so unit tests can exercise the exact reconcile transition.
fn reconcile_fleet_after_broadcast(
    fleet: &mut crate::ui::fleet_diff::FleetDiffStore,
    prev_members: &[PaneId],
    after_members: &[PaneId],
    live: &[PaneId],
    eligible: &[PaneId],
    stopped: bool,
) -> bool {
    let mut fleet_changed = false;
    for &pid in prev_members {
        if !after_members.contains(&pid) {
            if !live.contains(&pid) {
                fleet_changed |= fleet.handle_pane_ended(pid, false);
            } else if !eligible.contains(&pid) {
                fleet_changed |= fleet.mark_panes_left(&[pid]);
            }
        }
    }
    if stopped {
        fleet.freeze_active();
    }
    fleet_changed
}

/// Keep the broadcast true to the panes of every window (`Owner::reconcile`). `local`: the calling
/// window, its panes, those at their terminal and its shown tab (`None` between two states), used
/// instead of reading it again.
pub fn reconcile_broadcast(local: Option<LocalPanes<'_>>, cx: &mut App) -> Option<Ended> {
    if !broadcast_is_on(cx) {
        return None;
    }
    let caller = local.map(|(w, _, _, _)| w);
    let live = all_panes_across_windows_with_local(local.map(|(w, all, _, _)| (w, all)), cx);
    let eligible =
        eligible_panes_across_windows_with_local(local.map(|(w, _, elig, _)| (w, elig)), cx);
    let shown = local.and_then(|(_, _, _, t)| t);
    let (stopped, fleet_changed) = cx.update_global::<AppRuntime, _>(|rt, _| {
        let prev_members = rt.broadcast.current().members().to_vec();
        let stopped = rt.broadcast.reconcile(caller, &live, &eligible, shown);
        let after_members = rt.broadcast.current().members().to_vec();
        let fleet_changed = reconcile_fleet_after_broadcast(
            &mut rt.fleet_diff,
            &prev_members,
            &after_members,
            &live,
            &eligible,
            stopped.is_some(),
        );
        (stopped, fleet_changed)
    });
    sync_all_broadcast_views(caller, cx);
    if fleet_changed {
        notify_all_windows_excluding(caller, cx);
    }
    announce_stop(stopped, caller, cx)
}

/// A tab with these panes was taken out of a window to go into another: until
/// [`broadcast_transfer_end`] they are in no window, and reconcile must not drop them.
pub fn broadcast_transfer_begin(panes: &[PaneId], cx: &mut App) {
    ensure_runtime(cx);
    cx.update_global::<AppRuntime, _>(|rt, _| rt.broadcast.begin_transfer(panes));
}

/// The moved tab is in a window again (or back where it was): check the broadcast against the
/// panes that exist now.
pub fn broadcast_transfer_end(panes: &[PaneId], cx: &mut App) {
    ensure_runtime(cx);
    cx.update_global::<AppRuntime, _>(|rt, _| rt.broadcast.end_transfer(panes));
    reconcile_broadcast(None, cx);
    sync_all_broadcast_views(None, cx);
}

/// The pane `id` closed while it was the one being typed in.
pub fn broadcast_active_closed(
    caller: Option<WindowId>,
    id: PaneId,
    cx: &mut App,
) -> Option<Ended> {
    if !broadcast_is_on(cx) {
        return None;
    }
    let stopped = cx.update_global::<AppRuntime, _>(|rt, _| {
        let stopped = rt.broadcast.active_closed(id);
        if stopped.is_some() {
            rt.fleet_diff.freeze_active();
        }
        stopped
    });
    if stopped.is_some() {
        sync_all_broadcast_views(caller, cx);
    }
    announce_stop(stopped, caller, cx)
}

/// Members that would not take a secret leave.
pub fn broadcast_leave(caller: Option<WindowId>, ids: &[PaneId], cx: &mut App) -> Option<Ended> {
    if !broadcast_is_on(cx) || ids.is_empty() {
        return None;
    }
    let (stopped, fleet_changed) = cx.update_global::<AppRuntime, _>(|rt, _| {
        let fleet_changed = rt.fleet_diff.mark_panes_left(ids);
        let stopped = rt.broadcast.leave(ids);
        if stopped.is_some() {
            rt.fleet_diff.freeze_active();
        }
        (stopped, fleet_changed)
    });
    sync_all_broadcast_views(caller, cx);
    if fleet_changed {
        notify_all_windows_excluding(caller, cx);
    }
    announce_stop(stopped, caller, cx)
}

/// The tab `tab_id` is leaving `window` for another window: a broadcast of that tab ends.
pub fn broadcast_tab_moved(window: WindowId, tab_id: u64, cx: &mut App) -> Option<Ended> {
    ensure_runtime(cx);
    let stopped = cx.update_global::<AppRuntime, _>(|rt, _| {
        let stopped = rt.broadcast.tab_moved(window, tab_id);
        if stopped.is_some() {
            rt.fleet_diff.freeze_active();
        }
        stopped
    });
    if stopped.is_some() {
        sync_all_broadcast_views(Some(window), cx);
    }
    announce_stop(stopped, Some(window), cx)
}

/// The window `window` closed: a broadcast of its tab ends and the window in front says so.
fn broadcast_window_closed(window: WindowId, cx: &mut App) {
    let stopped = cx.update_global::<AppRuntime, _>(|rt, _| {
        let stopped = rt.broadcast.window_closed(window);
        if stopped.is_some() {
            rt.fleet_diff.freeze_active();
        }
        stopped
    });
    if stopped.is_some() {
        sync_all_broadcast_views(None, cx);
    }
    announce_stop(stopped, None, cx);
}

/// Derive every pane's flag from the owner, in every window but `excluding`.
pub fn sync_all_broadcast_views(excluding: Option<WindowId>, cx: &mut App) {
    for (id, handle, _) in live_windows(cx) {
        if excluding == Some(id) {
            continue;
        }
        let _ = handle.update(cx, |view, window, cx| {
            if let Ok(root) = view.downcast::<Root>() {
                root.update(cx, |r, cx| {
                    r.derive_broadcast_flags_excluding(excluding, cx);
                    r.apply_sizes_public(window, cx);
                    cx.notify();
                });
            }
        });
    }
}

/// Publish the calling window's Production pane IDs into `AppRuntime` so other windows can
/// check cross-window broadcast Production status during `sync_all_broadcast_views` without
/// re-entrantly reading the calling window's `Root` entity while it is being updated.
pub fn set_window_prod_panes(
    window: WindowId,
    prod: std::collections::HashSet<PaneId>,
    cx: &mut App,
) {
    if cx.has_global::<AppRuntime>() {
        cx.update_global::<AppRuntime, _>(|rt, _| {
            if prod.is_empty() {
                rt.window_prod_panes.remove(&window);
            } else {
                rt.window_prod_panes.insert(window, prod);
            }
        });
    }
}

/// Return true if any pane in `panes` is Production across all open windows, without
/// re-entrantly reading `local`'s `Root` or `busy_window`'s `Root` (when `busy_window` is
/// currently being updated by `sync_all_broadcast_views`, its published `window_prod_panes`
/// snapshot is consulted instead).
pub fn any_pane_is_prod_excluding(
    local: Option<(WindowId, &HashMap<PaneId, crate::prod_shield::PaneEnv>)>,
    busy_window: Option<WindowId>,
    panes: &[PaneId],
    cx: &App,
) -> bool {
    if panes.is_empty() {
        return false;
    }
    let local_id = local.map(|(w, _)| w);
    let mut resolved = 0usize;
    if let Some((_, map)) = local {
        for &p in panes {
            if let Some(env) = map.get(&p) {
                if env.is_production {
                    return true;
                }
                resolved += 1;
            }
        }
        if resolved == panes.len() {
            return false;
        }
    }
    if let Some(bw) = busy_window
        && local_id != Some(bw)
        && let Some(rt) = cx.try_global::<AppRuntime>()
        && let Some(prod_set) = rt.window_prod_panes.get(&bw)
        && panes.iter().any(|p| prod_set.contains(p))
    {
        return true;
    }
    for (id, _, root) in live_windows(cx) {
        if local_id == Some(id) || busy_window == Some(id) {
            continue;
        }
        let Some(r) = root.upgrade() else {
            continue;
        };
        let root_ref = r.read(cx);
        for &p in panes {
            if let Some(env) = root_ref.pane_env_public(p, cx)
                && env.is_production
            {
                return true;
            }
        }
    }
    false
}

/// All live panes across all open windows in window -> tab -> layout order.
/// When `local` is `Some((win, panes))`, uses `panes` directly for `win` without re-reading its `Root`.
pub fn all_panes_across_windows_with_local(
    local: Option<(WindowId, &[PaneId])>,
    cx: &App,
) -> Vec<PaneId> {
    let mut out = Vec::new();
    for (id, _, root) in live_windows(cx) {
        if let Some((local_id, local_panes)) = local
            && id == local_id
        {
            out.extend_from_slice(local_panes);
        } else if let Some(r) = root.upgrade() {
            out.extend(r.read(cx).all_panes_public());
        }
    }
    out
}

/// All eligible (`at_terminal`) panes across all open windows.
pub fn eligible_panes_across_windows_with_local(
    local: Option<(WindowId, &[PaneId])>,
    cx: &App,
) -> Vec<PaneId> {
    let mut out = Vec::new();
    for (id, _, root) in live_windows(cx) {
        if let Some((local_id, local_eligible)) = local
            && id == local_id
        {
            out.extend_from_slice(local_eligible);
        } else if let Some(r) = root.upgrade() {
            out.extend(r.read(cx).eligible_panes_public(cx));
        }
    }
    out
}

/// Resolve [`crate::prod_shield::PaneEnv`] for `panes` across all open windows without re-reading
/// the calling window's `Root` (pass `local` with the caller's already-resolved envs).
pub fn pane_env_for_panes_with_local(
    local: Option<(WindowId, &HashMap<PaneId, crate::prod_shield::PaneEnv>)>,
    panes: &[PaneId],
    cx: &App,
) -> HashMap<PaneId, crate::prod_shield::PaneEnv> {
    let mut out = HashMap::with_capacity(panes.len());
    let local_id = local.map(|(w, _)| w);
    if let Some((_, map)) = local {
        for &p in panes {
            if let Some(env) = map.get(&p) {
                out.insert(p, env.clone());
            }
        }
    }
    if out.len() == panes.len() {
        return out;
    }
    for (id, _, root) in live_windows(cx) {
        if local_id == Some(id) {
            continue;
        }
        let Some(r) = root.upgrade() else {
            continue;
        };
        let root_ref = r.read(cx);
        for &p in panes {
            if !out.contains_key(&p)
                && let Some(env) = root_ref.pane_env_public(p, cx)
            {
                out.insert(p, env);
            }
        }
        if out.len() == panes.len() {
            break;
        }
    }
    out
}

/// Inspect the current prompt line of every Production broadcast receiver in other windows
/// (each receiver enforces its own `!observe && !input_hidden() && !ALT_SCREEN` safety invariant).
pub fn inspect_other_window_prod_receivers(
    excluding: WindowId,
    prod_receivers: &[PaneId],
    custom_rules: &[String],
    cx: &App,
) -> Option<(PaneId, String, crate::prod_shield::FirewallHit)> {
    if prod_receivers.is_empty() {
        return None;
    }
    for (id, _, root) in live_windows(cx) {
        if id == excluding {
            continue;
        }
        let Some(r) = root.upgrade() else {
            continue;
        };
        if let Some(hit) = r
            .read(cx)
            .inspect_local_prod_receivers(prod_receivers, custom_rules, cx)
        {
            return Some(hit);
        }
    }
    None
}

// ---------------------------------------------------------------- Fleet Diff cross-window hub

/// Add a finished round that was not a broadcast (a multi-host run). False while a broadcast's
/// round is still open.
pub fn push_finished_fleet_round(round: crate::ui::fleet_diff::FleetRound, cx: &mut App) -> bool {
    ensure_runtime(cx);
    let added = cx
        .update_global::<AppRuntime, _>(|rt, _| rt.fleet_diff.push_finished_round(round).is_some());
    if added {
        cx.defer(|cx| notify_all_windows_excluding(None, cx));
    }
    added
}

fn notify_all_windows_excluding(excluding: Option<WindowId>, cx: &mut App) {
    for (id, handle, _) in live_windows(cx) {
        if excluding == Some(id) {
            continue;
        }
        let _ = handle.update(cx, |view, window, cx| {
            if let Ok(root) = view.downcast::<Root>() {
                root.update(cx, |r, cx| r.on_fleet_state_changed(excluding, window, cx));
            }
        });
    }
}

/// Read the app-global [`crate::ui::fleet_diff::FleetDiffStore`] without cloning it.
pub fn with_fleet_diff<R>(
    cx: &App,
    f: impl FnOnce(&crate::ui::fleet_diff::FleetDiffStore) -> R,
) -> Option<R> {
    cx.try_global::<AppRuntime>().map(|rt| f(&rt.fleet_diff))
}

/// O(1) cached check for whether `pane_id` is currently flagged as an outlier in the latest round.
pub fn fleet_is_outlier(pane_id: PaneId, cx: &App) -> bool {
    cx.try_global::<AppRuntime>()
        .is_some_and(|rt| rt.fleet_diff.is_latest_outlier(pane_id))
}

/// O(1) cached summary badge `(badge_text, is_alert)` for the broadcast bar pill.
pub fn fleet_latest_summary_badge(cx: &App) -> Option<(String, bool)> {
    cx.try_global::<AppRuntime>().and_then(|rt| {
        rt.fleet_diff
            .latest_summary_ref()
            .map(|s| (s.badge_text.clone(), s.has_outliers || s.is_split))
    })
}

/// Whether `pane_id` still needs `fleet_capture_armed` for an in-flight Fleet Diff round.
pub fn fleet_pane_needs_capture(pane_id: PaneId, cx: &App) -> bool {
    cx.try_global::<AppRuntime>()
        .is_some_and(|rt| rt.fleet_diff.pane_needs_capture(pane_id))
}

/// Collect `PaneInit` + buffered replay marks for `panes` across all open windows without
/// re-entrantly touching `local_window`'s `Root`.
pub fn fleet_collect_pane_inits_with_local(
    local_window: WindowId,
    mut local_inits: HashMap<
        PaneId,
        (
            crate::ui::fleet_diff::PaneInit,
            Vec<(u64, crate::ui::fleet_diff::FleetMarkEvent)>,
        ),
    >,
    panes: &[PaneId],
    multiline: bool,
    cx: &mut App,
) -> Vec<(
    crate::ui::fleet_diff::PaneInit,
    Vec<(u64, crate::ui::fleet_diff::FleetMarkEvent)>,
)> {
    let mut remote_needed: Vec<PaneId> = panes
        .iter()
        .copied()
        .filter(|p| !local_inits.contains_key(p))
        .collect();
    if !remote_needed.is_empty() {
        for (id, handle, _) in live_windows(cx) {
            if id == local_window || remote_needed.is_empty() {
                continue;
            }
            let mut found = Vec::new();
            let _ = handle.update(cx, |view, _, cx| {
                if let Ok(root) = view.downcast::<Root>() {
                    root.update(cx, |r, cx| {
                        for &pid in &remote_needed {
                            if let Some(entry) = r.fleet_pane_init_public(pid, multiline, cx) {
                                found.push((pid, entry));
                            }
                        }
                    });
                }
            });
            for (pid, entry) in found {
                local_inits.insert(pid, entry);
            }
            remote_needed.retain(|p| !local_inits.contains_key(p));
        }
    }
    let mut out = Vec::with_capacity(panes.len());
    for &pid in panes {
        if let Some(entry) = local_inits.remove(&pid) {
            out.push(entry);
        }
    }
    out
}

/// Open a new Fleet Diff round in `AppRuntime` and idempotently replay any buffered marks that
/// arrived before the round was created (e.g. fast local shells).
#[allow(clippy::too_many_arguments)]
pub fn fleet_open_round_with_local(
    caller: WindowId,
    source_pane: PaneId,
    scope: broadcast::Scope,
    command_hint: &str,
    started_ms: u64,
    panes_with_replay: Vec<(
        crate::ui::fleet_diff::PaneInit,
        Vec<(u64, crate::ui::fleet_diff::FleetMarkEvent)>,
    )>,
    cx: &mut App,
) -> u64 {
    ensure_runtime(cx);
    let mut inits = Vec::with_capacity(panes_with_replay.len());
    let mut replays = Vec::new();
    for (init, marks) in panes_with_replay {
        let pid = init.pane_id;
        inits.push(init);
        if !marks.is_empty() {
            replays.push((pid, marks));
        }
    }
    let round_id = cx.update_global::<AppRuntime, _>(|rt, _| {
        let id = rt
            .fleet_diff
            .open_round(source_pane, scope, command_hint, started_ms, inits);
        for (pid, marks) in replays {
            for (tok, ev) in marks {
                rt.fleet_diff.apply_mark(pid, tok, ev);
            }
        }
        id
    });
    notify_all_windows_excluding(Some(caller), cx);
    round_id
}

/// Apply one OSC 133 `FleetMarkEvent` to `AppRuntime::fleet_diff`.
/// Returns `(changed, still_needs_capture)`.
pub fn fleet_apply_mark(
    caller: Option<WindowId>,
    pane_id: PaneId,
    session_token: u64,
    event: crate::ui::fleet_diff::FleetMarkEvent,
    cx: &mut App,
) -> (bool, bool) {
    if cx.try_global::<AppRuntime>().is_none() {
        return (false, false);
    }
    let (changed, needs_capture) = cx.update_global::<AppRuntime, _>(|rt, _| {
        let changed = rt.fleet_diff.apply_mark(pane_id, session_token, event);
        let needs = rt.fleet_diff.pane_needs_capture(pane_id);
        (changed, needs)
    });
    if changed {
        notify_all_windows_excluding(caller, cx);
    }
    (changed, needs_capture)
}

/// Handle a pane closing or disconnecting: scrub Private pane output across all rounds and mark
/// active pending/running entries as disconnected.
pub fn fleet_pane_ended(
    caller: Option<WindowId>,
    pane_id: PaneId,
    scrub_private: bool,
    cx: &mut App,
) {
    if cx.try_global::<AppRuntime>().is_none() {
        return;
    }
    let changed = cx.update_global::<AppRuntime, _>(|rt, _| {
        rt.fleet_diff.handle_pane_ended(pane_id, scrub_private)
    });
    if changed {
        notify_all_windows_excluding(caller, cx);
    }
}

/// Update Fleet Diff normalization options app-wide and notify all windows.
pub fn fleet_set_norm_options(
    caller: Option<WindowId>,
    opts: crate::ui::fleet_diff::NormOptions,
    cx: &mut App,
) {
    ensure_runtime(cx);
    let changed = cx.update_global::<AppRuntime, _>(|rt, _| rt.fleet_diff.set_norm_options(opts));
    if changed {
        notify_all_windows_excluding(caller, cx);
    }
}

/// Make `pane_id` the baseline of round `round_id`, or clear that when it already is: decided
/// on the round as it is now, so a click drawn from an older frame cannot set it twice.
pub fn fleet_toggle_baseline_override(
    caller: Option<WindowId>,
    round_id: u64,
    pane_id: PaneId,
    cx: &mut App,
) {
    ensure_runtime(cx);
    let changed = cx.update_global::<AppRuntime, _>(|rt, _| {
        rt.fleet_diff.toggle_baseline_override(round_id, pane_id)
    });
    if changed {
        notify_all_windows_excluding(caller, cx);
    }
}

/// Clear all recorded Fleet Diff rounds, disarm capture in other windows, and notify all windows.
pub fn fleet_clear(caller: Option<WindowId>, cx: &mut App) {
    if cx.try_global::<AppRuntime>().is_none() {
        return;
    }
    cx.update_global::<AppRuntime, _>(|rt, _| rt.fleet_diff.clear());
    sync_all_broadcast_views(caller, cx);
    notify_all_windows_excluding(caller, cx);
}

/// Focus `pane_id` in another open OS window (the caller handles its own local window directly to
/// avoid re-entrancy). Returns `true` if another window owned and focused `pane_id`.
pub fn focus_pane_across_windows(local_window: WindowId, pane_id: PaneId, cx: &mut App) -> bool {
    for (id, handle, _) in live_windows(cx) {
        if id == local_window {
            continue;
        }
        let mut focused = false;
        let _ = handle.update(cx, |view, window, cx| {
            if let Ok(root) = view.downcast::<Root>() {
                focused = root.update(cx, |r, cx| r.focus_pane_public(pane_id, window, cx));
                if focused {
                    window.activate_window();
                }
            }
        });
        if focused {
            return true;
        }
    }
    false
}

/// Total unfinished SFTP + in-band transfers across all open windows.
/// When `local` is `Some((win, count))`, uses `count` directly for `win` without re-reading its `Root`.
pub fn active_transfers_across_windows_with_local(
    local: Option<(WindowId, crate::transfers_view::TransferCounts)>,
    cx: &App,
) -> crate::transfers_view::TransferCounts {
    let mut total = crate::transfers_view::TransferCounts::default();
    let mut saw_local = false;
    for (id, _, root) in live_windows(cx) {
        if let Some((local_id, local_count)) = local
            && id == local_id
        {
            total = total.plus(local_count);
            saw_local = true;
        } else if let Some(r) = root.upgrade() {
            total = total.plus(r.read(cx).unified_active_transfers_public(cx));
        }
    }
    if !saw_local && let Some((_, local_count)) = local {
        total = total.plus(local_count);
    }
    total
}

/// Collect live SFTP and in-band transfer rows across all open windows.
/// When `local` is `Some((win, rows))`, uses `rows` directly for `win` without re-reading its `Root`.
pub fn collect_live_transfers_across_windows_with_local(
    local: Option<(WindowId, Vec<crate::transfers_view::UnifiedTransferRow>)>,
    cx: &App,
) -> Vec<crate::transfers_view::UnifiedTransferRow> {
    let mut out = Vec::new();
    let mut local = local;
    for (id, _, root) in live_windows(cx) {
        if local.as_ref().is_some_and(|(lid, _)| *lid == id) {
            if let Some((_, rows)) = local.take() {
                out.extend(rows);
            }
        } else if let Some(r) = root.upgrade() {
            out.extend(r.read(cx).collect_live_transfers(cx));
        }
    }
    if let Some((_, rows)) = local {
        out.extend(rows);
    }
    out
}

/// Collect live SFTP and in-band transfer rows across all open windows so a Transfers modal open
/// in any window sees live controls for transfers running in every window.
pub fn collect_live_transfers_across_windows(
    cx: &App,
) -> Vec<crate::transfers_view::UnifiedTransferRow> {
    collect_live_transfers_across_windows_with_local(None, cx)
}

pub fn echo_off_for_pane_excluding(excluding: Option<WindowId>, pane_id: PaneId, cx: &App) -> bool {
    for (id, _, root) in live_windows(cx) {
        if excluding == Some(id) {
            continue;
        }
        if let Some(r) = root.upgrade()
            && let Some(h) = r.read(cx).pane_echo_off_public(pane_id, cx)
        {
            return h;
        }
    }
    false
}

pub fn pane_input_hidden_any_excluding(
    excluding: Option<WindowId>,
    pane_id: PaneId,
    cx: &App,
) -> bool {
    for (id, _, root) in live_windows(cx) {
        if excluding == Some(id) {
            continue;
        }
        if let Some(r) = root.upgrade()
            && let Some(h) = r.read(cx).pane_input_hidden_public(pane_id, cx)
        {
            return h;
        }
    }
    false
}

pub fn quick_gate_any_excluding(
    excluding: Option<WindowId>,
    pane_id: PaneId,
    cx: &App,
) -> crate::quick_run::Gate {
    for (id, _, root) in live_windows(cx) {
        if excluding == Some(id) {
            continue;
        }
        if let Some(r) = root.upgrade()
            && let Some(g) = r.read(cx).quick_gate_public(pane_id, cx)
        {
            return g;
        }
    }
    crate::quick_run::Gate::NotAtTerminal
}

pub fn deliver_typed_to_panes(
    excluding: Option<WindowId>,
    ids: &[PaneId],
    typed: &crate::view::Typed,
    cx: &mut App,
) {
    for (id, handle, _) in live_windows(cx) {
        if excluding == Some(id) {
            continue;
        }
        let _ = handle.update(cx, |view, _, cx| {
            if let Ok(root) = view.downcast::<Root>() {
                root.update(cx, |r, cx| r.deliver_typed_to_local(ids, typed, cx));
            }
        });
    }
}

pub fn paste_into_panes(
    excluding: Option<WindowId>,
    ids: &[PaneId],
    text: &str,
    cx: &mut App,
) -> usize {
    let mut done = 0;
    for (id, handle, _) in live_windows(cx) {
        if excluding == Some(id) {
            continue;
        }
        if let Ok(n) = handle.update(cx, |view, _, cx| {
            view.downcast::<Root>()
                .map(|r| r.update(cx, |r, cx| r.paste_into_local(ids, text, cx)))
                .unwrap_or(0)
        }) {
            done += n;
        }
    }
    done
}

pub fn run_quick_in_panes(
    excluding: Option<WindowId>,
    ids: &[PaneId],
    text: &str,
    enter: bool,
    cx: &mut App,
) {
    for (id, handle, _) in live_windows(cx) {
        if excluding == Some(id) {
            continue;
        }
        let _ = handle.update(cx, |view, _, cx| {
            if let Ok(root) = view.downcast::<Root>() {
                root.update(cx, |r, cx| r.run_quick_in_local(ids, text, enter, cx));
            }
        });
    }
}

/// All state migrated alongside a tab when transferring or tearing off between windows.
pub(crate) struct TabTransferBundle {
    pub(crate) detached: DetachedTab<crate::root::PaneState>,
    pub(crate) quick_saves: Vec<(PaneId, crate::quick_save::TakenEntry)>,
    pub(crate) asks: crate::root::MovedAsks,
    /// Files view places of its panes and the docked browsers that go along (`tab_move`).
    pub(crate) files: crate::root::MovedFiles,
}

// ---------------------------------------------------------------- watch-folder auto-sync

type RemoteStampPair = (u64, Option<i128>);

enum AutoRunOutcome {
    UpToDate {
        revision: u64,
        remote_stamp: Option<RemoteStampPair>,
    },
    Applied {
        outcome: nekoterm_store::sync::SyncOutcome,
        remote_stamp: Option<RemoteStampPair>,
        layouts: Option<Vec<nekoterm_store::layouts::SavedLayout>>,
        /// What the keyboard shortcuts the apply left look like (`keybinding_notes`).
        key_notes: Vec<String>,
    },
    Conflict {
        remote_revision: u64,
        conflict_count: usize,
        remote_stamp: Option<RemoteStampPair>,
    },
    /// Nothing applied: deletions, risk warnings or a first look at the file wait for the person.
    NeedsReview {
        remote_revision: u64,
        deletes: usize,
        risks: usize,
        pushes: usize,
        first_run: bool,
        remote_stamp: Option<RemoteStampPair>,
    },
    Attention(crate::sync_auto::AutoSyncAttention),
    Retry,
}

fn set_sync_auto_state(state: crate::sync_auto::AutoSyncState, cx: &mut App) {
    if cx
        .try_global::<crate::sync_auto::SyncAutoGlobal>()
        .is_none()
    {
        let mut g = crate::sync_auto::SyncAutoGlobal::default();
        g.set_state(state);
        cx.set_global(g);
        return;
    }
    let changed = cx
        .try_global::<crate::sync_auto::SyncAutoGlobal>()
        .is_some_and(|g| {
            g.state != state
                || matches!(&state, crate::sync_auto::AutoSyncState::Synced { revision, at_ms, note }
                    if g.last_synced.as_ref().is_none_or(|l| {
                        l.revision != *revision || l.at_ms != *at_ms || l.note != *note
                    }))
        });
    if changed {
        cx.update_global::<crate::sync_auto::SyncAutoGlobal, _>(|g, _| g.set_state(state));
    }
}

fn sync_auto_eligible_context(cx: &App) -> Option<(String, bool)> {
    let rt = cx.try_global::<AppRuntime>()?;
    if !matches!(
        rt.store_phase,
        StorePhase::Ready {
            temporary: false,
            ..
        }
    ) {
        return None;
    }
    if crate::sync_auto::env_blocks_auto_sync() {
        return None;
    }
    if !crate::sync_ui::sync_auto_sync_of(&rt.settings) {
        return None;
    }
    let path = crate::sync_ui::sync_path_of(&rt.settings);
    if path.is_empty() {
        return None;
    }
    let svc = app::services(cx)?;
    crate::sync_ui::state_dir_for(&svc)?;
    let unlocked = svc.store().lock_token().is_current();
    Some((path, unlocked))
}

fn stop_sync_auto_timers(cx: &mut App) {
    if cx.try_global::<AppRuntime>().is_some() {
        cx.update_global::<AppRuntime, _>(|rt, _| {
            rt.sync_auto_poll_task = None;
            rt.sync_auto_debounce_task = None;
            rt.sync_auto_settle_task = None;
        });
    }
}

fn stat_remote_file(
    path: &std::path::Path,
) -> Result<RemoteStampPair, nekoterm_store::sync::SyncError> {
    use nekoterm_store::sync::SyncError;
    let md = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(SyncError::RemoteNotFound);
        }
        Err(e) => {
            return Err(SyncError::InvalidFile(format!(
                "cannot inspect {}: {e}",
                path.display()
            )));
        }
    };
    if md.file_type().is_symlink() || !md.file_type().is_file() {
        return Err(SyncError::InvalidFile(
            "path must be a regular file, not a symlink or folder".into(),
        ));
    }
    let modified_ms = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i128);
    Ok((md.len(), modified_ms))
}

fn record_sync_dialog_opened(
    windows: &mut HashMap<WindowId, usize>,
    guard: &mut crate::sync_auto::AutoSyncGuard,
    window_id: WindowId,
) {
    *windows.entry(window_id).or_insert(0) += 1;
    guard.paused_by_dialog = true;
    guard.bump_generation();
}

fn record_sync_dialog_closed(
    windows: &mut HashMap<WindowId, usize>,
    guard: &mut crate::sync_auto::AutoSyncGuard,
    window_id: WindowId,
) -> bool {
    if let Some(count) = windows.get_mut(&window_id) {
        *count = count.saturating_sub(1);
        if *count == 0 {
            windows.remove(&window_id);
        }
    }
    let now_paused = !windows.is_empty();
    guard.paused_by_dialog = now_paused;
    !now_paused
}

fn record_sync_dialog_window_gone(
    windows: &mut HashMap<WindowId, usize>,
    guard: &mut crate::sync_auto::AutoSyncGuard,
    window_id: WindowId,
) -> bool {
    let was_paused = guard.paused_by_dialog;
    windows.remove(&window_id);
    let now_paused = !windows.is_empty();
    guard.paused_by_dialog = now_paused;
    was_paused && !now_paused
}

pub fn on_sync_dialog_opened(window_id: WindowId, cx: &mut App) {
    if cx.try_global::<AppRuntime>().is_none() {
        return;
    }
    cx.update_global::<AppRuntime, _>(|rt, _| {
        record_sync_dialog_opened(&mut rt.sync_dialog_windows, &mut rt.sync_auto, window_id);
        rt.sync_auto_poll_task = None;
        rt.sync_auto_debounce_task = None;
        rt.sync_auto_settle_task = None;
    });
    if sync_auto_eligible_context(cx).is_some() {
        set_sync_auto_state(crate::sync_auto::AutoSyncState::PausedForDialog, cx);
    }
}

pub fn on_sync_dialog_closed(window_id: WindowId, cx: &mut App) {
    if cx.try_global::<AppRuntime>().is_none() {
        return;
    }
    let resumed = cx.update_global::<AppRuntime, _>(|rt, _| {
        record_sync_dialog_closed(&mut rt.sync_dialog_windows, &mut rt.sync_auto, window_id)
            && rt.manual_apply_in_flight == 0
    });
    if resumed {
        sync_auto_reconcile(true, cx);
    }
}

pub fn on_manual_sync_started(cx: &mut App) -> u64 {
    if cx.try_global::<AppRuntime>().is_none() {
        return 0;
    }
    cx.update_global::<AppRuntime, _>(|rt, _| {
        rt.manual_apply_in_flight = rt.manual_apply_in_flight.saturating_add(1);
        rt.sync_auto.bump_generation();
        rt.sync_auto_poll_task = None;
        rt.sync_auto_debounce_task = None;
        rt.sync_auto_settle_task = None;
        rt.sync_auto.start_run()
    })
}

pub fn on_manual_sync_finished(cx: &mut App) {
    if cx.try_global::<AppRuntime>().is_none() {
        return;
    }
    let can_resume = cx.update_global::<AppRuntime, _>(|rt, _| {
        rt.manual_apply_in_flight = rt.manual_apply_in_flight.saturating_sub(1);
        rt.manual_apply_in_flight == 0 && !rt.sync_auto.paused_by_dialog
    });
    if can_resume {
        sync_auto_reconcile(false, cx);
    }
}

pub fn on_manual_sync_completed(
    path: &str,
    seq: u64,
    revision: u64,
    stamp: Option<RemoteStampPair>,
    cx: &mut App,
) {
    if cx.try_global::<AppRuntime>().is_none() {
        return;
    }
    let at_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let fresh = cx.update_global::<AppRuntime, _>(|rt, _| {
        // A run that started earlier than one that already completed for this file (overlapping
        // manual syncs) must not move the tracked stamp or revision backwards.
        if !rt.sync_auto.accept_completion(path, seq, Some(revision)) {
            return false;
        }
        rt.sync_auto.bump_generation();
        rt.sync_auto.clear_notifications();
        rt.sync_auto.mark_remote_synced_for_path(path, stamp);
        true
    });
    if !fresh {
        return;
    }
    if sync_auto_eligible_context(cx).is_some() {
        let paused = cx
            .try_global::<AppRuntime>()
            .is_some_and(|rt| rt.sync_auto.paused_by_dialog);
        if cx
            .try_global::<crate::sync_auto::SyncAutoGlobal>()
            .is_none()
        {
            cx.set_global(crate::sync_auto::SyncAutoGlobal::default());
        }
        // A Sync window that is still open keeps the "paused" state; the sync is recorded.
        cx.update_global::<crate::sync_auto::SyncAutoGlobal, _>(|g, _| {
            g.manual_completed(paused, revision, at_ms);
        });
    } else {
        set_sync_auto_state(crate::sync_auto::AutoSyncState::Idle, cx);
    }
}

pub fn on_sync_auto_settings_changed(cx: &mut App) {
    if cx.try_global::<AppRuntime>().is_none() {
        return;
    }
    cx.update_global::<AppRuntime, _>(|rt, _| {
        rt.sync_auto.bump_generation();
    });
    sync_auto_reconcile(true, cx);
}

pub fn on_sync_auto_vault_locked(cx: &mut App) {
    if cx.try_global::<AppRuntime>().is_none() {
        return;
    }
    cx.update_global::<AppRuntime, _>(|rt, _| {
        rt.sync_auto.bump_generation();
    });
    stop_sync_auto_timers(cx);
    if sync_auto_eligible_context(cx).is_some() {
        set_sync_auto_state(
            crate::sync_auto::AutoSyncState::NeedsAttention {
                reason: crate::sync_auto::AutoSyncAttention::VaultLocked,
            },
            cx,
        );
    } else {
        set_sync_auto_state(crate::sync_auto::AutoSyncState::Idle, cx);
    }
}

pub fn on_sync_auto_vault_unlocked(cx: &mut App) {
    if cx.try_global::<AppRuntime>().is_none() {
        return;
    }
    cx.update_global::<AppRuntime, _>(|rt, _| {
        rt.sync_auto.last_notified_attention = None;
    });
    sync_auto_reconcile(true, cx);
}

fn sync_auto_reconcile(run_initial: bool, cx: &mut App) {
    let Some((path, unlocked)) = sync_auto_eligible_context(cx) else {
        stop_sync_auto_timers(cx);
        set_sync_auto_state(crate::sync_auto::AutoSyncState::Idle, cx);
        return;
    };
    if !unlocked {
        stop_sync_auto_timers(cx);
        set_sync_auto_state(
            crate::sync_auto::AutoSyncState::NeedsAttention {
                reason: crate::sync_auto::AutoSyncAttention::VaultLocked,
            },
            cx,
        );
        return;
    }
    let dialog_open = cx
        .try_global::<AppRuntime>()
        .is_some_and(|rt| rt.sync_auto.paused_by_dialog);
    if dialog_open {
        stop_sync_auto_timers(cx);
        set_sync_auto_state(crate::sync_auto::AutoSyncState::PausedForDialog, cx);
        return;
    }
    // The Sync window closed: the "paused" state ends here, and a run is due however it closed
    // (also after a manual apply that failed, which asks for no run itself).
    let was_paused = cx
        .try_global::<crate::sync_auto::SyncAutoGlobal>()
        .is_some_and(|g| g.state == crate::sync_auto::AutoSyncState::PausedForDialog);
    if was_paused {
        let at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let rev = cx
            .try_global::<AppRuntime>()
            .and_then(|rt| rt.sync_auto.recorded_revision_for(&path));
        // The state the pause replaced (a conflict or a review stays visible).
        let state = cx.update_global::<crate::sync_auto::SyncAutoGlobal, _>(|g, _| {
            let fallback = g.restored_state(rev, at_ms);
            g.pause_ended(fallback)
        });
        set_sync_auto_state(state, cx);
    }
    ensure_sync_auto_poll_timer(cx);
    if crate::sync_auto::run_after_reconcile(run_initial, was_paused) {
        trigger_auto_sync_run(cx);
    }
}

fn on_local_store_changed_for_sync(cx: &mut App) {
    let Some((_, unlocked)) = sync_auto_eligible_context(cx) else {
        return;
    };
    if !unlocked {
        return;
    }
    let (paused, in_flight) = cx.try_global::<AppRuntime>().map_or((true, false), |rt| {
        (rt.sync_auto.paused_by_dialog, rt.sync_auto.worker_running)
    });
    if paused {
        return;
    }
    let now = Instant::now();
    cx.update_global::<AppRuntime, _>(|rt, _| {
        rt.sync_auto.mark_local_dirty(now);
        if in_flight {
            rt.sync_auto.pending_rerun = true;
        }
    });
    if !in_flight {
        schedule_sync_auto_debounce(cx);
    }
}

fn schedule_sync_auto_debounce(cx: &mut App) {
    if cx.try_global::<AppRuntime>().is_none() {
        return;
    }
    let epoch = cx.global::<AppRuntime>().sync_auto.generation;
    let task = cx.spawn(async move |cx| {
        cx.background_executor()
            .timer(crate::sync_auto::LOCAL_DEBOUNCE)
            .await;
        let _ = cx.update(|cx| {
            let Some(rt) = cx.try_global::<AppRuntime>() else {
                return;
            };
            if rt.sync_auto.generation != epoch {
                return;
            }
            let now = Instant::now();
            if rt.sync_auto.should_flush_local_dirty(now) {
                cx.update_global::<AppRuntime, _>(|rt, _| {
                    rt.sync_auto.local_dirty_since = None;
                });
                trigger_auto_sync_run(cx);
            } else if rt.sync_auto.local_dirty_since.is_some() {
                schedule_sync_auto_debounce(cx);
            }
        });
    });
    cx.update_global::<AppRuntime, _>(|rt, _| {
        rt.sync_auto_debounce_task = Some(task);
    });
}

fn ensure_sync_auto_poll_timer(cx: &mut App) {
    if cx.try_global::<AppRuntime>().is_none() {
        return;
    }
    if cx.global::<AppRuntime>().sync_auto_poll_task.is_some() {
        return;
    }
    let task = cx.spawn(async move |cx| {
        loop {
            cx.background_executor()
                .timer(crate::sync_auto::REMOTE_POLL_INTERVAL)
                .await;
            let req = cx.update(|cx| {
                let Some((path, unlocked)) = sync_auto_eligible_context(cx) else {
                    stop_sync_auto_timers(cx);
                    return None;
                };
                if !unlocked {
                    return None;
                }
                let rt = cx.try_global::<AppRuntime>()?;
                if !crate::sync_auto::should_auto_sync(
                    true,
                    true,
                    false,
                    rt.sync_auto.paused_by_dialog,
                    true,
                    rt.sync_auto.worker_running,
                    rt.manual_apply_in_flight,
                ) {
                    return None;
                }
                Some((path, rt.sync_auto.generation))
            });
            let Ok(Some((path, epoch))) = req else {
                if matches!(req, Ok(None)) {
                    let keep_looping = cx
                        .update(|cx| {
                            sync_auto_eligible_context(cx).is_some_and(|(_, unlocked)| unlocked)
                        })
                        .unwrap_or(false);
                    if !keep_looping {
                        break;
                    }
                } else {
                    break;
                }
                continue;
            };
            let stat_res = cx
                .background_executor()
                .spawn(async move { stat_remote_file(std::path::Path::new(&path)) })
                .await;
            let cont = cx.update(|cx| {
                if cx
                    .try_global::<AppRuntime>()
                    .is_none_or(|rt| rt.sync_auto.generation != epoch)
                {
                    return true;
                }
                handle_remote_poll_stat(stat_res, epoch, cx);
                true
            });
            if cont.is_err() {
                break;
            }
        }
    });
    cx.update_global::<AppRuntime, _>(|rt, _| {
        rt.sync_auto_poll_task = Some(task);
    });
}

fn schedule_sync_auto_settle(cx: &mut App) {
    if cx.try_global::<AppRuntime>().is_none() {
        return;
    }
    let epoch = cx.global::<AppRuntime>().sync_auto.generation;
    let task = cx.spawn(async move |cx| {
        cx.background_executor()
            .timer(crate::sync_auto::REMOTE_SETTLE_DELAY)
            .await;
        let req = cx.update(|cx| {
            let (path, unlocked) = sync_auto_eligible_context(cx)?;
            let rt = cx.try_global::<AppRuntime>()?;
            if rt.sync_auto.generation != epoch || !unlocked || rt.sync_auto.paused_by_dialog {
                return None;
            }
            Some(path)
        });
        let Ok(Some(path)) = req else {
            return;
        };
        let stat_res = cx
            .background_executor()
            .spawn(async move { stat_remote_file(std::path::Path::new(&path)) })
            .await;
        let _ = cx.update(|cx| {
            if cx
                .try_global::<AppRuntime>()
                .is_none_or(|rt| rt.sync_auto.generation != epoch)
            {
                return;
            }
            handle_remote_poll_stat(stat_res, epoch, cx);
        });
    });
    cx.update_global::<AppRuntime, _>(|rt, _| {
        rt.sync_auto_settle_task = Some(task);
    });
}

fn handle_remote_poll_stat(
    stat_res: Result<RemoteStampPair, nekoterm_store::sync::SyncError>,
    epoch: u64,
    cx: &mut App,
) {
    let Some(rt) = cx.try_global::<AppRuntime>() else {
        return;
    };
    if rt.sync_auto.generation != epoch
        || rt.sync_auto.paused_by_dialog
        || rt.sync_auto.worker_running
    {
        return;
    }
    match stat_res {
        Ok(stamp) => {
            let change =
                cx.update_global::<AppRuntime, _>(|rt, _| rt.sync_auto.observe_remote_stamp(stamp));
            match change {
                crate::sync_auto::RemoteChange::Unchanged => {}
                crate::sync_auto::RemoteChange::Settling => {
                    schedule_sync_auto_settle(cx);
                }
                crate::sync_auto::RemoteChange::Ready => {
                    trigger_auto_sync_run(cx);
                }
            }
        }
        Err(nekoterm_store::sync::SyncError::RemoteNotFound) => {
            let reason = crate::sync_auto::AutoSyncAttention::RemoteNotFound;
            let should_toast = cx.update_global::<AppRuntime, _>(|rt, _| {
                rt.sync_auto.last_remote_stamp = None;
                rt.sync_auto.pending_stamp = None;
                rt.sync_auto.take_attention_toast_needed(&reason)
            });
            let msg = reason.detail();
            set_sync_auto_state(
                crate::sync_auto::AutoSyncState::NeedsAttention { reason },
                cx,
            );
            if should_toast {
                toast_active_with_action(
                    ToastLevel::Warning,
                    msg,
                    crate::sync_auto::OPEN_SYNC_ACTION.into(),
                    cx,
                );
            }
        }
        Err(e) => {
            let (msg, _, _) = crate::sync_ui::describe_sync_error(&e);
            let reason = crate::sync_auto::AutoSyncAttention::Error(msg.clone());
            let should_toast = cx.update_global::<AppRuntime, _>(|rt, _| {
                rt.sync_auto.take_attention_toast_needed(&reason)
            });
            set_sync_auto_state(
                crate::sync_auto::AutoSyncState::NeedsAttention { reason },
                cx,
            );
            if should_toast {
                toast_active_with_action(
                    ToastLevel::Warning,
                    format!("Auto-sync paused: {msg}"),
                    crate::sync_auto::OPEN_SYNC_ACTION.into(),
                    cx,
                );
            }
        }
    }
}

fn trigger_auto_sync_run(cx: &mut App) {
    let Some((path, unlocked)) = sync_auto_eligible_context(cx) else {
        return;
    };
    let Some(svc) = app::services(cx) else {
        return;
    };
    let Some(state_dir) = crate::sync_ui::state_dir_for(&svc) else {
        return;
    };
    let Some(rt) = cx.try_global::<AppRuntime>() else {
        return;
    };
    if !crate::sync_auto::should_auto_sync(
        true,
        true,
        false,
        rt.sync_auto.paused_by_dialog,
        unlocked,
        rt.sync_auto.worker_running,
        rt.manual_apply_in_flight,
    ) {
        return;
    }
    let (epoch, seq) = cx.update_global::<AppRuntime, _>(|rt, _| {
        rt.sync_auto.local_dirty_since = None;
        rt.sync_auto.pending_rerun = false;
        (rt.sync_auto.begin_worker(), rt.sync_auto.start_run())
    });
    set_sync_auto_state(crate::sync_auto::AutoSyncState::Syncing, cx);

    let kdf = if cfg!(test) {
        nekoterm_store::crypto::KdfParams::weak_for_tests()
    } else {
        nekoterm_store::crypto::KdfParams::default()
    };

    let worker_path = path.clone();
    cx.spawn(async move |cx| {
        let out = cx
            .background_executor()
            .spawn(async move { run_auto_sync_worker(&svc, &worker_path, &state_dir, kdf) })
            .await;

        let _ = cx.update(|cx| {
            // The worker is over whatever happened to its generation; only then is another allowed.
            let current = cx.try_global::<AppRuntime>().is_some()
                && cx.update_global::<AppRuntime, _>(|rt, _| rt.sync_auto.finish_worker(epoch));
            if current {
                finish_auto_sync_run(&path, seq, out, cx);
            } else {
                finish_stale_auto_sync_run(&path, seq, out, cx);
            }
        });
    })
    .detach();
}

/// A worker finished after its generation was bumped (dialog opened, manual sync started, settings
/// changed). Its UI effects (state, toasts, retries) are dropped, but `apply_sync` already changed
/// the store and the remote file, so the bookkeeping that keeps both consistent still runs.
fn finish_stale_auto_sync_run(path: &str, seq: u64, out: AutoRunOutcome, cx: &mut App) {
    if let AutoRunOutcome::Applied {
        outcome,
        remote_stamp,
        layouts,
        key_notes,
    } = out
    {
        // The result of a run that was overtaken is still applied data: its deletions and
        // warnings are told once, like those of a current run.
        let note = crate::sync_auto::applied_note(&outcome, &key_notes);
        if let Some(n) = &note
            && applied_note_is_news(&note, cx)
        {
            toast_active_with_action(
                ToastLevel::Warning,
                applied_toast_text(outcome.revision, n),
                crate::sync_auto::OPEN_SYNC_ACTION.into(),
                cx,
            );
        }
        let at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let same_path = sync_auto_eligible_context(cx)
            .is_some_and(|(p, _)| crate::sync_auto::same_sync_path_str(&p, path));
        if same_path {
            let accepted = cx.update_global::<AppRuntime, _>(|rt, _| {
                if rt
                    .sync_auto
                    .accept_completion(path, seq, Some(outcome.revision))
                {
                    rt.sync_auto.mark_remote_synced_for_path(path, remote_stamp);
                    true
                } else {
                    false
                }
            });
            // The run was overtaken, so the state is not its to set; the sync happened all the
            // same, and the "Last synced" line says so.
            if accepted {
                if cx
                    .try_global::<crate::sync_auto::SyncAutoGlobal>()
                    .is_none()
                {
                    cx.set_global(crate::sync_auto::SyncAutoGlobal::default());
                }
                cx.update_global::<crate::sync_auto::SyncAutoGlobal, _>(|g, _| {
                    g.record_synced(outcome.revision, at_ms, note.clone());
                });
            }
        }
        if outcome.pulled + outcome.deleted_local > 0 {
            if let Some(lays) = layouts {
                update_runtime_layouts(lays, cx);
                broadcast_layouts_changed(None, cx);
            }
            reload_all(true, None, cx);
            broadcast_bookmarks_changed(cx);
        }
    }
    // Whatever stopped the worker from being current may be over by now; reconcile re-checks.
    let can_resume = cx
        .try_global::<AppRuntime>()
        .is_some_and(|rt| !rt.sync_auto.paused_by_dialog && rt.manual_apply_in_flight == 0);
    if can_resume {
        sync_auto_reconcile(true, cx);
    }
}

fn classify_store_error(err: &nekoterm_store::Error) -> crate::sync_auto::AutoSyncAttention {
    match err {
        nekoterm_store::Error::VaultLocked
        | nekoterm_store::Error::VaultNotInitialised
        | nekoterm_store::Error::VaultChanged => crate::sync_auto::AutoSyncAttention::VaultLocked,
        other => {
            crate::sync_auto::AutoSyncAttention::Error(crate::app::describe_store_error(other))
        }
    }
}

fn run_auto_sync_worker(
    svc: &app::Services,
    path_str: &str,
    state_dir: &std::path::Path,
    kdf: nekoterm_store::crypto::KdfParams,
) -> AutoRunOutcome {
    use crate::sync_auto::{AutoDecision, AutoSyncAttention, decide_auto_apply};
    use nekoterm_store::secrets::BackendState;
    use nekoterm_store::sync::{SyncOptions, apply_sync, prepare_sync, sync_passphrase_key};
    use zeroize::Zeroizing;

    if !svc.store().lock_token().is_current() {
        return AutoRunOutcome::Attention(AutoSyncAttention::VaultLocked);
    }
    let sec = match crate::sync_ui::open_secret_store(svc) {
        Ok(s) => s,
        Err(e) => return AutoRunOutcome::Attention(classify_store_error(&e)),
    };
    match sec.state() {
        Ok(BackendState::Ready) => {}
        Ok(BackendState::Locked | BackendState::NotInitialised) => {
            return AutoRunOutcome::Attention(AutoSyncAttention::VaultLocked);
        }
        Err(e) => return AutoRunOutcome::Attention(classify_store_error(&e)),
    }
    let pid = match svc.store().profile_id() {
        Ok(p) => p,
        Err(e) => return AutoRunOutcome::Attention(classify_store_error(&e)),
    };
    let key = sync_passphrase_key(&pid);
    let pass_secret = match sec.get(&key) {
        Ok(Some(s)) => s,
        Ok(None) => {
            // Where it is, without asking the keychain (this runs unattended).
            let loc = svc
                .store()
                .secret_location(&key, &*sec, None)
                .unwrap_or(nekoterm_store::secrets::SecretLocation::Nowhere);
            return AutoRunOutcome::Attention(AutoSyncAttention::NoRememberedPassphrase(
                sec.kind(),
                loc,
            ));
        }
        Err(e) => return AutoRunOutcome::Attention(classify_store_error(&e)),
    };
    if !svc.store().lock_token().is_current() {
        return AutoRunOutcome::Attention(AutoSyncAttention::VaultLocked);
    }
    let pass = Zeroizing::new(pass_secret.expose().to_string());
    drop(pass_secret);

    let sync_path = std::path::Path::new(path_str);
    let plan = match prepare_sync(
        svc.store(),
        &SyncOptions {
            sync_path,
            state_dir,
            passphrase: &pass,
            include_secrets: false,
            secret_store: None,
            kdf,
        },
    ) {
        Ok(p) => p,
        Err(e) => return map_auto_sync_error(e),
    };

    match decide_auto_apply(&plan, false) {
        AutoDecision::NeedsInitialSync => {
            AutoRunOutcome::Attention(AutoSyncAttention::RemoteNotFound)
        }
        AutoDecision::Conflict {
            count,
            remote_revision,
        } => AutoRunOutcome::Conflict {
            remote_revision,
            conflict_count: count,
            remote_stamp: stat_remote_file(sync_path).ok(),
        },
        AutoDecision::NeedsReview {
            deletes,
            risks,
            pushes,
            first_run,
            remote_revision,
        } => AutoRunOutcome::NeedsReview {
            remote_revision,
            deletes,
            risks,
            pushes,
            first_run,
            remote_stamp: stat_remote_file(sync_path).ok(),
        },
        AutoDecision::UpToDate => AutoRunOutcome::UpToDate {
            revision: plan
                .remote_header
                .as_ref()
                .map_or(plan.baseline_revision, |h| h.revision),
            remote_stamp: stat_remote_file(sync_path).ok(),
        },
        AutoDecision::Apply => {
            if !svc.store().lock_token().is_current() {
                return AutoRunOutcome::Attention(AutoSyncAttention::VaultLocked);
            }
            let key_notes = plan
                .keybindings_after()
                .as_ref()
                .map(crate::import_export::keybinding_notes)
                .unwrap_or_default();
            match apply_sync(svc.store(), &plan, &pass, None, None) {
                Ok(mut outcome) => {
                    if outcome.pulled + outcome.deleted_local > 0 {
                        // As the Sync window does: shortcut approvals whose binding the pull
                        // removed are dropped.
                        crate::sync_auto::prune_shortcut_trust_after_pull(
                            svc.store(),
                            &mut outcome,
                        );
                    }
                    let layouts = if outcome.pulled + outcome.deleted_local > 0 {
                        svc.store().list_layouts().ok()
                    } else {
                        None
                    };
                    AutoRunOutcome::Applied {
                        outcome,
                        remote_stamp: stat_remote_file(sync_path).ok(),
                        layouts,
                        key_notes,
                    }
                }
                Err(e) => map_auto_sync_error(e),
            }
        }
    }
}

fn map_auto_sync_error(err: nekoterm_store::sync::SyncError) -> AutoRunOutcome {
    use crate::sync_auto::AutoSyncAttention;
    use nekoterm_store::sync::SyncError;

    match err {
        SyncError::RemoteNotFound => AutoRunOutcome::Attention(AutoSyncAttention::RemoteNotFound),
        SyncError::WrongPassphrase => AutoRunOutcome::Attention(AutoSyncAttention::WrongPassphrase),
        SyncError::Tampered => AutoRunOutcome::Attention(AutoSyncAttention::Tampered),
        SyncError::Store(ref e) => AutoRunOutcome::Attention(classify_store_error(e)),
        SyncError::RemoteChangedDuringReview | SyncError::LocalChangedDuringReview => {
            AutoRunOutcome::Retry
        }
        other => {
            let (msg, _, _) = crate::sync_ui::describe_sync_error(&other);
            AutoRunOutcome::Attention(AutoSyncAttention::Error(msg))
        }
    }
}

/// The current worker's completion was rejected because a run that started later already
/// completed for this file. That run set the visible state; the worker only put `Syncing` there,
/// so put back `Synced` from the record (or `Idle` when the newest completion was a conflict).
fn restore_state_after_rejected_run(at_ms: i64, cx: &mut App) {
    let rev = cx
        .try_global::<AppRuntime>()
        .and_then(|rt| rt.sync_auto.recorded_revision());
    let state = cx
        .try_global::<crate::sync_auto::SyncAutoGlobal>()
        .map_or_else(
            || match rev {
                Some(revision) => crate::sync_auto::AutoSyncState::Synced {
                    revision,
                    at_ms,
                    note: None,
                },
                None => crate::sync_auto::AutoSyncState::Idle,
            },
            |g| g.restored_state(rev, at_ms),
        );
    set_sync_auto_state(state, cx);
}

/// Whether the note of an applied run says something the last finished sync did not.
fn applied_note_is_news(note: &Option<String>, cx: &App) -> bool {
    let prev = cx
        .try_global::<crate::sync_auto::SyncAutoGlobal>()
        .and_then(|g| g.last_synced.as_ref());
    crate::sync_auto::note_is_news(prev, note)
}

/// The toast for an unattended apply that deleted items or had warnings.
fn applied_toast_text(revision: u64, note: &str) -> String {
    format!("Auto-sync applied revision {revision}: {note}.")
}

fn finish_auto_sync_run(path: &str, seq: u64, out: AutoRunOutcome, cx: &mut App) {
    let at_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);

    let mut refresh_ui = false;
    let mut conflict_toast: Option<String> = None;
    let mut attention_toast: Option<String> = None;
    let mut pulled_layouts: Option<Vec<nekoterm_store::layouts::SavedLayout>> = None;

    match out {
        AutoRunOutcome::UpToDate {
            revision,
            remote_stamp,
        } => {
            let fresh = cx.update_global::<AppRuntime, _>(|rt, _| {
                if !rt.sync_auto.accept_completion(path, seq, Some(revision)) {
                    return false;
                }
                rt.sync_auto.clear_notifications();
                rt.sync_auto.mark_remote_synced_for_path(path, remote_stamp);
                true
            });
            if fresh {
                let state = cx.try_global::<crate::sync_auto::SyncAutoGlobal>().map_or(
                    crate::sync_auto::AutoSyncState::Synced {
                        revision,
                        at_ms,
                        note: None,
                    },
                    |g| g.up_to_date_state(revision, at_ms),
                );
                set_sync_auto_state(state, cx);
            } else {
                restore_state_after_rejected_run(at_ms, cx);
            }
        }
        AutoRunOutcome::Applied {
            outcome,
            remote_stamp,
            layouts,
            key_notes,
        } => {
            refresh_ui = outcome.pulled + outcome.deleted_local > 0;
            pulled_layouts = layouts;
            let note = crate::sync_auto::applied_note(&outcome, &key_notes);
            if let Some(n) = &note
                && applied_note_is_news(&note, cx)
            {
                conflict_toast = Some(applied_toast_text(outcome.revision, n));
            }
            let fresh = cx.update_global::<AppRuntime, _>(|rt, _| {
                if !rt
                    .sync_auto
                    .accept_completion(path, seq, Some(outcome.revision))
                {
                    return false;
                }
                rt.sync_auto.clear_notifications();
                rt.sync_auto.mark_remote_synced_for_path(path, remote_stamp);
                true
            });
            if fresh {
                set_sync_auto_state(
                    crate::sync_auto::AutoSyncState::Synced {
                        revision: outcome.revision,
                        at_ms,
                        note,
                    },
                    cx,
                );
            } else {
                restore_state_after_rejected_run(at_ms, cx);
            }
        }
        AutoRunOutcome::Conflict {
            remote_revision,
            conflict_count,
            remote_stamp,
        } => {
            let should_toast = cx.update_global::<AppRuntime, _>(|rt, _| {
                rt.sync_auto.pending_rerun = false;
                // A conflict completion is a completion like any other for ordering purposes.
                if !rt.sync_auto.accept_completion(path, seq, None) {
                    return None;
                }
                rt.sync_auto.mark_remote_synced_for_path(path, remote_stamp);
                Some(rt.sync_auto.take_conflict_toast_needed(remote_revision))
            });
            if should_toast.is_none() {
                restore_state_after_rejected_run(at_ms, cx);
            } else {
                set_sync_auto_state(
                    crate::sync_auto::AutoSyncState::Conflict {
                        remote_revision,
                        conflict_count,
                    },
                    cx,
                );
            }
            let should_toast = should_toast == Some(true);
            if should_toast {
                let s = if conflict_count == 1 { "" } else { "s" };
                conflict_toast = Some(format!(
                    "Auto-sync paused: {conflict_count} conflict{s} at revision {remote_revision}."
                ));
            }
        }
        AutoRunOutcome::NeedsReview {
            remote_revision,
            deletes,
            risks,
            pushes,
            first_run,
            remote_stamp,
        } => {
            // Handled like a conflict: nothing was applied, the run ends in a visible state.
            let should_toast = cx.update_global::<AppRuntime, _>(|rt, _| {
                rt.sync_auto.pending_rerun = false;
                if !rt.sync_auto.accept_completion(path, seq, None) {
                    return None;
                }
                rt.sync_auto.mark_remote_synced_for_path(path, remote_stamp);
                Some(rt.sync_auto.take_review_toast_needed(remote_revision))
            });
            if should_toast.is_none() {
                restore_state_after_rejected_run(at_ms, cx);
            } else {
                set_sync_auto_state(
                    crate::sync_auto::AutoSyncState::NeedsReview {
                        remote_revision,
                        deletes,
                        risks,
                        pushes,
                        first_run,
                    },
                    cx,
                );
            }
            if should_toast == Some(true) {
                conflict_toast = Some(crate::sync_auto::review_toast_text(
                    deletes,
                    risks,
                    pushes,
                    first_run,
                    remote_revision,
                ));
            }
        }
        AutoRunOutcome::Attention(reason) => {
            let should_toast = cx.update_global::<AppRuntime, _>(|rt, _| {
                rt.sync_auto.pending_rerun = false;
                rt.sync_auto.take_attention_toast_needed(&reason)
            });
            if should_toast {
                attention_toast = Some(reason.detail());
            }
            set_sync_auto_state(
                crate::sync_auto::AutoSyncState::NeedsAttention { reason },
                cx,
            );
        }
        AutoRunOutcome::Retry => {
            cx.update_global::<AppRuntime, _>(|rt, _| {
                rt.sync_auto.pending_rerun = true;
            });
        }
    }

    if refresh_ui {
        if let Some(lays) = pulled_layouts {
            update_runtime_layouts(lays, cx);
            broadcast_layouts_changed(None, cx);
        }
        reload_all(true, None, cx);
        broadcast_bookmarks_changed(cx);
    }
    if let Some(msg) = conflict_toast.or(attention_toast) {
        toast_active_with_action(
            ToastLevel::Warning,
            msg,
            crate::sync_auto::OPEN_SYNC_ACTION.into(),
            cx,
        );
    }

    let rerun = cx
        .try_global::<AppRuntime>()
        .is_some_and(|rt| rt.sync_auto.pending_rerun || rt.sync_auto.local_dirty_since.is_some());
    if rerun && sync_auto_eligible_context(cx).is_some_and(|(_, unlocked)| unlocked) {
        cx.update_global::<AppRuntime, _>(|rt, _| {
            rt.sync_auto.pending_rerun = false;
            if rt.sync_auto.local_dirty_since.is_none() {
                rt.sync_auto.mark_local_dirty(Instant::now());
            }
        });
        schedule_sync_auto_debounce(cx);
    }
}

/// Ledger ids that windows other than `excluding` are waiting to resume.
pub fn pending_resume_ids_in_other_windows(
    excluding: WindowId,
    cx: &App,
) -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::new();
    for (id, _, root) in live_windows(cx) {
        if id != excluding
            && let Some(r) = root.upgrade()
        {
            out.extend(r.read(cx).pending_resume_ids());
        }
    }
    out
}

/// Ledger ids any open window is waiting to resume.
pub fn pending_resume_ids_across_windows(cx: &App) -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::new();
    for (_, _, root) in live_windows(cx) {
        if let Some(r) = root.upgrade() {
            out.extend(r.read(cx).pending_resume_ids());
        }
    }
    out
}

/// Clear the finished transfers in the browsers of every window except `excluding`.
pub fn clear_finished_in_other_windows(excluding: WindowId, cx: &mut App) {
    for (id, handle, _) in live_windows(cx) {
        if id == excluding {
            continue;
        }
        let _ = handle.update(cx, |view, _, cx| {
            if let Ok(root) = view.downcast::<Root>() {
                root.update(cx, |r, cx| r.clear_finished_here(cx));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    /// Audit 2 G8 review: the first start's work goes to the oldest live window still waiting
    /// for it, whichever window hears first that the store opened.
    #[test]
    fn the_oldest_waiting_window_gets_the_start_work() {
        let order = [1u32, 2, 3];
        let all = |_: u32| true;
        assert!(gets_start_work(1, &order, all));
        assert!(!gets_start_work(2, &order, all), "1 is older and waiting");
        assert!(!gets_start_work(3, &order, all));
        // The oldest is not waiting (a window made for a moved tab): the next one gets it.
        let not_first = |id: u32| id != 1;
        assert!(gets_start_work(2, &order, not_first));
        // A window being made (not listed yet) is the youngest.
        assert!(!gets_start_work(9, &order, not_first));
        assert!(gets_start_work(9, &order, |_| false));
        assert!(gets_start_work(9, &[], all), "the very first window");
    }

    use super::*;

    /// Second review of item 14, finding 2: a panel write applies only its own change to what
    /// the store holds. An import changed the right side after the hub's last read; the write of
    /// a divider keeps it (it used to write the hub's whole value over it).
    #[test]
    fn a_panel_write_keeps_what_an_import_changed_meanwhile() {
        use crate::left_panel::{AppPanel, Docking, Floats, PanelMode, PanelWrite, Sides, View};
        let store = nekoterm_store::Store::open_in_memory().expect("store");
        let svc = Services::new(store.clone());
        let disk = AppPanel::new(
            Docking {
                sides: Sides {
                    left: Some(PanelMode::BOOKMARKS),
                    right: None,
                    bottom: None,
                },
                ..Docking::default()
            },
            Default::default(),
        );
        let put = |d: Docking| {
            store
                .update_settings(|st| {
                    for (k, v) in d.to_settings() {
                        match v {
                            Some(v) => {
                                st.extra.insert(k.to_string(), v);
                            }
                            None => {
                                st.extra.remove(k);
                            }
                        }
                    }
                })
                .expect("stored");
        };
        // The import: the right side shows History.
        let mut imported = disk.layout;
        imported.sides.right = Some(PanelMode::alone(View::Transfers));
        put(imported);
        let mut value = disk;
        value.layout.split = 0.42;
        let w = PanelWrite {
            seq: 1,
            value,
            disk,
            widths: [None, None],
            again: false,
        };
        let commit = std::sync::Mutex::new(0);
        write_panel(&svc, &commit, w, Floats::NONE).expect("written");
        let st = store.settings().expect("settings");
        let back = held_panel(&st, disk, Floats::NONE);
        assert_eq!(back.layout.sides, imported.sides, "the import stays");
        assert!(
            (back.layout.split - 0.42).abs() < 1e-6,
            "the write's change"
        );
    }

    #[test]
    fn registry_tracks_order_numbers_active_fallback_and_other_windows() {
        let mut reg = RegistryModel::default();
        let w1 = WindowId::from(1);
        let w2 = WindowId::from(2);
        let w3 = WindowId::from(3);

        assert_eq!(reg.register(w1, "alpha".into(), 2), 1);
        assert!(reg.is_last(w1));
        assert_eq!(reg.active(), Some(w1));

        assert_eq!(reg.register(w2, "beta".into(), 1), 2);
        assert!(!reg.is_last(w1));
        assert!(!reg.is_last(w2));
        assert_eq!(reg.active(), Some(w2));

        assert_eq!(reg.register(w3, "gamma".into(), 3), 3);
        reg.set_active(w1);
        assert_eq!(reg.active(), Some(w1));

        let others = reg.other_windows(w1);
        assert_eq!(others.len(), 2);
        assert_eq!(format_window_label(&others[0]), "Window 2 — beta");
        assert_eq!(format_window_label(&others[1]), "Window 3 — gamma (3 tabs)");

        // The OS title carries the number only while there is more than one window.
        assert_eq!(reg.title_number(w1), Some(1));
        assert_eq!(reg.title_number(w2), Some(2));
        assert_eq!(reg.title_number(WindowId::from(9)), None);

        reg.update_summary(w2, "prod".into(), 4);
        assert_eq!(
            format_window_label(reg.entry(w2).unwrap()),
            "Window 2 — prod (4 tabs)"
        );

        // Closing the active window falls back to the last remaining window.
        reg.unregister(w1);
        assert_eq!(reg.active(), Some(w3));
        assert_eq!(reg.count(), 2);

        reg.unregister(w3);
        assert!(reg.is_last(w2));
        assert_eq!(reg.title_number(w2), None, "a lone window is not numbered");
        assert_eq!(reg.active(), Some(w2));

        reg.unregister(w2);
        assert_eq!(reg.count(), 0);
        assert_eq!(reg.active(), None);
    }

    #[test]
    fn min_window_size_matches_constants() {
        assert_eq!(MIN_WINDOW_WIDTH, 640.0);
        assert_eq!(MIN_WINDOW_HEIGHT, 480.0);
        let min = min_window_size();
        assert_eq!(f32::from(min.width), 640.0);
        assert_eq!(f32::from(min.height), 480.0);
    }

    #[test]
    fn the_first_window_follows_the_screen_within_limits() {
        let wh = |s: gpui::Size<gpui::Pixels>| (f32::from(s.width), f32::from(s.height));
        // The end-to-end scripts' 1280 x 800 screen still gives the 1000 x 640 they look for.
        assert_eq!(
            wh(first_window_size(Some((1280.0, 800.0)))),
            (1000.0, 640.0)
        );
        assert_eq!(wh(first_window_size(None)), (1000.0, 640.0));
        assert_eq!(
            wh(first_window_size(Some((f32::NAN, 0.0)))),
            (1000.0, 640.0)
        );
        // A laptop screen of 1635 x 1090 logical pixels (200 % scale) gives three quarters.
        let (w, h) = wh(first_window_size(Some((1635.0, 1090.0))));
        assert!(
            (w - 1226.25).abs() < 0.01 && (h - 817.5).abs() < 0.01,
            "{w} x {h}"
        );
        // Capped on a large screen, never below the minimum.
        assert_eq!(
            wh(first_window_size(Some((3840.0, 2160.0)))),
            (1600.0, 1000.0)
        );
        // A short screen keeps room for the taskbar.
        assert_eq!(wh(first_window_size(Some((900.0, 600.0)))), (900.0, 552.0));
        assert_eq!(
            wh(first_window_size(Some((1024.0, 600.0)))),
            (1000.0, 552.0)
        );
        assert_eq!(
            wh(first_window_size(Some((500.0, 400.0)))),
            (MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT)
        );
    }

    #[test]
    fn clamp_window_size_enforces_minimum_and_preserves_larger() {
        assert_eq!(
            clamp_window_size(size(px(320.0), px(200.0))),
            min_window_size()
        );
        assert_eq!(
            clamp_window_size(size(px(-100.0), px(0.0))),
            min_window_size()
        );
        assert_eq!(
            clamp_window_size(size(px(f32::NAN), px(f32::INFINITY))),
            min_window_size()
        );
        assert_eq!(
            clamp_window_size(size(px(640.0), px(480.0))),
            size(px(640.0), px(480.0))
        );
        assert_eq!(
            clamp_window_size(size(px(820.0), px(300.0))),
            size(px(820.0), px(480.0))
        );
        assert_eq!(
            clamp_window_size(size(px(500.0), px(720.0))),
            size(px(640.0), px(720.0))
        );
        assert_eq!(
            clamp_window_size(size(px(1200.0), px(800.0))),
            size(px(1200.0), px(800.0))
        );
    }

    #[test]
    fn map_auto_sync_error_maps_vault_lock_states_quietly_and_uses_friendly_store_errors() {
        use crate::sync_auto::AutoSyncAttention;
        use nekoterm_store::Error;
        use nekoterm_store::sync::SyncError;

        for e in [
            Error::VaultLocked,
            Error::VaultNotInitialised,
            Error::VaultChanged,
        ] {
            match map_auto_sync_error(SyncError::Store(e)) {
                AutoRunOutcome::Attention(reason) => {
                    assert_eq!(reason, AutoSyncAttention::VaultLocked);
                    assert!(!reason.should_toast());
                }
                _ => panic!("expected quiet VaultLocked attention"),
            }
        }

        match map_auto_sync_error(SyncError::Store(Error::KeychainNotAnswering)) {
            AutoRunOutcome::Attention(AutoSyncAttention::Error(msg)) => {
                assert_eq!(
                    msg,
                    crate::app::describe_store_error(&Error::KeychainNotAnswering)
                );
            }
            _ => panic!("expected friendly store error attention"),
        }
    }

    #[test]
    fn per_window_sync_dialog_refcount_tracks_stacked_dialogs_and_window_close() {
        let mut windows = HashMap::new();
        let mut guard = crate::sync_auto::AutoSyncGuard::default();
        let w1 = WindowId::from(10);
        let w2 = WindowId::from(20);

        record_sync_dialog_opened(&mut windows, &mut guard, w1);
        record_sync_dialog_opened(&mut windows, &mut guard, w1);
        assert!(guard.paused_by_dialog);
        assert_eq!(windows.get(&w1), Some(&2));

        // First close on w1 still leaves one Sync dialog open there -> remains paused.
        assert!(!record_sync_dialog_closed(&mut windows, &mut guard, w1));
        assert!(guard.paused_by_dialog);
        assert_eq!(windows.get(&w1), Some(&1));

        // Opening in w2 and closing w1's second dialog still stays paused until w2 closes.
        record_sync_dialog_opened(&mut windows, &mut guard, w2);
        assert!(!record_sync_dialog_closed(&mut windows, &mut guard, w1));
        assert!(guard.paused_by_dialog);
        assert!(!windows.contains_key(&w1));

        // Force-closing w2 drops its entire refcount and resumes auto-sync.
        record_sync_dialog_opened(&mut windows, &mut guard, w2);
        assert!(record_sync_dialog_window_gone(&mut windows, &mut guard, w2));
        assert!(!guard.paused_by_dialog);
        assert!(windows.is_empty());
    }
}

#[cfg(all(test, not(windows)))]
mod gpui_tests {
    use super::*;
    use crate::actions::Action;
    use crate::ui::broadcast::Scope;
    use crate::ui::tiles::SplitDirection;
    use gpui::{TestAppContext, WindowHandle};

    fn setup_runtime(cx: &mut TestAppContext) -> Store {
        let store = Store::open_in_memory().expect("in-memory store");
        cx.update(|app| {
            init_for_test(store.clone(), app);
        });
        store
    }

    /// Audit 3 N2: `request_app_quit` opens the confirm for an unfinished transfer although
    /// "confirm on close" is off, and quits at once when nothing is unfinished.
    #[gpui::test]
    fn quit_with_an_unfinished_transfer_opens_the_confirm_whatever_confirm_on_close_says(
        cx: &mut TestAppContext,
    ) {
        let _store = setup_runtime(cx);
        let h = open_win(cx);
        cx.update(|app| {
            app.update_global::<AppRuntime, _>(|rt, _| {
                let mut s = (*rt.settings).clone();
                s.confirm_on_close = false;
                rt.settings = std::sync::Arc::new(s);
            });
        });
        let wid = cx.update(|app| h.entity(app).expect("root").read(app).window_id_for_test());
        cx.update(|app| {
            h.entity(app)
                .expect("root")
                .update(app, |r, _| r.queue_drop_upload_for_test());
            request_app_quit(false, wid, app);
        });
        cx.run_until_parked();
        cx.update(|app| {
            assert_eq!(
                h.entity(app)
                    .expect("root")
                    .read(app)
                    .modal_count_for_test(),
                1,
                "the quit confirm is open"
            );
        });
    }

    /// A folder kept on window close with its marker, in a temporary place.
    fn kept_folder_with_marker() -> (tempfile::TempDir, std::path::PathBuf) {
        let tmp = tempfile::tempdir().expect("temp dir");
        let dir = tmp.path().join("edit-kept").join("2026-01-01-000000");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(crate::files::edit::UNANNOUNCED_NAME), b"").unwrap();
        (tmp, dir)
    }

    fn toasts_of(h: &WindowHandle<Root>, cx: &mut TestAppContext) -> Vec<String> {
        cx.update(|app| {
            h.entity(app)
                .expect("root")
                .read(app)
                .toast_texts_for_test()
        })
    }

    /// Review of item 7: a window that closes with unsent edits kept says so in another window
    /// (one that is not closing) and then clears the folder's marker.
    #[gpui::test]
    fn a_closing_window_announces_its_kept_folder_in_another_window(cx: &mut TestAppContext) {
        setup_runtime(cx);
        let closing = open_win(cx);
        let other = open_win(cx);
        let (_tmp, dir) = kept_folder_with_marker();
        cx.update(|app| {
            closing
                .entity(app)
                .expect("root")
                .update(app, |r, _| r.set_closing_for_test());
            announce_kept_on_close("Kept an edit.".into(), dir.clone(), app);
        });
        cx.run_until_parked();
        assert!(
            toasts_of(&other, cx)
                .iter()
                .any(|t| t.contains("Kept an edit."))
        );
        assert!(
            toasts_of(&closing, cx).is_empty(),
            "not in the window that goes"
        );
        assert!(!dir.join(crate::files::edit::UNANNOUNCED_NAME).exists());
    }

    /// With no other window, or while the app quits, nothing is said and the marker stays for the
    /// next start.
    #[gpui::test]
    fn a_kept_folder_nobody_could_be_told_about_keeps_its_marker(cx: &mut TestAppContext) {
        setup_runtime(cx);
        let only = open_win(cx);
        let (_tmp, dir) = kept_folder_with_marker();
        cx.update(|app| {
            only.entity(app)
                .expect("root")
                .update(app, |r, _| r.set_closing_for_test());
            announce_kept_on_close("Kept an edit.".into(), dir.clone(), app);
        });
        cx.run_until_parked();
        assert!(toasts_of(&only, cx).is_empty());
        assert!(
            dir.join(crate::files::edit::UNANNOUNCED_NAME).exists(),
            "single window"
        );
        // Two windows, but the app is quitting: the other would go a moment later.
        let other = open_win(cx);
        cx.update(|app| {
            app.global::<AppRuntime>().quit.begin_for_test();
            announce_kept_on_close("Kept an edit.".into(), dir.clone(), app);
        });
        cx.run_until_parked();
        assert!(toasts_of(&other, cx).is_empty());
        assert!(
            dir.join(crate::files::edit::UNANNOUNCED_NAME).exists(),
            "quitting"
        );
    }

    fn open_win(cx: &mut TestAppContext) -> WindowHandle<Root> {
        let h = cx
            .update(|app| open_new_window(Vec::new(), app))
            .expect("open window");
        cx.run_until_parked();
        h
    }

    /// Review findings 2 and 6 of item 14. A restored window whose place meets no display opens
    /// as a new window does, on a display, never at the raw place. A restored window that sits
    /// at the rectangle fitted to a smaller display saves its stored place in both saves (the
    /// session's and the app-wide key) until it is moved or resized; once moved, the record is
    /// gone, also when it is sized back to the fitted rectangle.
    #[gpui::test]
    fn a_restored_window_is_on_a_display_and_its_fitted_record_has_one_owner(
        cx: &mut TestAppContext,
    ) {
        use crate::session_restore::SessionWindow;
        setup_runtime(cx);
        let open_at = |bounds: &str, cx: &mut TestAppContext| {
            let w = SessionWindow {
                active: 0,
                tabs: Vec::new(),
                bounds: Some(bounds.into()),
            };
            let h = cx
                .update(|app| open_new_window(vec![Initial::RestoredWindow(Box::new(w))], app))
                .expect("open window");
            cx.run_until_parked();
            h
        };
        let display = cx.update(|app| {
            crate::view_window::rect_of(app.primary_display().expect("a display").bounds())
        });
        let drawn_of = |h: WindowHandle<Root>, cx: &mut TestAppContext| {
            h.update(cx, |_, window, _| {
                crate::view_window::rect_of(window.bounds())
            })
            .expect("window")
        };
        let first = open_at("40,30,700,500", cx);
        let _ = first;
        // On no display.
        let lost = open_at("100000,100000,700,500", cx);
        let d = drawn_of(lost, cx);
        assert!(
            d.x >= display.x && d.x < display.x + display.w && d.y >= display.y,
            "{d:?} is on the display {display:?}"
        );
        // Too big: fitted. An extra window, active at quit: the app-wide key gets the stored
        // place, not the fitted rectangle.
        let big = format!("0,0,{},{}", display.w + 500.0, display.h + 400.0);
        let h = open_at(&big, cx);
        let fitted = drawn_of(h, cx);
        let _ = h.update(cx, |_, window, cx| {
            save_window_main_bounds_now(window, true, cx)
        });
        cx.update(|app| {
            let rt = app.global::<AppRuntime>();
            let v = rt.main_bounds.value.expect("saved");
            assert_eq!(v.to_text(), big, "the app-wide key keeps the stored place");
        });
        // Moved, then sized back to the fitted rectangle: the record is gone in both saves.
        let id = h.window_id();
        cx.update(|app| {
            let moved = crate::view_window::Rect {
                x: fitted.x + 10.0,
                ..fitted
            };
            cache_live_main_bounds(
                id,
                crate::main_bounds::MainWindowBounds::new(moved, false).unwrap(),
                app,
            );
            let back = crate::main_bounds::MainWindowBounds::new(fitted, false).unwrap();
            cache_live_main_bounds(id, back, app);
            let rt = app.global::<AppRuntime>();
            assert_eq!(
                session_place(rt, id),
                Some(back),
                "the session keeps where it is"
            );
        });
    }

    /// J1: a window of a restored session opens at its own place, fitted to the display as
    /// every restored window is (`resolve_opening_bounds`), and its session snapshot keeps that
    /// place (the stored one while it still has the fitted rectangle).
    #[gpui::test]
    fn a_restored_window_opens_at_its_own_place_and_keeps_it(cx: &mut TestAppContext) {
        use crate::session_restore::SessionWindow;
        setup_runtime(cx);
        let open_at = |bounds: &str, cx: &mut TestAppContext| {
            let w = SessionWindow {
                active: 0,
                tabs: Vec::new(),
                bounds: Some(bounds.into()),
            };
            let h = cx
                .update(|app| open_new_window(vec![Initial::RestoredWindow(Box::new(w))], app))
                .expect("open window");
            cx.run_until_parked();
            h
        };
        let display = cx.update(|app| {
            crate::view_window::rect_of(app.primary_display().expect("a display").bounds())
        });
        let place = crate::main_bounds::MainWindowBounds::parse("40,30,700,500").unwrap();
        let fits = crate::main_bounds::resolve_opening_bounds(Some(place), &[display])
            .expect("fits")
            .bounds
            .rect;
        let h = open_at("40,30,700,500", cx);
        let drawn = h
            .update(cx, |_, window, _| {
                crate::view_window::rect_of(window.bounds())
            })
            .expect("window");
        assert_eq!((drawn.x, drawn.y), (fits.x, fits.y));
        assert_eq!((drawn.w, drawn.h), (fits.w, fits.h));
        // Too big for the display: fitted, and its session place stays the stored one.
        let big = format!("0,0,{},{}", display.w + 500.0, display.h + 400.0);
        let h = open_at(&big, cx);
        let drawn = h
            .update(cx, |_, window, _| {
                crate::view_window::rect_of(window.bounds())
            })
            .expect("window");
        assert!(drawn.w <= display.w && drawn.h <= display.h, "{drawn:?}");
        let id = h.window_id();
        cx.update(|app| {
            let captured = crate::main_bounds::MainWindowBounds::new(drawn, false).unwrap();
            cache_live_main_bounds(id, captured, app);
            let rt = app.global::<AppRuntime>();
            let kept = session_place(rt, id).expect("a place");
            assert_eq!(kept.to_text(), big);
        });
    }

    #[gpui::test]
    fn two_windows_share_store_and_receive_global_settings_and_vault_lock(cx: &mut TestAppContext) {
        let store = setup_runtime(cx);
        let w1 = open_win(cx);
        let w2 = open_win(cx);

        cx.read(|app| {
            assert_eq!(window_count(app), 2);
            assert!(!is_last_window(w1.window_id(), app));
            assert!(!is_last_window(w2.window_id(), app));
            assert_eq!(other_windows(w1.window_id(), app).len(), 1);
            assert_eq!(other_windows(w2.window_id(), app).len(), 1);
            assert!(app::services(app).is_some());
        });

        // Settings update in store fans out to ALL open windows.
        store
            .update_settings(|s| {
                s.font_size = 19.0;
            })
            .expect("update settings");
        cx.update(|app| reload_all(true, None, app));
        cx.run_until_parked();

        cx.read(|app| {
            let r1 = w1.entity(app).expect("r1").read(app);
            let r2 = w2.entity(app).expect("r2").read(app);
            assert_eq!(r1.settings_for_test().font_size, 19.0);
            assert_eq!(r2.settings_for_test().font_size, 19.0);
        });

        // Locking the vault broadcasts to all windows and leaves modals/app intact.
        cx.update(|app| broadcast_vault_locked(Some("Vault locked".into()), app));
        cx.run_until_parked();
        cx.read(|app| {
            assert_eq!(window_count(app), 2);
        });

        // Closing non-last window 1 preserves window 2 and keeps the app running.
        let _ = w1.update(cx, |root, window, cx| {
            root.close_window_preserving_app(window, cx);
        });
        cx.update(prune_closed_windows);
        cx.run_until_parked();

        cx.read(|app| {
            assert_eq!(window_count(app), 1);
            assert!(!is_quitting(app));
            assert!(is_last_window(w2.window_id(), app));
            assert!(other_windows(w2.window_id(), app).is_empty());
        });
    }

    #[gpui::test]
    fn tab_tear_off_and_reattach_preserves_multi_pane_split_tree_and_subscriptions(
        cx: &mut TestAppContext,
    ) {
        let _store = setup_runtime(cx);
        let w1 = open_win(cx);
        let w1_id = w1.window_id();

        // Single tab cannot be torn off.
        let only_tab_id =
            cx.read(|app| w1.entity(app).expect("r1").read(app).tab_ids_for_test()[0]);
        assert!(!cx.update(|app| tear_off_tab_to_new_window(w1_id, only_tab_id, app)));
        assert_eq!(cx.read(window_count), 1);

        // Open a 2nd tab and split it horizontally so it holds 2 panes in a split layout.
        let _ = w1.update(cx, |root, window, cx| {
            root.run_action_for_test(Action::NewTab, window, cx);
            root.run_action_for_test(
                Action::SplitPaneLocal {
                    direction: SplitDirection::Right,
                },
                window,
                cx,
            );
        });
        cx.run_until_parked();

        let (tab2_id, tab2_panes) = cx.read(|app| {
            let r1 = w1.entity(app).expect("r1").read(app);
            let ids = r1.tab_ids_for_test();
            assert_eq!(ids.len(), 2);
            let t2 = ids[1];
            (t2, r1.tab_pane_ids_for_test(t2))
        });
        assert_eq!(tab2_panes.len(), 2, "tab 2 has a 2-pane split");

        // Tear off tab 2 into a new window.
        assert!(cx.update(|app| tear_off_tab_to_new_window(w1_id, tab2_id, app)));
        cx.run_until_parked();

        let w2_id = cx.read(|app| {
            assert_eq!(window_count(app), 2);
            let r1 = w1.entity(app).expect("r1").read(app);
            assert_eq!(r1.tab_ids_for_test(), vec![only_tab_id]);
            let others = other_windows(w1_id, app);
            assert_eq!(others.len(), 1);
            others[0].id
        });
        let w2_handle = cx
            .read(|app| {
                app.global::<AppRuntime>()
                    .windows
                    .get(&w2_id)
                    .map(|w| w.handle)
            })
            .expect("w2 handle");

        cx.read(|app| {
            let root2 = cx_root(&w2_handle, app);
            assert_eq!(root2.tab_ids_for_test(), vec![tab2_id]);
            assert_eq!(root2.tab_pane_ids_for_test(tab2_id), tab2_panes);
            assert!(
                root2.all_panes_subscribed_for_test(),
                "every transferred pane must be re-subscribed on destination Root"
            );
        });

        // Transfer tab 2 back to Window 1 at slot 0; Window 2 should close automatically because
        // that was its last tab, without quitting the app.
        assert!(cx.update(|app| transfer_tab_to_window(w2_id, tab2_id, w1_id, Some(0), None, app)));
        cx.update(prune_closed_windows);
        cx.run_until_parked();

        cx.read(|app| {
            assert_eq!(window_count(app), 1);
            assert!(!is_quitting(app));
            let r1 = w1.entity(app).expect("r1").read(app);
            assert_eq!(r1.tab_ids_for_test(), vec![tab2_id, only_tab_id]);
            assert_eq!(r1.tab_pane_ids_for_test(tab2_id), tab2_panes);
            assert!(r1.all_panes_subscribed_for_test());
        });
    }

    #[gpui::test]
    fn cross_window_broadcast_all_late_window_exclusion_window_close_and_stop(
        cx: &mut TestAppContext,
    ) {
        let _store = setup_runtime(cx);
        let w1 = open_win(cx);
        let w2 = open_win(cx);

        // Give w1 two panes (tab 1 split) and w2 one pane.
        let _ = w1.update(cx, |root, window, cx| {
            root.run_action_for_test(
                Action::SplitPaneLocal {
                    direction: SplitDirection::Right,
                },
                window,
                cx,
            );
        });
        cx.run_until_parked();

        let (p1_w1, p2_w1, p1_w2) = cx.read(|app| {
            let r1 = w1.entity(app).expect("r1").read(app).all_panes_public();
            let r2 = w2.entity(app).expect("r2").read(app).all_panes_public();
            assert_eq!(r1.len(), 2);
            assert_eq!(r2.len(), 1);
            (r1[0], r1[1], r2[0])
        });

        // Start Scope::All broadcast from Window 1.
        let _ = w1.update(cx, |root, window, cx| {
            root.run_action_for_test(Action::ToggleBroadcast { scope: Scope::All }, window, cx);
        });
        cx.run_until_parked();

        // Open a 3rd window AFTER broadcast started: it must NEVER join.
        let w3 = open_win(cx);
        let p1_w3 = cx.read(|app| {
            let bc = global_broadcast(app);
            assert!(bc.is_on());
            assert_eq!(bc.members(), &[p1_w1, p2_w1, p1_w2]);
            let r3_panes = w3.entity(app).expect("r3").read(app).all_panes_public();
            assert_eq!(r3_panes.len(), 1);
            assert!(!bc.participates(&r3_panes));
            r3_panes[0]
        });

        // Verify cross-window summary counts panes across windows.
        // Note: `SplitPaneLocal` made `p2_w1` the active pane in Window 1.
        cx.read(|app| {
            let bc = global_broadcast(app);
            let r1 = w1.entity(app).expect("r1").read(app);
            let sum1 = broadcast::summary_in_window(
                &bc,
                &r1.tab_pane_ids_for_test(r1.tab_ids_for_test()[0]),
                &r1.all_panes_public(),
                None,
                &eligible_panes_across_windows_with_local(None, app),
                Some(p2_w1),
            );
            assert_eq!(sum1.other_windows, 1);
            assert_eq!(sum1.receiving, 3);
        });

        // Stopping from Window 2 stops the broadcast started in Window 1.
        let _ = w2.update(cx, |root, window, cx| {
            root.run_action_for_test(Action::StopBroadcast, window, cx);
        });
        cx.run_until_parked();
        cx.read(|app| {
            assert!(!global_broadcast(app).is_on());
        });

        // Start Scope::All again, then type a hidden/password key in active pane `p2_w1` to
        // prune non-hidden receivers (`p1_w1`, `p1_w2`) and end the broadcast cleanly.
        let _ = w1.update(cx, |root, window, cx| {
            root.run_action_for_test(Action::ToggleBroadcast { scope: Scope::All }, window, cx);
        });
        cx.run_until_parked();
        let _ = w1.update(cx, |root, window, cx| {
            let hidden_key = crate::view::Typed::Text {
                text: "s".into(),
                hidden: true,
            };
            root.deliver_or_type_for_test(p2_w1, &hidden_key, window, cx);
        });
        cx.run_until_parked();
        cx.read(|app| {
            assert!(!global_broadcast(app).is_on());
        });

        // Start Scope::All again (with w1, w2, w3 open), then close Window 2: remaining panes in
        // Window 1 and Window 3 keep going!
        let _ = w1.update(cx, |root, window, cx| {
            root.run_action_for_test(Action::ToggleBroadcast { scope: Scope::All }, window, cx);
        });
        cx.run_until_parked();
        cx.read(|app| {
            let bc = global_broadcast(app);
            assert!(bc.is_on());
            assert_eq!(bc.members(), &[p1_w1, p2_w1, p1_w2, p1_w3]);
        });
        let _ = w2.update(cx, |root, window, cx| {
            root.close_window_preserving_app(window, cx);
        });
        cx.update(prune_closed_windows);
        cx.run_until_parked();

        cx.read(|app| {
            let bc = global_broadcast(app);
            assert!(bc.is_on());
            assert_eq!(bc.members(), &[p1_w1, p2_w1, p1_w3]);
        });

        // Stop from Window 3 stops globally across all windows.
        let _ = w3.update(cx, |root, window, cx| {
            root.run_action_for_test(Action::StopBroadcast, window, cx);
        });
        cx.run_until_parked();
        cx.read(|app| {
            assert!(!global_broadcast(app).is_on());
        });
    }

    #[gpui::test]
    fn scope_tab_broadcast_stops_cleanly_when_its_tab_tears_off(cx: &mut TestAppContext) {
        let _store = setup_runtime(cx);
        let w1 = open_win(cx);
        let w1_id = w1.window_id();

        // Create tab 2 with 2 split panes and start Scope::Tab broadcast on it.
        let _ = w1.update(cx, |root, window, cx| {
            root.run_action_for_test(Action::NewTab, window, cx);
            root.run_action_for_test(
                Action::SplitPaneLocal {
                    direction: SplitDirection::Right,
                },
                window,
                cx,
            );
            root.run_action_for_test(Action::ToggleBroadcast { scope: Scope::Tab }, window, cx);
        });
        cx.run_until_parked();

        let tab2_id = cx.read(|app| {
            let r1 = w1.entity(app).expect("r1").read(app);
            let ids = r1.tab_ids_for_test();
            assert!(r1.broadcast_seen_by_this_window_is_on_for_test(app));
            ids[1]
        });

        assert!(cx.update(|app| tear_off_tab_to_new_window(w1_id, tab2_id, app)));
        cx.run_until_parked();

        cx.read(|app| {
            let r1 = w1.entity(app).expect("r1").read(app);
            assert!(!r1.broadcast_seen_by_this_window_is_on_for_test(app));
            assert!(!global_broadcast(app).is_on());
        });
    }

    #[gpui::test]
    fn an_all_tabs_start_in_another_window_replaces_a_tab_broadcast_and_closing_the_owner_ends_it(
        cx: &mut TestAppContext,
    ) {
        let _store = setup_runtime(cx);
        let w1 = open_win(cx);
        let w2 = open_win(cx);
        let w1_id = w1.window_id();
        let w2_id = w2.window_id();

        // Window 1: a tab of two panes with "This tab" broadcast.
        let _ = w1.update(cx, |root, window, cx| {
            root.run_action_for_test(
                Action::SplitPaneLocal {
                    direction: SplitDirection::Right,
                },
                window,
                cx,
            );
            root.run_action_for_test(Action::ToggleBroadcast { scope: Scope::Tab }, window, cx);
        });
        cx.run_until_parked();
        cx.read(|app| {
            assert_eq!(global_broadcast(app).scope(), Some(Scope::Tab));
            assert_eq!(app.global::<AppRuntime>().broadcast.origin(), Some(w1_id));
            // Window 2 does not see window 1's tab broadcast.
            assert!(!broadcast_for(w2_id, app).is_on());
            assert!(broadcast_for(w1_id, app).is_on());
        });

        // Window 2 starts "All tabs": it replaces window 1's, which is no longer on.
        let _ = w2.update(cx, |root, window, cx| {
            root.run_action_for_test(Action::ToggleBroadcast { scope: Scope::All }, window, cx);
        });
        cx.run_until_parked();
        cx.read(|app| {
            assert_eq!(global_broadcast(app).scope(), Some(Scope::All));
            assert_eq!(app.global::<AppRuntime>().broadcast.origin(), Some(w2_id));
            assert!(broadcast_for(w1_id, app).is_on());
        });

        // A "This tab" broadcast of window 1 ends when window 1 closes.
        let _ = w1.update(cx, |root, window, cx| {
            root.run_action_for_test(Action::ToggleBroadcast { scope: Scope::Tab }, window, cx);
        });
        cx.run_until_parked();
        cx.read(|app| assert_eq!(global_broadcast(app).scope(), Some(Scope::Tab)));
        let _ = w1.update(cx, |root, window, cx| {
            root.close_window_preserving_app(window, cx);
        });
        cx.update(prune_closed_windows);
        cx.run_until_parked();
        cx.read(|app| assert!(!global_broadcast(app).is_on()));
    }

    #[gpui::test]
    fn moving_a_tab_between_windows_keeps_its_panes_in_an_all_tabs_broadcast(
        cx: &mut TestAppContext,
    ) {
        let _store = setup_runtime(cx);
        let w1 = open_win(cx);
        let w2 = open_win(cx);
        let w1_id = w1.window_id();
        let w2_id = w2.window_id();

        // Window 1: tab 1 (one pane) and tab 2 (two panes); window 2: one pane.
        let _ = w1.update(cx, |root, window, cx| {
            root.run_action_for_test(Action::NewTab, window, cx);
            root.run_action_for_test(
                Action::SplitPaneLocal {
                    direction: SplitDirection::Right,
                },
                window,
                cx,
            );
            root.run_action_for_test(Action::ToggleBroadcast { scope: Scope::All }, window, cx);
        });
        cx.run_until_parked();
        let (tab2, before, moved) = cx.read(|app| {
            let bc = global_broadcast(app);
            assert!(bc.is_on());
            assert_eq!(bc.members().len(), 4);
            let tab2 = w1.entity(app).expect("r1").read(app).tab_ids_for_test()[1];
            let moved = w1
                .entity(app)
                .expect("r1")
                .read(app)
                .tab_pane_ids_for_test(tab2);
            (tab2, bc.members().to_vec(), moved)
        });

        assert!(cx.update(|app| transfer_tab_to_window(w1_id, tab2, w2_id, None, None, app)));
        cx.run_until_parked();

        cx.read(|app| {
            let bc = global_broadcast(app);
            assert!(bc.is_on(), "the move must not end an all-tabs broadcast");
            assert_eq!(bc.members(), &before[..], "the moved panes stay in the set");
            let r2 = w2.entity(app).expect("r2").read(app);
            for id in &moved {
                assert_eq!(
                    r2.pane_broadcast_flag_for_test(*id, app),
                    Some(true),
                    "a moved member keeps its broadcast flag in the new window"
                );
            }
        });
    }

    #[gpui::test]
    fn move_tab_to_new_window_action_opens_second_window(cx: &mut TestAppContext) {
        let _store = setup_runtime(cx);
        let w1 = open_win(cx);
        let w1_id = w1.window_id();

        let _ = w1.update(cx, |root, window, cx| {
            root.run_action_for_test(Action::NewTab, window, cx);
        });
        cx.run_until_parked();

        let (t1, t2) = cx.read(|app| {
            let ids = w1.entity(app).expect("r1").read(app).tab_ids_for_test();
            assert_eq!(ids.len(), 2);
            (ids[0], ids[1])
        });

        // Trigger Action::MoveTabToNewWindow through Root::run_action (must not hit Window::defer lease bug).
        let _ = w1.update(cx, |root, window, cx| {
            root.run_action_for_test(Action::MoveTabToNewWindow, window, cx);
        });
        cx.run_until_parked();

        cx.read(|app| {
            assert_eq!(window_count(app), 2, "a second OS window must open");
            let r1 = w1.entity(app).expect("r1").read(app);
            assert_eq!(r1.tab_ids_for_test(), vec![t1]);
            let others = other_windows(w1_id, app);
            assert_eq!(others.len(), 1);
            let w2_handle = app.global::<AppRuntime>().windows[&others[0].id].handle;
            let r2 = cx_root(&w2_handle, app);
            assert_eq!(r2.tab_ids_for_test(), vec![t2]);
        });
    }

    #[gpui::test]
    fn quit_action_and_last_window_close_open_confirm_dialog_when_session_live(
        cx: &mut TestAppContext,
    ) {
        let _store = setup_runtime(cx);
        // The test shell sits idle at its prompt, which closes without a question.
        crate::close_ask::ASK_FOR_EVERY_LIVE_SESSION.with(|a| a.set(true));
        let w1 = open_win(cx);

        // Action::Quit through Root must open the Quit confirmation dialog on w1.
        let _ = w1.update(cx, |root, window, cx| {
            assert_eq!(root.modal_count_for_test(), 0);
            root.run_action_for_test(Action::Quit, window, cx);
        });
        cx.run_until_parked();

        cx.read(|app| {
            assert!(!is_quitting(app));
            assert_eq!(window_count(app), 1);
            let r1 = w1.entity(app).expect("r1").read(app);
            assert_eq!(
                r1.modal_count_for_test(),
                1,
                "Action::Quit must open Quit confirm modal on the anchor window"
            );
        });

        let _ = w1.update(cx, |root, window, cx| {
            root.dismiss_top_modal_for_test(window, cx);
            assert_eq!(root.modal_count_for_test(), 0);
            root.request_close_window_for_test(window, cx);
        });
        cx.run_until_parked();

        cx.read(|app| {
            assert!(!is_quitting(app));
            let r1 = w1.entity(app).expect("r1").read(app);
            assert_eq!(
                r1.modal_count_for_test(),
                1,
                "closing the last window must open Quit confirm modal on the anchor window"
            );
        });
    }

    #[gpui::test]
    fn work_from_a_platform_callback_leaves_the_callback_before_it_runs(cx: &mut TestAppContext) {
        // gpui runs `defer`red work at the end of the update it was made in: for the close
        // button that is still inside the X11 client's callback (A6-1). `after_platform_callback`
        // must not: it runs on a later turn, from the executor.
        let deferred = std::rc::Rc::new(std::cell::Cell::new(false));
        let after = std::rc::Rc::new(std::cell::Cell::new(false));
        let (d, a) = (deferred.clone(), after.clone());
        cx.update(move |app| {
            app.defer(move |_| d.set(true));
            after_platform_callback(app, move |_| a.set(true));
        });
        assert!(
            deferred.get(),
            "a deferred call runs inside the same update"
        );
        assert!(!after.get(), "the callback work ran inside the update");
        cx.run_until_parked();
        assert!(after.get(), "the callback work never ran");
    }

    #[gpui::test]
    fn tab_to_split_dock_via_dock_catcher_works_with_second_window_behind(cx: &mut TestAppContext) {
        let _store = setup_runtime(cx);
        let w1 = open_win(cx);
        let w2 = open_win(cx);
        let _ = w1.update(cx, |root, window, cx| {
            root.run_action_for_test(Action::NewTab, window, cx);
            window.activate_window();
        });
        cx.run_until_parked();

        let mut vcx = gpui::VisualTestContext::from_window(w1.into(), cx);
        vcx.refresh().expect("draw");

        let (tab1_center, drop_pt) = vcx.read(|app| {
            let r1 = w1.entity(app).expect("r1").read(app);
            assert_eq!(r1.tab_ids_for_test().len(), 2);
            let tab1_b = r1.tab_bounds_for_test(0).expect("tab 0 bounds");
            let tile = r1.measured_for_test().expect("tile area measured");
            (
                tab1_b.center(),
                gpui::point(px(tile.x + tile.w - 30.0), px(tile.y + tile.h * 0.5)),
            )
        });

        // Start dragging tab 1 (while tab 2 is active), move onto the right edge of tab 2's
        // tile area so `#dock-catcher` renders, then release inside Window 1's bounds.
        vcx.simulate_mouse_down(
            tab1_center,
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        vcx.simulate_mouse_move(
            gpui::point(tab1_center.x + px(12.0), tab1_center.y),
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        vcx.simulate_mouse_move(drop_pt, gpui::MouseButton::Left, gpui::Modifiers::none());
        vcx.refresh().expect("draw");
        vcx.simulate_mouse_up(drop_pt, gpui::MouseButton::Left, gpui::Modifiers::none());
        vcx.run_until_parked();

        vcx.read(|app| {
            assert_eq!(window_count(app), 2);
            let r1 = w1.entity(app).expect("r1").read(app);
            let ids = r1.tab_ids_for_test();
            assert_eq!(ids.len(), 1, "tab 1 must dock into tab 2 as a split");
            assert_eq!(r1.tab_pane_ids_for_test(ids[0]).len(), 2);
            let r2 = w2.entity(app).expect("r2").read(app);
            assert_eq!(
                r2.tab_ids_for_test().len(),
                1,
                "Window 2 behind Window 1 must not hijack an in-window drop"
            );
        });
    }

    /// Drag tab `from` of a two-tab window into the right part of the terminal area and report
    /// (hover set, tear-off badge, tab count after release, panes in the remaining tab).
    fn drag_tab_into_right_half(
        cx: &mut TestAppContext,
        from: usize,
    ) -> (bool, bool, usize, usize) {
        let _store = setup_runtime(cx);
        let w = open_win(cx);
        let _ = w.update(cx, |root, window, cx| {
            root.run_action_for_test(Action::NewTab, window, cx);
            window.activate_window();
        });
        cx.run_until_parked();
        let mut vcx = gpui::VisualTestContext::from_window(w.into(), cx);
        vcx.refresh().expect("draw");
        let (start, target) = vcx.read(|app| {
            let r = w.entity(app).expect("root").read(app);
            let b = r.tab_bounds_for_test(from).expect("tab bounds");
            let tile = r.measured_for_test().expect("tile area");
            (
                b.center(),
                gpui::point(px(tile.x + tile.w * 0.85), px(tile.y + tile.h * 0.5)),
            )
        });
        vcx.simulate_mouse_down(start, gpui::MouseButton::Left, gpui::Modifiers::none());
        vcx.simulate_mouse_move(
            gpui::point(start.x + px(12.0), start.y),
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        vcx.simulate_mouse_move(target, gpui::MouseButton::Left, gpui::Modifiers::none());
        vcx.refresh().expect("draw");
        vcx.simulate_mouse_move(
            gpui::point(target.x + px(2.0), target.y),
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        vcx.refresh().expect("draw");
        let (hover, tear) = vcx.read(|app| {
            let r = w.entity(app).expect("root").read(app);
            (
                r.tab_drag_hover_is_dock_for_test(),
                r.tab_tear_off_hint_for_test(),
            )
        });
        vcx.simulate_mouse_up(
            gpui::point(target.x + px(2.0), target.y),
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        vcx.run_until_parked();
        let (tabs, panes) = vcx.read(|app| {
            let r = w.entity(app).expect("root").read(app);
            let ids = r.tab_ids_for_test();
            (ids.len(), r.tab_pane_ids_for_test(ids[0]).len())
        });
        (hover, tear, tabs, panes)
    }

    /// Owner report: dragging a tab into the right part of the window only ever said "New
    /// window". A tab that is not shown docks beside the shown one.
    #[gpui::test]
    fn a_background_tab_dragged_into_the_right_half_splits_beside_the_shown_tab(
        cx: &mut TestAppContext,
    ) {
        assert_eq!(drag_tab_into_right_half(cx, 0), (true, false, 1, 2));
    }

    /// The same gesture with the tab that is shown (the one the user is looking at): it docks
    /// beside the other tab instead of offering a new window.
    #[gpui::test]
    fn the_shown_tab_dragged_into_the_right_half_splits_beside_the_other_tab(
        cx: &mut TestAppContext,
    ) {
        assert_eq!(drag_tab_into_right_half(cx, 1), (true, false, 1, 2));
    }

    /// The visible way in without dragging: "Split right with tab..." (palette, tab menu) with
    /// two tabs puts the shown tab on the right of the other one and shows the result.
    #[gpui::test]
    fn split_right_with_tab_puts_the_shown_tab_beside_the_other(cx: &mut TestAppContext) {
        let _store = setup_runtime(cx);
        let w = open_win(cx);
        let _ = w.update(cx, |root, window, cx| {
            root.run_action_for_test(Action::NewTab, window, cx);
        });
        cx.run_until_parked();
        let (first, shown) = cx.read(|app| {
            let r = w.entity(app).expect("root").read(app);
            let ids = r.tab_ids_for_test();
            (ids[0], r.active_tab_id_for_test().expect("shown"))
        });
        assert_ne!(first, shown);
        let _ = w.update(cx, |root, window, cx| {
            root.run_action_for_test(Action::SplitWithTab, window, cx);
        });
        cx.run_until_parked();
        cx.read(|app| {
            let r = w.entity(app).expect("root").read(app);
            assert_eq!(
                r.tab_ids_for_test(),
                vec![first],
                "one tab left: the other one"
            );
            assert_eq!(r.active_tab_id_for_test(), Some(first));
            assert_eq!(r.tab_pane_ids_for_test(first).len(), 2);
        });
    }

    /// Owner report after the split: a pane dragged by its header back onto the tab bar did
    /// nothing. Dropped on the empty end of the strip, or on its own tab, it becomes a tab again.
    fn drag_pane_header_to_strip(cx: &mut TestAppContext, onto_own_tab: bool) -> usize {
        let _store = setup_runtime(cx);
        let w = open_win(cx);
        let _ = w.update(cx, |root, window, cx| {
            root.run_action_for_test(Action::NewTab, window, cx);
            root.run_action_for_test(Action::SplitWithTab, window, cx);
            window.activate_window();
        });
        cx.run_until_parked();
        let mut vcx = gpui::VisualTestContext::from_window(w.into(), cx);
        vcx.refresh().expect("draw");
        let (start, target) = vcx.read(|app| {
            let r = w.entity(app).expect("root").read(app);
            assert_eq!(r.tab_ids_for_test().len(), 1, "split into one tab");
            let tile = r.measured_for_test().expect("tile area");
            let tab = r.tab_bounds_for_test(0).expect("tab bounds");
            let target = if onto_own_tab {
                tab.center()
            } else {
                gpui::point(tab.right() + px(40.0), tab.center().y)
            };
            // The right pane's header, left of its buttons.
            (
                gpui::point(px(tile.x + tile.w * 0.6), px(tile.y + 6.0)),
                target,
            )
        });
        vcx.simulate_mouse_down(start, gpui::MouseButton::Left, gpui::Modifiers::none());
        vcx.simulate_mouse_move(
            gpui::point(start.x + px(12.0), start.y),
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        vcx.simulate_mouse_move(target, gpui::MouseButton::Left, gpui::Modifiers::none());
        vcx.refresh().expect("draw");
        vcx.simulate_mouse_move(
            gpui::point(target.x + px(2.0), target.y),
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        vcx.refresh().expect("draw");
        vcx.simulate_mouse_up(
            gpui::point(target.x + px(2.0), target.y),
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        vcx.run_until_parked();
        vcx.read(|app| {
            w.entity(app)
                .expect("root")
                .read(app)
                .tab_ids_for_test()
                .len()
        })
    }

    #[gpui::test]
    fn a_pane_dragged_onto_the_empty_end_of_the_tab_bar_becomes_a_tab(cx: &mut TestAppContext) {
        assert_eq!(drag_pane_header_to_strip(cx, false), 2);
    }

    #[gpui::test]
    fn a_pane_dragged_onto_its_own_tab_becomes_a_tab(cx: &mut TestAppContext) {
        assert_eq!(drag_pane_header_to_strip(cx, true), 2);
    }
    #[gpui::test]
    fn in_window_drag_ignores_background_window_and_update_window_bounds_refreshes_cache(
        cx: &mut TestAppContext,
    ) {
        let _store = setup_runtime(cx);
        let w1 = open_win(cx);
        let w2 = open_win(cx);
        let w2_id = w2.window_id();

        let _ = w1.update(cx, |root, window, cx| {
            root.run_action_for_test(Action::NewTab, window, cx);
            window.activate_window();
        });
        cx.run_until_parked();

        // Update Window 2's size and push bounds into AppRuntime via update_window_bounds.
        let _ = w2.update(cx, |_, window, cx| {
            window.resize(size(px(820.0), px(520.0)));
            update_window_bounds(window, cx);
        });
        cx.read(|app| {
            let b = app.global::<AppRuntime>().windows[&w2_id].bounds;
            assert_eq!(b.size, size(px(820.0), px(520.0)));
        });

        let mut vcx = gpui::VisualTestContext::from_window(w1.into(), cx);
        vcx.refresh().expect("draw");

        // Drag tab 1 below the strip over the left sidebar (inside Window 1 bounds, and ALSO
        // overlapping Window 2's global bounds behind Window 1): inside Window 1 no "New window"
        // badge is offered (only leaving the window tears off), and Window 2 behind it is not a
        // target either: releasing there changes nothing.
        let (tab1_center, in_win_tear_pt) = vcx.read(|app| {
            let r1 = w1.entity(app).expect("r1").read(app);
            let tab1_b = r1.tab_bounds_for_test(0).expect("tab 0 bounds");
            let tile = r1.measured_for_test().expect("tile area");
            (
                tab1_b.center(),
                gpui::point(px((tile.x - 40.0).max(40.0)), px(tile.y + 90.0)),
            )
        });

        vcx.simulate_mouse_down(
            tab1_center,
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        vcx.simulate_mouse_move(
            gpui::point(tab1_center.x + px(12.0), tab1_center.y),
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        vcx.simulate_mouse_move(
            in_win_tear_pt,
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        vcx.refresh().expect("draw");

        vcx.read(|app| {
            let r1 = w1.entity(app).expect("r1").read(app);
            assert!(
                !r1.tab_tear_off_hint_for_test(),
                "no tear-off badge while the pointer is inside Window 1"
            );
        });

        vcx.simulate_mouse_up(
            in_win_tear_pt,
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        vcx.run_until_parked();
        vcx.read(|app| {
            assert_eq!(window_count(app), 2, "no new window");
            let r1 = w1.entity(app).expect("r1").read(app);
            assert_eq!(r1.tab_ids_for_test().len(), 2, "the tab stays in Window 1");
            let r2 = w2.entity(app).expect("r2").read(app);
            assert_eq!(r2.tab_ids_for_test().len(), 1, "Window 2 gets nothing");
        });
    }

    #[gpui::test]
    fn transferred_ssh_view_survives_source_window_close_and_delivers_events(
        cx: &mut TestAppContext,
    ) {
        use crate::session::{EventSource, Session, SessionEvent};
        use std::sync::mpsc::{Receiver, Sender, channel};

        struct MockSession;
        impl Session for MockSession {
            fn write(&self, _data: &[u8]) {}
            fn resize(&self, _cols: u16, _rows: u16) {}
            fn close(&self) {}
        }
        struct MockEvents(Receiver<SessionEvent>);
        impl EventSource for MockEvents {
            fn recv(&mut self) -> Option<SessionEvent> {
                self.0.recv().ok()
            }
        }

        let _store = setup_runtime(cx);
        let w1 = open_win(cx);
        let w2 = open_win(cx);
        let w1_id = w1.window_id();
        let w2_id = w2.window_id();

        let (out, rx): (Sender<SessionEvent>, Receiver<SessionEvent>) = channel();
        let connected = crate::session::Connected {
            session: Arc::new(MockSession),
            events: Box::new(MockEvents(rx)),
        };

        let (ssh_tab_id, ssh_entity) = w1
            .update(cx, |root, window, cx| {
                root.add_ssh_tab_for_test(connected, "initial-ssh".into(), window, cx)
            })
            .expect("add ssh tab");
        cx.run_until_parked();

        // Draw Window 1 so TerminalView and SshView bind to Window 1 first.
        {
            let mut vcx1 = gpui::VisualTestContext::from_window(w1.into(), cx);
            vcx1.refresh().expect("draw");
        }
        let term_entity = cx.read(|app| {
            let ssh = ssh_entity.read(app);
            assert_eq!(ssh.bound_window_for_test(), Some(w1_id));
            let term = ssh.term_for_test().expect("ssh terminal");
            assert_eq!(term.read(app).bound_window_for_test(), Some(w1_id));
            term
        });

        // Transfer the SSH tab to Window 2, then close Window 1 completely.
        assert!(cx.update(|app| transfer_tab_to_window(w1_id, ssh_tab_id, w2_id, None, None, app)));
        cx.run_until_parked();

        let _ = w1.update(cx, |root, window, cx| {
            root.close_window_preserving_app(window, cx);
        });
        cx.update(prune_closed_windows);
        cx.run_until_parked();
        assert_eq!(cx.read(window_count), 1);

        // Draw Window 2 so transferred SshView and TerminalView rebind to Window 2.
        {
            let mut vcx2 = gpui::VisualTestContext::from_window(w2.into(), cx);
            vcx2.refresh().expect("draw");
        }

        cx.read(|app| {
            assert_eq!(ssh_entity.read(app).bound_window_for_test(), Some(w2_id));
            assert_eq!(term_entity.read(app).bound_window_for_test(), Some(w2_id));
        });

        // 1) SshView::_pump must still deliver UiMsg after Window 1 closed.
        let before_log = cx.read(|app| ssh_entity.read(app).log_len_for_test());
        cx.read(|app| {
            ssh_entity.read(app).push_test_warning("after-w1-close");
        });
        cx.run_until_parked();
        cx.read(|app| {
            assert_eq!(
                ssh_entity.read(app).log_len_for_test(),
                before_log + 1,
                "SshView::_pump must keep delivering messages after source window closes"
            );
        });

        // 2) TerminalView -> SshView::_term_sub -> Root in Window 2 must still deliver ViewEvent.
        out.send(SessionEvent::Output(
            b"\x1b]0;ssh-after-close\x07".as_slice().into(),
        ))
        .expect("send osc title");
        // Give the terminal reader thread a brief moment to process the OSC sequence.
        for _ in 0..40 {
            cx.run_until_parked();
            let title = cx.read(|app| {
                w2.entity(app)
                    .expect("r2")
                    .read(app)
                    .tab_osc_for_test(ssh_tab_id)
            });
            if title.as_deref() == Some("ssh-after-close") {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        cx.read(|app| {
            let r2 = w2.entity(app).expect("r2").read(app);
            assert_eq!(
                r2.tab_osc_for_test(ssh_tab_id).as_deref(),
                Some("ssh-after-close"),
                "TerminalView + SshView::_term_sub must still deliver TitleChanged after source window closes"
            );
        });

        // 3) Find bar subscription on transferred TerminalView must survive source window close.
        let _ = w2.update(cx, |_, window, cx| {
            term_entity.update(cx, |t, cx| {
                t.open_find(window, cx);
                assert!(t.find_open_for_test());
                t.cancel_find_field_for_test(cx);
            });
        });
        cx.run_until_parked();
        {
            let mut vcx2 = gpui::VisualTestContext::from_window(w2.into(), cx);
            vcx2.refresh().expect("draw");
        }
        cx.read(|app| {
            assert!(!term_entity.read(app).find_open_for_test());
        });
    }

    #[gpui::test]
    fn transfer_tab_to_window_rolls_back_on_modal_refusal_and_docks_using_real_id(
        cx: &mut TestAppContext,
    ) {
        let _store = setup_runtime(cx);
        let w1 = open_win(cx);
        let w2 = open_win(cx);
        let w1_id = w1.window_id();
        let w2_id = w2.window_id();

        let _ = w1.update(cx, |root, window, cx| {
            root.run_action_for_test(Action::NewTab, window, cx);
        });
        cx.run_until_parked();

        let (w1_tabs_before, tab2_id) = cx.read(|app| {
            let ids = w1.entity(app).expect("r1").read(app).tab_ids_for_test();
            (ids.clone(), ids[1])
        });

        // Open a modal on Window 2 so Window 2 refuses adoption; transfer must not lose tab 2.
        let _ = w2.update(cx, |root, window, cx| {
            root.run_action_for_test(Action::ShowAbout, window, cx);
            assert_eq!(root.modal_count_for_test(), 1);
        });
        cx.run_until_parked();
        assert!(!cx.update(|app| transfer_tab_to_window(w1_id, tab2_id, w2_id, None, None, app)));
        cx.read(|app| {
            assert_eq!(
                w1.entity(app).expect("r1").read(app).tab_ids_for_test(),
                w1_tabs_before
            );
        });

        // Dismiss the modal on Window 2, then test docking transfer using real returned tab_id.
        let _ = w2.update(cx, |root, window, cx| {
            root.dismiss_top_modal_for_test(window, cx);
            assert_eq!(root.modal_count_for_test(), 0);
        });
        cx.run_until_parked();

        let w2_pane = cx.read(|app| {
            let r2 = w2.entity(app).expect("r2").read(app);
            let w2_tab = r2.tab_ids_for_test()[0];
            r2.tab_pane_ids_for_test(w2_tab)[0]
        });

        assert!(cx.update(|app| transfer_tab_to_window(
            w1_id,
            tab2_id,
            w2_id,
            None,
            Some((w2_pane, Dir::Right)),
            app,
        )));
        cx.run_until_parked();

        cx.read(|app| {
            let r2 = w2.entity(app).expect("r2").read(app);
            let w2_tabs = r2.tab_ids_for_test();
            assert_eq!(w2_tabs.len(), 1, "transferred tab must dock into w2's tab");
            assert_eq!(r2.tab_pane_ids_for_test(w2_tabs[0]).len(), 2);
        });
    }

    #[gpui::test]
    fn cross_window_scope_all_broadcast_updates_toolbar_status_fleet_and_send_text(
        cx: &mut TestAppContext,
    ) {
        use crate::session::{EventSource, Session, SessionEvent};
        use std::sync::{
            Mutex,
            mpsc::{Receiver, channel},
        };

        struct RecordingSession(Arc<Mutex<Vec<u8>>>);
        impl Session for RecordingSession {
            fn write(&self, data: &[u8]) {
                self.0.lock().unwrap().extend_from_slice(data);
            }
            fn resize(&self, _cols: u16, _rows: u16) {}
            fn close(&self) {}
        }
        struct MockEvents(Receiver<SessionEvent>);
        impl EventSource for MockEvents {
            fn recv(&mut self) -> Option<SessionEvent> {
                self.0.recv().ok()
            }
        }

        let _store = setup_runtime(cx);
        let w1 = open_win(cx);
        let w2 = open_win(cx);

        // Add connected SSH panes to both windows so we can assert actual bytes delivered by SendText.
        let w1_written = Arc::new(Mutex::new(Vec::<u8>::new()));
        let w2_written = Arc::new(Mutex::new(Vec::<u8>::new()));
        let (_tx1, rx1) = channel();
        let (_tx2, rx2) = channel();
        let _ = w1.update(cx, |root, window, cx| {
            root.add_ssh_tab_for_test(
                crate::session::Connected {
                    session: Arc::new(RecordingSession(w1_written.clone())),
                    events: Box::new(MockEvents(rx1)),
                },
                "w1-ssh".into(),
                window,
                cx,
            );
            root.enable_status_bar_for_test(true, cx);
            root.run_action_for_test(Action::ToggleBroadcast { scope: Scope::All }, window, cx);
        });
        let _ = w2.update(cx, |root, window, cx| {
            root.add_ssh_tab_for_test(
                crate::session::Connected {
                    session: Arc::new(RecordingSession(w2_written.clone())),
                    events: Box::new(MockEvents(rx2)),
                },
                "w2-ssh".into(),
                window,
                cx,
            );
            root.enable_status_bar_for_test(true, cx);
        });
        // Re-toggle Scope::All now that both SSH tabs exist so both are broadcast targets.
        let _ = w1.update(cx, |root, window, cx| {
            root.run_action_for_test(Action::ToggleBroadcast { scope: Scope::All }, window, cx);
            root.run_action_for_test(Action::ToggleBroadcast { scope: Scope::All }, window, cx);
        });
        cx.run_until_parked();

        // D1: Window 2's toolbar, status bar, and fleet summary reflect Scope::All.
        cx.read(|app| {
            let r2 = cx_root(&w2, app);
            let live = r2.toolbar_live_state_for_test(app);
            assert_eq!(live.broadcast_scope, Some(Scope::All));
            assert!(live.broadcast_panes >= 2);
            let status = r2.status_bar_model_for_test(app).expect("status bar");
            assert_eq!(status.broadcast, Some("BROADCAST ALL"));
            let fleet = r2.fleet_summary_for_test(app);
            assert_eq!(fleet.broadcast_label, "All tabs");
        });

        // D1: Action::SendText from Window 1 delivers through finish_send_text + deliver_send_text
        // to Window 2's SSH pane as well as Window 1's pane.
        let _ = w1.update(cx, |root, window, cx| {
            root.run_send_text_for_test("echo hi".into(), false, true, false, window, cx);
        });
        cx.run_until_parked();
        // Multi-pane SendText opens a confirm dialog (starts_on_confirm: true); Enter confirms it
        // so finish_send_text -> deliver_send_text runs across windows!
        {
            let mut vcx1 = gpui::VisualTestContext::from_window(w1.into(), cx);
            vcx1.simulate_keystrokes("enter");
            vcx1.run_until_parked();
        }
        assert!(
            String::from_utf8_lossy(&w1_written.lock().unwrap()).contains("echo hi"),
            "SendText must deliver to local window pane"
        );
        assert!(
            String::from_utf8_lossy(&w2_written.lock().unwrap()).contains("echo hi"),
            "D1: SendText must deliver across windows during Scope::All broadcast"
        );

        // Clicking BroadcastIndicator widget on Window 2 stops the global Scope::All broadcast.
        let _ = w2.update(cx, |root, window, cx| {
            root.run_toolbar_widget_for_test(
                nekoterm_store::toolbar::ToolbarWidgetKind::BroadcastIndicator,
                window,
                cx,
            );
        });
        cx.run_until_parked();
        cx.read(|app| {
            assert!(!global_broadcast(app).is_on());
            let r2 = cx_root(&w2, app);
            assert_eq!(r2.toolbar_live_state_for_test(app).broadcast_scope, None);
        });
    }

    /// A recording SSH-like session that has the tmux gate (as local and SSH sessions do).
    fn tmux_entry_rig(
        cx: &mut TestAppContext,
        mode: crate::tmux_ui::TmuxCcMode,
        runs: usize,
    ) -> (Vec<u8>, std::sync::Arc<std::sync::Mutex<Vec<u8>>>) {
        use crate::session::{EventSource, Session, SessionEvent};
        use std::sync::{
            Mutex,
            mpsc::{Receiver, channel},
        };

        struct Recording(Arc<Mutex<Vec<u8>>>, crate::tmux_ui::TmuxAdapterControl);
        impl Session for Recording {
            fn write(&self, data: &[u8]) {
                self.0.lock().unwrap().extend_from_slice(data);
            }
            fn resize(&self, _cols: u16, _rows: u16) {}
            fn close(&self) {}
            fn tmux(&self) -> Option<crate::tmux_ui::TmuxAdapterControl> {
                Some(self.1.clone())
            }
        }
        struct Events(Receiver<SessionEvent>);
        impl EventSource for Events {
            fn recv(&mut self) -> Option<SessionEvent> {
                self.0.recv().ok()
            }
        }

        let _store = setup_runtime(cx);
        let win = open_win(cx);
        let written = Arc::new(Mutex::new(Vec::<u8>::new()));
        let (_tx, rx) = channel();
        let (ctl, _cmd_rx) = crate::tmux_ui::TmuxAdapterControl::new(true, mode, false);
        let pane_ctl = ctl.clone();
        let _ = win.update(cx, |root, window, cx| {
            // The setting first, so the new view installs it; then the pane's own controller, as
            // the settings-change path does for open panes.
            root.set_tmux_mode_for_test(mode, cx);
            root.add_ssh_tab_for_test(
                crate::session::Connected {
                    session: Arc::new(Recording(written.clone(), ctl)),
                    events: Box::new(Events(rx)),
                },
                "tmux-entry".into(),
                window,
                cx,
            );
            pane_ctl.set_mode(mode);
            for _ in 0..runs {
                root.run_action_for_test(Action::OpenTmuxSession, window, cx);
            }
        });
        cx.run_until_parked();
        let sent = written.lock().unwrap().clone();
        (sent, written)
    }

    #[gpui::test]
    fn open_tmux_session_types_the_command_into_a_supported_pane(cx: &mut TestAppContext) {
        let (sent, _) = tmux_entry_rig(cx, crate::tmux_ui::TmuxCcMode::Ask, 1);
        let text = String::from_utf8_lossy(&sent).to_string();
        assert!(
            text.contains("tmux -CC new-session -A -s main"),
            "the command must reach the session: {text:?}"
        );
        assert!(
            text.ends_with('\r') || text.ends_with('\n'),
            "the command must be followed by Enter: {text:?}"
        );
    }

    #[gpui::test]
    fn a_second_open_while_tmux_is_starting_types_nothing_more(cx: &mut TestAppContext) {
        let (sent, _) = tmux_entry_rig(cx, crate::tmux_ui::TmuxCcMode::Ask, 2);
        let text = String::from_utf8_lossy(&sent).to_string();
        assert_eq!(
            text.matches("tmux -CC new-session").count(),
            1,
            "typed once, not twice: {text:?}"
        );
    }

    #[gpui::test]
    fn open_tmux_session_writes_nothing_when_the_mode_is_off(cx: &mut TestAppContext) {
        let (sent, _) = tmux_entry_rig(cx, crate::tmux_ui::TmuxCcMode::Off, 1);
        assert!(sent.is_empty(), "nothing may be typed: {sent:?}");
    }

    #[gpui::test]
    fn transfer_tab_to_window_accepts_floating_only_tab_and_rolls_back_on_dock_failure(
        cx: &mut TestAppContext,
    ) {
        let _store = setup_runtime(cx);
        let w1 = open_win(cx);
        let w2 = open_win(cx);
        let w1_id = w1.window_id();
        let w2_id = w2.window_id();

        // Make Tab 2 in Window 1 a floating-only tab.
        let _ = w1.update(cx, |root, window, cx| {
            root.run_action_for_test(Action::NewTab, window, cx);
            root.toggle_float_active_for_test(window, cx);
        });
        cx.run_until_parked();

        let (tab2_id, w2_pane) = cx.read(|app| {
            let r1 = cx_root(&w1, app);
            let r2 = cx_root(&w2, app);
            let w2_tab = r2.tab_ids_for_test()[0];
            (
                r1.tab_ids_for_test()[1],
                r2.tab_pane_ids_for_test(w2_tab)[0],
            )
        });

        // D3: Docking a floating-only tab into Window 2 must succeed!
        assert!(cx.update(|app| transfer_tab_to_window(
            w1_id,
            tab2_id,
            w2_id,
            None,
            Some((w2_pane, Dir::Right)),
            app,
        )));
        cx.run_until_parked();
        cx.read(|app| {
            let r2 = cx_root(&w2, app);
            let w2_tabs = r2.tab_ids_for_test();
            assert_eq!(w2_tabs.len(), 1);
            assert_eq!(r2.tab_pane_ids_for_test(w2_tabs[0]).len(), 2);
        });

        // D3 rollback: docking into a non-existent pane in Window 1 must fail and keep source intact.
        let bogus_pane = PaneId::alloc();
        let (w2_tab_id, w2_tabs_before) = cx.read(|app| {
            let r2 = cx_root(&w2, app);
            (r2.tab_ids_for_test()[0], r2.tab_ids_for_test())
        });
        assert!(!cx.update(|app| transfer_tab_to_window(
            w2_id,
            w2_tab_id,
            w1_id,
            None,
            Some((bogus_pane, Dir::Right)),
            app,
        )));
        cx.read(|app| {
            assert_eq!(cx_root(&w2, app).tab_ids_for_test(), w2_tabs_before);
        });
    }

    /// Opening the widgets panel goes through the root's own update: the panel must not read
    /// the root from inside it (a double lease panicked). Its summary is handed over, and its
    /// timer then keeps it fresh on its own.
    #[gpui::test]
    fn the_widgets_panel_opens_through_the_root_and_ticks(cx: &mut TestAppContext) {
        let _store = setup_runtime(cx);
        let w1 = open_win(cx);
        let _ = w1.update(cx, |r, window, cx| {
            r.toggle_widgets_panel_for_test(window, cx)
        });
        cx.run_until_parked();
        let first = w1
            .update(cx, |r, _, cx| r.widgets_fleet_for_test(cx))
            .expect("root alive");
        let now = w1
            .update(cx, |r, _, cx| r.fleet_summary_for_test(cx))
            .expect("root alive");
        assert_eq!(first, now, "the summary handed over at the toggle");
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(2));
        cx.run_until_parked();
        let _ = w1.update(cx, |r, window, cx| {
            r.toggle_widgets_panel_for_test(window, cx)
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    fn picture_files_changed_reaches_every_window(cx: &mut TestAppContext) {
        use crate::bg_image::Lookup;
        let _store = setup_runtime(cx);
        let w1 = open_win(cx);
        let w2 = open_win(cx);
        let w1_id = w1.window_id();
        let dir = crate::bg_pack::pack_dir().expect("the data folder is known");
        let pic = dir.join("aurora.jpg");
        // Both windows hold a failed load of a pack picture (the file was not there).
        for w in [&w1, &w2] {
            let _ = w.update(cx, |r, _, _| {
                let c = r.bg_cache_for_test();
                let Lookup::Start(g) = c.lookup(&pic) else {
                    panic!("a fresh cache starts a load");
                };
                c.finish(&pic, g, crate::bg_image::stamp_of(&pic), Err("gone".into()));
                assert!(matches!(c.lookup(&pic), Lookup::Failed(_)));
            });
        }
        // The file arrives from window 1's Settings: the broadcast excludes the origin.
        cx.update(|app| broadcast_picture_files_changed(Some(w1_id), app));
        cx.run_until_parked();
        let _ = w2.update(cx, |r, _, _| {
            assert!(
                matches!(r.bg_cache_for_test().lookup(&pic), Lookup::Start(_)),
                "window 2 reloads the picture at once"
            );
        });
    }

    /// An open Settings, Quick commands list follows what the store holds after a pull (the hub's
    /// bookmarks-changed broadcast) and after another window's quick command change.
    #[gpui::test]
    fn settings_quick_commands_list_follows_the_hub_broadcasts(cx: &mut TestAppContext) {
        let store = setup_runtime(cx);
        let make = |name: &str| nekoterm_store::quick_commands::QuickCommandInput {
            name: name.into(),
            text: format!("echo {name}"),
            ..Default::default()
        };
        store.create_quick_command(&make("one")).unwrap();
        let w1 = open_win(cx);
        let _ = w1.update(cx, |r, window, cx| {
            r.open_settings_quick_for_test(window, cx)
        });
        cx.run_until_parked();
        cx.read(|app| {
            assert_eq!(
                cx_root(&w1, app).settings_quick_count_for_test(app),
                Some(1)
            )
        });

        // A sync pull adds one behind the open dialog: apply broadcasts bookmarks-changed.
        store.create_quick_command(&make("pulled")).unwrap();
        cx.update(broadcast_bookmarks_changed);
        cx.run_until_parked();
        cx.read(|app| {
            assert_eq!(
                cx_root(&w1, app).settings_quick_count_for_test(app),
                Some(2)
            )
        });

        // Another window's change arrives through the quick-commands broadcast.
        store.create_quick_command(&make("other")).unwrap();
        cx.update(|app| broadcast_quick_commands_changed(None, app));
        cx.run_until_parked();
        cx.read(|app| {
            assert_eq!(
                cx_root(&w1, app).settings_quick_count_for_test(app),
                Some(3)
            )
        });
    }

    #[gpui::test]
    fn prune_closed_windows_resyncs_fallback_window_and_quick_commands_broadcasts(
        cx: &mut TestAppContext,
    ) {
        let store = setup_runtime(cx);
        let w1 = open_win(cx);
        let w2 = open_win(cx);
        let w1_id = w1.window_id();

        // D7e: creating a quick command + broadcasting QuickCommandsChanged updates sibling w2.
        let created = store
            .create_quick_command(&nekoterm_store::quick_commands::QuickCommandInput {
                name: "uname".into(),
                text: "uname -a".into(),
                enter: true,
                description: String::new(),
                folder: String::new(),
                bookmark_id: None,
            })
            .unwrap();
        cx.update(|app| broadcast_quick_commands_changed(Some(w1_id), app));
        cx.run_until_parked();
        cx.read(|app| {
            assert!(
                cx_root(&w2, app)
                    .known_quick_commands_for_test()
                    .contains(&created.id)
            );
        });

        // D7f: Closing w2 while w2 owns ToastHostGlobal must resync globals onto fallback w1.
        let (w1_toast_id, w2_toast_id) = cx.read(|app| {
            (
                cx_root(&w1, app).toasts_entity_id_for_test(),
                cx_root(&w2, app).toasts_entity_id_for_test(),
            )
        });
        assert_ne!(w1_toast_id, w2_toast_id);
        let _ = w2.update(cx, |root, window, cx| {
            note_window_activated(window, cx);
            root.sync_window_globals(window, cx);
        });
        cx.run_until_parked();
        cx.read(|app| {
            assert_eq!(
                app.global::<crate::app::ToastHostGlobal>().0.entity_id(),
                w2_toast_id
            );
        });

        let _ = w2.update(cx, |root, window, cx| {
            root.close_window_preserving_app(window, cx);
        });
        cx.update(prune_closed_windows);
        cx.run_until_parked();
        cx.read(|app| {
            assert_eq!(
                app.global::<crate::app::ToastHostGlobal>().0.entity_id(),
                w1_toast_id,
                "closing active window must resync ToastHostGlobal onto fallback window"
            );
        });
    }

    #[gpui::test]
    fn transfer_tab_dock_failure_with_queued_asks_rolls_back_without_stranding_or_zero_tab_window(
        cx: &mut TestAppContext,
    ) {
        use crate::session::{EventSource, Session, SessionEvent};
        use std::sync::mpsc::{Receiver, channel};

        struct MockSession;
        impl Session for MockSession {
            fn write(&self, _data: &[u8]) {}
            fn resize(&self, _cols: u16, _rows: u16) {}
            fn close(&self) {}
        }
        struct MockEvents(Receiver<SessionEvent>);
        impl EventSource for MockEvents {
            fn recv(&mut self) -> Option<SessionEvent> {
                self.0.recv().ok()
            }
        }

        let _store = setup_runtime(cx);
        let w1 = open_win(cx);
        let w2 = open_win(cx);
        let w1_id = w1.window_id();
        let w2_id = w2.window_id();

        // Give w2 a second tab (so prev_active vs slot restoration is also exercised) and shrink w2
        // so docking into w2 fails with Docked::NoRoom.
        let _ = w2.update(cx, |root, window, cx| {
            root.run_action_for_test(Action::NewTab, window, cx);
            window.resize(size(px(140.0), px(120.0)));
        });
        cx.run_until_parked();
        {
            let mut vcx2 = gpui::VisualTestContext::from_window(w2.into(), cx);
            vcx2.refresh().expect("draw narrow w2");
        }

        let (w2_tabs_before, w2_active_before, w2_target_pane) = cx.read(|app| {
            let r2 = cx_root(&w2, app);
            let tabs = r2.tab_ids_for_test();
            let active = r2.active_tab_id_for_test();
            let target = r2.tab_pane_ids_for_test(tabs[1])[0];
            (tabs, active, target)
        });

        // Create an SSH tab on w1, tear it off into w3 so w3 is a 1-tab source window.
        let (_tx, rx) = channel();
        let connected = crate::session::Connected {
            session: Arc::new(MockSession),
            events: Box::new(MockEvents(rx)),
        };
        let (ssh_tab_id, ssh_entity) = w1
            .update(cx, |root, window, cx| {
                root.add_ssh_tab_for_test(connected, "ssh-asks".into(), window, cx)
            })
            .expect("add ssh tab");
        cx.run_until_parked();
        assert!(cx.update(|app| tear_off_tab_to_new_window(w1_id, ssh_tab_id, app)));
        cx.run_until_parked();

        let w3_id = cx.read(|app| {
            other_windows(w1_id, app)
                .into_iter()
                .map(|w| w.id)
                .find(|id| *id != w2_id)
                .expect("w3 id")
        });
        let w3 = cx.read(|app| app.global::<AppRuntime>().windows[&w3_id].handle);

        // Queue pending x11 and agent-forwarding asks onto w3 for ssh_entity.
        let (tx_x11, mut rx_x11) = futures::channel::oneshot::channel();
        let (tx_agent, mut rx_agent) = futures::channel::oneshot::channel();
        let _ = w3.update(cx, |view, _, cx| {
            if let Ok(root) = view.downcast::<Root>() {
                root.update(cx, |r, _| {
                    r.queue_x11_ask_for_test(
                        crate::x11::AskRequest {
                            key: "k-x11".into(),
                            title: "ssh-asks".into(),
                            label: "host:22".into(),
                            reply: crate::x11::AskReply::new(tx_x11),
                        },
                        ssh_entity.downgrade(),
                    );
                    r.queue_agent_fwd_ask_for_test(
                        crate::agent_fwd::AskRequest {
                            key: "k-agent".into(),
                            title: "ssh-asks".into(),
                            label: "host:22".into(),
                            endpoint: "/tmp/agent.sock".into(),
                            reply: crate::agent_fwd::AskReply::new(tx_agent),
                        },
                        ssh_entity.downgrade(),
                    );
                });
            }
        });

        // 1) High-level transfer_tab_to_window fails dock cleanly and keeps 1-tab w3 intact.
        assert!(!cx.update(|app| transfer_tab_to_window(
            w3_id,
            ssh_tab_id,
            w2_id,
            None,
            Some((w2_target_pane, Dir::Right)),
            app,
        )));
        cx.run_until_parked();
        cx.read(|app| {
            assert_eq!(window_count(app), 3);
            let r3 = cx_root(&w3, app);
            assert_eq!(r3.tab_ids_for_test(), vec![ssh_tab_id]);
            assert_eq!(r3.x11_ask_count_for_test(), 1);
            assert_eq!(r3.agent_fwd_ask_count_for_test(), 1);
            let r2 = cx_root(&w2, app);
            assert_eq!(r2.tab_ids_for_test(), w2_tabs_before);
            assert_eq!(r2.modal_count_for_test(), 0);
        });

        // 2) Directly exercise post-detach adopt_detached_tab dock failure (NoRoom on narrow w2):
        //    must NOT open X11/agent trust modals on w2 or migrate asks, must restore w2's active tab,
        //    and must return Err(bundle) for clean rollback into w3 (no 0-tab source window).
        let (bundle, _) = w3
            .update(cx, |view, window, cx| {
                view.downcast::<Root>().expect("root").update(cx, |r, cx| {
                    r.detach_tab_for_transfer(ssh_tab_id, window, cx)
                })
            })
            .expect("update w3")
            .expect("detached bundle");
        let moved_panes = bundle.detached.tab.all_panes();

        let rollback_bundle = w2
            .update(cx, |r, window, cx| {
                r.adopt_detached_tab(
                    bundle,
                    Some(0),
                    Some((w2_target_pane, Dir::Right)),
                    window,
                    cx,
                )
            })
            .expect("update w2")
            .expect_err("narrow w2 dock must fail and return rollback bundle");

        assert_eq!(rollback_bundle.asks.x11.len(), 1);
        assert_eq!(rollback_bundle.asks.agent_fwd.len(), 1);
        assert!(matches!(rx_x11.try_recv(), Ok(None)));
        assert!(matches!(rx_agent.try_recv(), Ok(None)));

        cx.read(|app| {
            let r2 = cx_root(&w2, app);
            assert_eq!(r2.tab_ids_for_test(), w2_tabs_before);
            assert_eq!(r2.active_tab_id_for_test(), w2_active_before);
            assert_eq!(r2.modal_count_for_test(), 0);
            assert_eq!(r2.x11_ask_count_for_test(), 0);
            assert_eq!(r2.agent_fwd_ask_count_for_test(), 0);
        });

        // Re-adopt into w3 with dock: None -> w3 stays open with its tab and subscribed pane.
        let _ = w3.update(cx, |view, window, cx| {
            view.downcast::<Root>().expect("root").update(cx, |r, cx| {
                assert!(
                    r.adopt_detached_tab(*rollback_bundle, None, None, window, cx)
                        .is_ok()
                );
            });
        });
        cx.update(|app| broadcast_transfer_end(&moved_panes, app));
        cx.run_until_parked();
        cx.read(|app| {
            assert_eq!(window_count(app), 3);
            let r3 = cx_root(&w3, app);
            assert_eq!(r3.tab_ids_for_test(), vec![ssh_tab_id]);
            assert!(r3.all_panes_subscribed_for_test());
            assert!(!r3.is_workspace_empty());
        });
    }

    fn cx_root<'a>(handle: &AnyWindowHandle, app: &'a App) -> &'a Root {
        let id = handle.window_id();
        app.global::<AppRuntime>()
            .windows
            .get(&id)
            .and_then(|w| w.root.upgrade())
            .expect("root")
            .read(app)
    }

    #[gpui::test]
    fn closing_window_that_became_last_triggers_app_quit(cx: &mut TestAppContext) {
        let _store = setup_runtime(cx);
        let w1 = open_win(cx);
        let w2 = open_win(cx);
        let w1_id = w1.window_id();

        // Close w2 while w1 is still open: w1 becomes the last window.
        let _ = w2.update(cx, |root, window, cx| {
            root.close_window_preserving_app(window, cx);
        });
        cx.update(prune_closed_windows);
        cx.run_until_parked();
        cx.read(|app| {
            assert_eq!(window_count(app), 1);
            assert!(is_last_window(w1_id, app));
            assert!(!is_quitting(app));
        });

        // Confirming "Close this window?" on w1 (which calls close_window_preserving_app) must
        // re-check is_last_window and trigger app quit instead of silently closing the last window.
        let _ = w1.update(cx, |root, window, cx| {
            root.close_window_preserving_app(window, cx);
        });
        cx.run_until_parked();
        cx.read(|app| {
            assert!(
                is_quitting(app),
                "close_window_preserving_app on the last window must trigger quit_now_all"
            );
        });
    }

    #[gpui::test]
    fn stale_store_open_is_dropped_and_watchers_are_installed_once(cx: &mut TestAppContext) {
        let mk_opened = || {
            let store = Store::open_in_memory().expect("store");
            let snap = store.load_startup_snapshot().expect("snapshot");
            Opened {
                store,
                settings: snap.settings,
                themes: snap.themes,
                profiles: snap.profiles,
                layouts: Vec::new(),
                trust_key: Arc::new(crate::binding_trust::TrustKey::ephemeral()),
                sftp_resume_key: None,
                profile_existed: snap.profile_existed,
                restore: (None, crate::update::restore::Taken::NoFile),
            }
        };

        cx.update(|app| {
            ensure_runtime(app);
            app.update_global::<AppRuntime, _>(|rt, _| {
                rt.store_open_gen = 2;
                rt.store_phase = StorePhase::Opening;
            });

            // Stale generation (1 != 2) must be dropped without transitioning store_phase.
            on_store_opened_with_temp(
                Err(OpenFailure {
                    path: PathBuf::new(),
                    message: "stale failure".into(),
                    newer_version: false,
                }),
                false,
                1,
                app,
            );
            assert!(matches!(
                app.global::<AppRuntime>().store_phase,
                StorePhase::Opening
            ));

            // Matching generation transitions to Ready and installs exactly 4 watcher tasks.
            on_store_opened_with_temp(Ok(mk_opened()), false, 2, app);
            assert!(matches!(
                app.global::<AppRuntime>().store_phase,
                StorePhase::Ready {
                    temporary: false,
                    ..
                }
            ));
            assert_eq!(app.global::<AppRuntime>().store_watcher_tasks.len(), 4);

            // Once Ready, duplicate deliveries (even with matching gen) are ignored.
            on_store_opened_with_temp(Ok(mk_opened()), true, 2, app);
            assert!(matches!(
                app.global::<AppRuntime>().store_phase,
                StorePhase::Ready {
                    temporary: false,
                    ..
                }
            ));
            assert_eq!(app.global::<AppRuntime>().store_watcher_tasks.len(), 4);
        });
    }

    #[gpui::test]
    fn sync_path_change_resets_sync_auto_global_state(cx: &mut TestAppContext) {
        let store = setup_runtime(cx);
        let dir =
            std::env::temp_dir().join(format!("nekoterm-sync-path-reset-{}", std::process::id()));
        let path_a = dir.join("a.nekosync").to_string_lossy().into_owned();
        let path_b = dir.join("b.nekosync").to_string_lossy().into_owned();

        cx.update(|app| {
            app.update_global::<AppRuntime, _>(|rt, _| {
                let mut s = (*rt.settings).clone();
                s.extra.insert(
                    crate::sync_ui::SYNC_PATH_KEY.into(),
                    serde_json::json!(path_a),
                );
                rt.settings = Arc::new(s);
                rt.sync_auto.mark_remote_synced_for_path(&path_a, None);
                rt.sync_auto.accept_completion(&path_a, 1, Some(42));
            });
            app.update_global::<crate::sync_auto::SyncAutoGlobal, _>(|g, _| {
                g.set_state(crate::sync_auto::AutoSyncState::Synced {
                    revision: 42,
                    at_ms: 1234,
                    note: None,
                });
                g.set_state(crate::sync_auto::AutoSyncState::PausedForDialog);
            });

            let mut reloaded = store.settings().expect("settings");
            reloaded.extra.insert(
                crate::sync_ui::SYNC_PATH_KEY.into(),
                serde_json::json!(path_b),
            );
            let themes = store.list_themes().expect("themes");
            apply_reloaded(true, None, 10, reloaded, themes, None, app);

            let g = app.global::<crate::sync_auto::SyncAutoGlobal>();
            assert!(
                g.last_synced.is_none(),
                "changing sync path must clear last_synced from the previous sync file"
            );
            assert!(
                g.before_pause.is_none(),
                "changing sync path must clear before_pause from the previous sync file"
            );
            assert_eq!(
                app.global::<AppRuntime>()
                    .sync_auto
                    .recorded_revision_for(&path_b),
                None,
                "recorded_revision_for must not return the old path's revision"
            );
        });
    }

    #[gpui::test]
    fn activate_temporary_profile_after_ready_does_not_set_temporary_global(
        cx: &mut TestAppContext,
    ) {
        let store = Store::open_in_memory().expect("store");
        let snap = store.load_startup_snapshot().expect("snapshot");
        let opened = Opened {
            store,
            settings: snap.settings,
            themes: snap.themes,
            profiles: snap.profiles,
            layouts: Vec::new(),
            trust_key: Arc::new(crate::binding_trust::TrustKey::ephemeral()),
            sftp_resume_key: None,
            profile_existed: snap.profile_existed,
            restore: (None, crate::update::restore::Taken::NoFile),
        };
        cx.update(|app| {
            on_store_opened(Ok(opened), app);
            assert!(!crate::app::is_temporary(app));
            activate_temporary_profile(app).expect("temp open");
            assert!(
                !crate::app::is_temporary(app),
                "temporary marker global must not be set once a non-temporary store is Ready"
            );
            assert!(matches!(
                app.global::<AppRuntime>().store_phase,
                StorePhase::Ready {
                    temporary: false,
                    ..
                }
            ));
        });
    }
}

#[cfg(test)]
mod fleet_diff_plumbing_tests {
    use super::*;
    use crate::ui::fleet_diff::{CaptureMode, FleetMarkEvent, PaneInit, PaneOutcome};

    #[test]
    fn fast_command_buffered_replay_session_token_rejection_hidden_redaction_and_private_scrub() {
        let mut rt = AppRuntime::default();
        let p0 = PaneId::alloc();
        let p1 = PaneId::alloc();
        let p2 = PaneId::alloc();
        let p3 = PaneId::alloc();

        // Simulate fast local shell p0 finishing BEFORE open_round runs: buffered marks replayed!
        let replay_p0 = vec![
            (
                100u64,
                FleetMarkEvent::CommandStarted {
                    command_seq: 4,
                    command: Some("uname -a".into()),
                    hidden: false,
                    timestamp_ms: 1000,
                },
            ),
            (
                100u64,
                FleetMarkEvent::CommandFinished {
                    command_seq: 4,
                    exit_code: Some(0),
                    duration_ms: Some(1),
                    output: Some("Linux box\n".into()),
                    truncated: false,
                    hidden: false,
                },
            ),
        ];

        let inits = vec![
            PaneInit {
                pane_id: p0,
                label: "local".into(),
                host_token: None,
                env_badge: None,
                is_private: false,
                session_token: 100,
                mode: CaptureMode::ExactSeq { target_seq: 4 },
                target_orphan_seq: 1,
                has_integration: true,
                hidden_at_submit: false,
            },
            PaneInit {
                pane_id: p1,
                label: "web-01".into(),
                host_token: Some("web-01".into()),
                env_badge: Some("PROD".into()),
                is_private: false,
                session_token: 200,
                mode: CaptureMode::ExactSeq { target_seq: 1 },
                target_orphan_seq: 1,
                has_integration: true,
                hidden_at_submit: false,
            },
            PaneInit {
                pane_id: p2,
                label: "sudo-pane".into(),
                host_token: None,
                env_badge: None,
                is_private: false,
                session_token: 300,
                mode: CaptureMode::ExactSeq { target_seq: 1 },
                target_orphan_seq: 1,
                has_integration: true,
                hidden_at_submit: true, // Layer 1 pre-submit hidden redaction
            },
            PaneInit {
                pane_id: p3,
                label: "private-host".into(),
                host_token: Some("secret.local".into()),
                env_badge: Some("PRIVATE".into()),
                is_private: true,
                session_token: 400,
                mode: CaptureMode::ExactSeq { target_seq: 1 },
                target_orphan_seq: 1,
                has_integration: true,
                hidden_at_submit: false,
            },
        ];

        rt.fleet_diff
            .open_round(p0, broadcast::Scope::Tab, "", 1000, inits);
        for (tok, ev) in replay_p0 {
            rt.fleet_diff.apply_mark(p0, tok, ev);
        }

        // Fast-command replay populated p0 immediately AND backfilled command_label.
        assert_eq!(
            rt.fleet_diff.latest_round().unwrap().command_label,
            "uname -a"
        );
        assert!(matches!(
            rt.fleet_diff
                .latest_round()
                .unwrap()
                .pane(p0)
                .unwrap()
                .outcome,
            PaneOutcome::Completed {
                command_seq: 4,
                exit_code: Some(0),
                ..
            }
        ));
        // ExactSeq pane p0 no longer needs capture once completed.
        assert!(!rt.fleet_diff.pane_needs_capture(p0));

        // Mismatched session_token for p1 is rejected.
        assert!(!rt.fleet_diff.apply_mark(
            p1,
            201,
            FleetMarkEvent::CommandFinished {
                command_seq: 1,
                exit_code: Some(0),
                duration_ms: Some(5),
                output: Some("wrong session".into()),
                truncated: false,
                hidden: false,
            }
        ));
        assert_eq!(
            rt.fleet_diff
                .latest_round()
                .unwrap()
                .pane(p1)
                .unwrap()
                .outcome,
            PaneOutcome::Pending
        );

        // Layer 3 sticky RedactedHidden on p2 rejects subsequent unhidden CommandFinished.
        assert!(!rt.fleet_diff.apply_mark(
            p2,
            300,
            FleetMarkEvent::CommandFinished {
                command_seq: 1,
                exit_code: Some(0),
                duration_ms: Some(1),
                output: Some("leaked?".into()),
                truncated: false,
                hidden: false,
            }
        ));
        assert_eq!(
            rt.fleet_diff
                .latest_round()
                .unwrap()
                .pane(p2)
                .unwrap()
                .outcome,
            PaneOutcome::RedactedHidden
        );

        // Private pane p3 completes, then closes -> scrubbed across all rounds (even after freeze).
        assert!(rt.fleet_diff.apply_mark(
            p3,
            400,
            FleetMarkEvent::CommandFinished {
                command_seq: 1,
                exit_code: Some(0),
                duration_ms: Some(2),
                output: Some("sensitive private output".into()),
                truncated: false,
                hidden: false,
            }
        ));
        rt.fleet_diff.freeze_active();
        assert!(rt.fleet_diff.handle_pane_ended(p3, true));
        let p3_entry = rt.fleet_diff.latest_round().unwrap().pane(p3).unwrap();
        assert_eq!(p3_entry.outcome, PaneOutcome::PrivateCleared);
        assert_eq!(p3_entry.host_token, None);
        assert_eq!(p3_entry.label, "Private session");
    }

    #[test]
    fn broadcast_stop_freezes_active_round_and_disarms_multiline_and_no_integration_panes() {
        let mut rt = AppRuntime::default();
        let p0 = PaneId::alloc();
        let p1 = PaneId::alloc();
        rt.fleet_diff.open_round(
            p0,
            broadcast::Scope::Tab,
            "cmd1\ncmd2",
            1000,
            vec![
                PaneInit {
                    pane_id: p0,
                    label: "web-01".into(),
                    host_token: Some("web-01".into()),
                    env_badge: None,
                    is_private: false,
                    session_token: 1,
                    mode: CaptureMode::MultiLine { min_seq: 1 },
                    target_orphan_seq: 1,
                    has_integration: true,
                    hidden_at_submit: false,
                },
                PaneInit {
                    pane_id: p1,
                    label: "web-02".into(),
                    host_token: Some("web-02".into()),
                    env_badge: None,
                    is_private: false,
                    session_token: 2,
                    mode: CaptureMode::ExactSeq { target_seq: 1 },
                    target_orphan_seq: 1,
                    has_integration: false,
                    hidden_at_submit: false,
                },
            ],
        );
        assert!(rt.fleet_diff.apply_mark(
            p0,
            1,
            FleetMarkEvent::CommandFinished {
                command_seq: 1,
                exit_code: Some(0),
                duration_ms: Some(2),
                output: Some("broadcast-out\n".into()),
                truncated: false,
                hidden: false,
            }
        ));
        // Before broadcast stops, MultiLine (even completed) and NoIntegration still request capture.
        assert!(rt.fleet_diff.pane_needs_capture(p0));
        assert!(rt.fleet_diff.pane_needs_capture(p1));

        // Broadcast stops -> freeze_active() is called.
        rt.fleet_diff.freeze_active();
        assert!(!rt.fleet_diff.pane_needs_capture(p0));
        assert!(!rt.fleet_diff.pane_needs_capture(p1));

        // Subsequent non-broadcast commands must NOT overwrite the frozen round.
        assert!(!rt.fleet_diff.apply_mark(
            p0,
            1,
            FleetMarkEvent::CommandFinished {
                command_seq: 2,
                exit_code: Some(1),
                duration_ms: Some(1),
                output: Some("later non-broadcast command\n".into()),
                truncated: false,
                hidden: false,
            }
        ));
        assert!(!rt.fleet_diff.apply_mark(
            p1,
            2,
            FleetMarkEvent::CommandFinished {
                command_seq: 1,
                exit_code: Some(0),
                duration_ms: Some(1),
                output: Some("later non-broadcast\n".into()),
                truncated: false,
                hidden: false,
            }
        ));
        match &rt
            .fleet_diff
            .latest_round()
            .unwrap()
            .pane(p0)
            .unwrap()
            .outcome
        {
            PaneOutcome::Completed { raw_lines, .. } => {
                assert_eq!(raw_lines, &["broadcast-out"]);
            }
            other => panic!("expected frozen Completed, got {other:?}"),
        }
        assert_eq!(
            rt.fleet_diff
                .latest_round()
                .unwrap()
                .pane(p1)
                .unwrap()
                .outcome,
            PaneOutcome::NoIntegration
        );
    }

    #[test]
    fn reconcile_fleet_drops_dead_and_ineligible_panes_cleanly() {
        let mut rt = AppRuntime::default();
        let p_stay = PaneId::alloc();
        let p_obs = PaneId::alloc();
        let p_dead = PaneId::alloc();
        let mk = |pid: PaneId, label: &str, tok: u64| PaneInit {
            pane_id: pid,
            label: label.into(),
            host_token: None,
            env_badge: None,
            is_private: false,
            session_token: tok,
            mode: CaptureMode::ExactSeq { target_seq: 1 },
            target_orphan_seq: 1,
            has_integration: true,
            hidden_at_submit: false,
        };
        rt.fleet_diff.open_round(
            p_stay,
            broadcast::Scope::Tab,
            "sleep 5",
            1000,
            vec![
                mk(p_stay, "stay", 1),
                mk(p_obs, "observe-or-nobcast", 2),
                mk(p_dead, "disconnected", 3),
            ],
        );

        // p_obs toggled Observe / NO BCAST (still live, no longer eligible);
        // p_dead disconnected/closed (no longer live);
        // broadcast dropped below 2 members and stopped.
        let changed = reconcile_fleet_after_broadcast(
            &mut rt.fleet_diff,
            &[p_stay, p_obs, p_dead],
            &[],
            &[p_stay, p_obs],
            &[p_stay],
            true,
        );
        assert!(changed);
        let round = rt.fleet_diff.latest_round().unwrap();
        assert!(!round.is_open());
        assert_eq!(
            round.pane(p_stay).unwrap().outcome,
            PaneOutcome::Unfinished {
                why: crate::ui::fleet_diff::UnfinishedReason::BroadcastStopped
            }
        );
        assert_eq!(
            round.pane(p_obs).unwrap().outcome,
            PaneOutcome::LeftBroadcast
        );
        assert_eq!(
            round.pane(p_dead).unwrap().outcome,
            PaneOutcome::Disconnected
        );
    }
}
#[cfg(test)]
mod reload_health_tests {
    use super::*;

    #[test]
    fn a_failed_read_is_logged_and_retried_once() {
        let mut calls = 0;
        let mut logged = Vec::new();
        let mut pauses = 0;
        let r = read_with_one_retry(
            || {
                calls += 1;
                if calls == 1 {
                    Err("database is locked".to_string())
                } else {
                    Ok(calls)
                }
            },
            || pauses += 1,
            |e| logged.push(e.to_string()),
        );
        assert_eq!(r, Ok(2), "the retry's answer is used");
        assert_eq!(
            logged,
            ["database is locked"],
            "the first failure is logged"
        );
        assert_eq!(pauses, 1);
    }

    #[test]
    fn a_read_that_fails_twice_is_an_error_after_exactly_two_tries() {
        let mut calls = 0;
        let mut logged = 0;
        let r: Result<u32, String> = read_with_one_retry(
            || {
                calls += 1;
                Err(format!("try {calls}"))
            },
            || {},
            |_| logged += 1,
        );
        assert_eq!(r, Err("try 2".to_string()));
        assert_eq!((calls, logged), (2, 2), "both failures are logged");
    }

    #[test]
    fn the_warning_comes_once_per_outage_and_again_after_a_good_read() {
        let mut h = ReloadHealth::default();
        assert!(h.should_warn(1), "the first reload that fails twice warns");
        assert!(h.should_warn(2), "not recorded until it was shown");
        h.warned();
        assert!(!h.should_warn(3), "not again while it keeps failing");
        h.succeeded(4);
        assert!(
            h.should_warn(5),
            "a new outage after a good read warns again"
        );
    }

    #[test]
    fn a_failure_older_than_the_last_good_read_says_nothing() {
        let mut h = ReloadHealth::default();
        h.succeeded(7);
        assert!(!h.should_warn(6), "that read started before the good one");
        assert!(!h.should_warn(7));
        assert!(h.should_warn(8));
        // A late good result of an older read does not move the mark back.
        h.succeeded(3);
        assert!(!h.should_warn(6));
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn touch_activity_throttles_unlocked_updates_within_one_second(cx: &mut gpui::TestAppContext) {
        let updates = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let updates_c = updates.clone();
        cx.update(|app| {
            ensure_runtime(app);
            app.observe_global::<AppRuntime>(move |_| {
                updates_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })
            .detach();
            // Recent unlocked activity (< 1s ago): touch_activity must be a throttled no-op.
            let recent = Instant::now() - Duration::from_millis(200);
            set_idle_state_for_test(recent, false, app);
        });
        cx.run_until_parked();
        updates.store(0, std::sync::atomic::Ordering::SeqCst);

        cx.update(|app| {
            let (before, _) = idle_state_for_test(app);
            touch_activity(app);
            let (after, locked) = idle_state_for_test(app);
            assert!(!locked);
            assert_eq!(after, before, "recent unlocked touch must be throttled");
        });
        cx.run_until_parked();
        assert_eq!(
            updates.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "throttled touch_activity must not call update_global"
        );

        // Stale unlocked activity (>= 1s ago): touch_activity must update last_activity.
        cx.update(|app| {
            let stale = Instant::now() - Duration::from_secs(2);
            set_idle_state_for_test(stale, false, app);
            touch_activity(app);
            let (after, locked) = idle_state_for_test(app);
            assert!(!locked);
            assert!(
                after > stale,
                "stale unlocked touch must refresh last_activity"
            );
        });

        // Idle-locked state even < 1s ago: touch_activity must unlock immediately.
        cx.update(|app| {
            let recent = Instant::now() - Duration::from_millis(50);
            set_idle_state_for_test(recent, true, app);
            touch_activity(app);
            let (after, locked) = idle_state_for_test(app);
            assert!(
                !locked,
                "idle_locked touch must clear idle_locked immediately"
            );
            assert!(after >= recent);
        });
    }
}

/// A guard over the sources (A6-1): nothing a window's close-request callback runs may use
/// `cx.defer`. gpui runs deferred work at the end of the update the callback is in, which is still
/// inside the X11 client's borrow; use [`after_platform_callback`].
#[cfg(test)]
mod close_callback_guard {
    use std::path::Path;

    /// The text of every call of `name(` (its arguments, up to the matching bracket).
    fn call_bodies<'a>(src: &'a str, name: &str) -> Vec<&'a str> {
        let needle = format!("{name}(");
        let mut out = Vec::new();
        let mut from = 0;
        while let Some(at) = src[from..].find(&needle) {
            let open = from + at + needle.len();
            let mut depth = 1usize;
            let mut end = src.len();
            for (i, c) in src[open..].char_indices() {
                match c {
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            end = open + i;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            out.push(&src[open..end]);
            from = open;
        }
        out
    }

    fn sources(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                sources(&p, out);
            } else if p.extension().is_some_and(|x| x == "rs") {
                out.push(p);
            }
        }
    }

    /// Offending calls in `src`: a close callback whose body uses `.defer(`.
    fn offenders(src: &str) -> Vec<String> {
        let names = [
            concat!("on_window_", "should_close"),
            concat!("on_", "should_close"),
        ];
        names
            .iter()
            .flat_map(|n| call_bodies(src, n))
            .filter(|b| b.contains(concat!(".de", "fer(")))
            .map(|b| b.lines().take(3).collect::<Vec<_>>().join(" / "))
            .collect()
    }

    #[test]
    fn the_checker_sees_a_defer_inside_a_close_callback() {
        let bad = concat!(
            "window.on_window_",
            "should_close(cx, |_, cx| { cx.de",
            "fer(f); false });"
        );
        assert_eq!(offenders(bad).len(), 1);
        let good = concat!(
            "window.on_window_",
            "should_close(cx, |_, cx| { after_platform_callback(cx, f); false });\ncx.de",
            "fer(g);"
        );
        assert!(offenders(good).is_empty());
    }

    #[test]
    fn no_close_callback_in_the_app_or_the_ui_crate_uses_defer() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut files = Vec::new();
        sources(&root.join("src"), &mut files);
        sources(&root.join("../nekoterm-ui/src"), &mut files);
        assert!(files.len() > 50, "found only {} sources", files.len());
        let mut found = Vec::new();
        for f in files {
            let Ok(src) = std::fs::read_to_string(&f) else {
                continue;
            };
            for o in offenders(&src) {
                found.push(format!("{}: {o}", f.display()));
            }
        }
        assert!(
            found.is_empty(),
            "a close callback uses defer (use window_hub::after_platform_callback):\n{}",
            found.join("\n")
        );
    }
}

#[cfg(all(test, not(windows)))]
mod visor_gpui_tests {
    use super::*;

    #[gpui::test]
    fn toggle_visor_opens_hides_restores_and_handles_handoff(cx: &mut gpui::TestAppContext) {
        let store = Store::open_in_memory().expect("store");
        cx.update(|cx| {
            init_for_test(store, cx);
            assert_eq!(cx.global::<AppRuntime>().visor_window, None);
            assert!(!cx.global::<AppRuntime>().visor_visible);

            // Disabled by default: toggle_visor refuses cleanly without opening a window.
            assert!(toggle_visor(cx).is_none());
            assert_eq!(cx.global::<AppRuntime>().visor_window, None);

            // Enable ui.visor_enabled and toggle.
            let mut s = (*cx.global::<AppRuntime>().settings).clone();
            crate::visor::set_enabled(&mut s, true);
            update_settings_optimistic(Arc::new(s), cx);

            // First toggle opens the visor window.
            let h = toggle_visor(cx).expect("visor opened");
            let wid = h.window_id();
            assert_eq!(cx.global::<AppRuntime>().visor_window, Some(wid));
            assert!(cx.global::<AppRuntime>().visor_visible);

            // Second toggle hides it without closing it.
            let h2 = toggle_visor(cx).expect("visor toggled");
            assert_eq!(h2.window_id(), wid);
            assert!(!cx.global::<AppRuntime>().visor_visible);

            // Handoff with toggle_visor restores it.
            handle_handoff(
                crate::single_instance::Request {
                    toggle_visor: true,
                    ..Default::default()
                },
                cx,
            );
            assert_eq!(cx.global::<AppRuntime>().visor_window, Some(wid));
            assert!(cx.global::<AppRuntime>().visor_visible);
        });
    }
}
