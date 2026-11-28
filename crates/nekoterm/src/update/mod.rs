//! The app side of updates: when to check, the notice, the details dialog, the one setting.
//!
//! Everything that decides (what is signed, what is accepted, what is downloaded) is in
//! `nekoterm_core::update`; the rules about the notice are in [`state`]. This file runs them: one
//! [`UpdateController`] entity, owned by the root, that does the work off the UI thread.
//!
//! * The automatic check starts after a short delay and then once every 24 hours while the app
//!   runs ([`state::due`]); the stored time of the last completed check and the skipped version
//!   live in the settings table (`update.last_check`, `update.skipped_version`).
//! * It never runs in a temporary profile or under `NEKOTERM_DATA_DIR` (the test and end-to-end
//!   hook), unless a build with the cargo feature `update-test-hooks` is told where its test
//!   server is (`NEKOTERM_UPDATE_TEST_BASE`).
//! * Nothing is downloaded until the user clicks Install in the details dialog.
//! * Where an installer exists and can run (an installed Windows build), a verified installer is
//!   started by the root's quit path, so the unfinished-work questions run first. Everywhere else
//!   the notice says a new version exists and gives the fixed releases page address.

pub mod dialog;
mod hooks;
pub mod state;
mod strip;

use crate::app;
use crate::ui::palette;
use crate::ui::toast::ToastLevel;
use gpui::{AppContext, Context, EventEmitter, IntoElement, Render, Task, Window, div};
use nekoterm_core::update::{
    self, Config, Offer, Progress, Target, UpdateError, VerifiedFile, Version,
};
use nekoterm_store::settings::AppSettings;
use state::{Level, Machine, Phase, Report, Start};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// `--version` and the log say this when the build has the test overrides (see `hooks.rs`).
pub fn hooks_banner() -> Option<&'static str> {
    hooks::banner()
}

/// Settings row (generic key) with the time of the last completed check, seconds since the epoch.
pub const KEY_LAST_CHECK: &str = "update.last_check";
/// Settings row with the version the user chose to skip (`X.Y.Z`).
pub const KEY_SKIPPED: &str = "update.skipped_version";
/// Settings row with the version an installer was started for. At the next start, a running version
/// lower than it means the update did not happen (the app never sees the installer's exit code).
pub const KEY_PENDING: &str = "update.pending_version";

/// What the controller asks of the root.
pub enum UpdateEvent {
    /// Show the details dialog.
    OpenDetails,
    Toast(ToastLevel, String),
    /// The installer is verified and held: quit through the normal path and start it.
    InstallNow,
}

pub struct UpdateController {
    m: Machine,
    cfg: Config,
    running: Version,
    target: Target,
    /// The setting "Check for updates automatically".
    auto: bool,
    /// False under `NEKOTERM_DATA_DIR` and the like (see the module comment).
    env_eligible: bool,
    last_check: Option<u64>,
    /// No automatic check before this time (after a failed one), seconds since the epoch.
    retry_after: u64,
    /// The notice strip is shown.
    strip: bool,
    progress: Arc<Progress>,
    cancel: Arc<AtomicBool>,
    verified: Option<VerifiedFile>,
    /// Why the last install attempt failed, in plain words (shown in the dialog).
    problem: Option<String>,
    started: bool,
    /// When the installer was last started in this run.
    installer_started: Option<std::time::Instant>,
    _schedule: Option<Task<()>>,
    _ticker: Option<Task<()>>,
}

impl EventEmitter<UpdateEvent> for UpdateController {}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The directory downloads go to: `updates` under the app's data directory.
fn updates_dir() -> Option<PathBuf> {
    nekoterm_store::default_data_dir()
        .ok()
        .map(|d| d.join("updates"))
}

impl UpdateController {
    pub fn new() -> UpdateController {
        let (cfg, asked) = hooks::config();
        let running = Version::parse(env!("CARGO_PKG_VERSION")).unwrap_or(Version {
            major: 0,
            minor: 0,
            patch: 0,
        });
        UpdateController {
            m: Machine::default(),
            cfg,
            running,
            target: hooks::target(),
            auto: true,
            env_eligible: asked || std::env::var_os("NEKOTERM_DATA_DIR").is_none(),
            last_check: None,
            retry_after: 0,
            strip: false,
            progress: Arc::new(Progress::new()),
            cancel: Arc::new(AtomicBool::new(false)),
            verified: None,
            problem: None,
            started: false,
            installer_started: None,
            _schedule: None,
            _ticker: None,
        }
    }

    // ---- what the dialog and the strip read

    pub fn running(&self) -> Version {
        self.running
    }
    pub fn offer(&self) -> Option<&Offer> {
        self.m.offer.as_ref()
    }
    pub fn phase(&self) -> Phase {
        self.m.phase
    }
    pub fn progress(&self) -> (u64, u64) {
        (self.progress.done(), self.progress.total())
    }
    pub fn problem(&self) -> Option<&str> {
        self.problem.as_deref()
    }
    pub fn strip_visible(&self) -> bool {
        self.strip && self.m.offer.is_some()
    }
    /// Can this build install the offered version itself (an installer exists for this system, and
    /// this build can run it)?
    pub fn installable(&self) -> bool {
        self.m.offer.as_ref().is_some_and(|o| o.installer.is_some())
            && update::platform::installer_supported()
    }

    // ---- settings

    /// The settings were loaded or changed: take the setting and the stored times from them. The
    /// first call also starts the schedule and empties the `updates` directory.
    pub fn apply_settings(&mut self, s: &AppSettings, cx: &mut Context<Self>) {
        self.auto = s.check_updates;
        self.last_check = s.extra.get(KEY_LAST_CHECK).and_then(|v| v.as_u64());
        self.m.skipped = s
            .extra
            .get(KEY_SKIPPED)
            .and_then(|v| v.as_str())
            .and_then(Version::parse);
        if !self.started {
            self.started = true;
            self.check_pending(s, cx);
            if let Some(dir) = updates_dir() {
                // Old and partial downloads from earlier runs (off the UI thread).
                cx.background_spawn(async move { update::clean_updates_dir(&dir) })
                    .detach();
            }
            self.start_schedule(cx);
        }
        cx.notify();
    }

    /// Was an update started last time and not installed? Say so once, and clear the row.
    fn check_pending(&mut self, s: &AppSettings, cx: &mut Context<Self>) {
        let stored = s.extra.get(KEY_PENDING).map(|v| v.as_str().unwrap_or(""));
        match state::pending_outcome(stored, &self.running) {
            state::Pending::Nothing => return,
            state::Pending::ClearSilently => {}
            state::Pending::NotInstalled(v) => {
                let mut text = format!(
                    "The update to {v} was not installed; NekoTerm {} is still running.",
                    self.running
                );
                if let Some(log) = update::platform::installer_log_hint() {
                    text.push_str(&format!(" The installer's log is {log}."));
                }
                cx.emit(UpdateEvent::Toast(ToastLevel::Warning, text));
            }
        }
        self.store_write(
            |s| {
                s.extra.remove(KEY_PENDING);
            },
            cx,
        );
    }

    fn start_schedule(&mut self, cx: &mut Context<Self>) {
        self._schedule = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(hooks::start_delay()).await;
            loop {
                let alive = this.update(cx, |c, cx| c.tick(cx)).is_ok();
                if !alive {
                    return;
                }
                cx.background_executor().timer(state::TICK).await;
            }
        }));
    }

    /// The schedule looks at the clock.
    fn tick(&mut self, cx: &mut Context<Self>) {
        let eligible = self.env_eligible && !app::is_temporary(cx);
        if state::auto_check_now(
            self.auto,
            eligible,
            self.m.phase,
            now_secs(),
            self.last_check,
            self.retry_after,
        ) {
            self.start_check(false, cx);
        }
    }

    // ---- checking

    /// "Check for updates" (the palette action): always works, and always says what it found.
    pub fn manual_check(&mut self, cx: &mut Context<Self>) {
        self.start_check(true, cx);
    }

    fn start_check(&mut self, manual: bool, cx: &mut Context<Self>) {
        match self.m.start_check(manual) {
            Start::Joined => {}
            Start::Busy => {
                if manual {
                    if self.m.offer.is_some() {
                        cx.emit(UpdateEvent::OpenDetails);
                    } else {
                        cx.emit(UpdateEvent::Toast(
                            ToastLevel::Info,
                            "An update is being prepared.".into(),
                        ));
                    }
                }
            }
            Start::Started => {
                eprintln!(
                    "nekoterm: update: check started ({})",
                    if manual { "manual" } else { "automatic" }
                );
                let (cfg, running, target) = (self.cfg.clone(), self.running, self.target);
                cx.spawn(async move |this, cx| {
                    let r = cx
                        .background_spawn(async move { update::check(&cfg, &running, target) })
                        .await;
                    let _ = this.update(cx, |c, cx| c.finish_check(r, cx));
                })
                .detach();
            }
        }
    }

    fn finish_check(
        &mut self,
        r: Result<update::CheckOutcome, UpdateError>,
        cx: &mut Context<Self>,
    ) {
        let failed = r.as_ref().err().map(|e| e.to_string());
        let failed_none = r.is_ok();
        let Some(report) = self.m.finish_check(&self.running, r) else {
            return;
        };
        if let Some(why) = failed {
            // An automatic failure is silent; it is logged, and tried again in an hour.
            eprintln!("nekoterm: update check failed: {why}");
            self.retry_after = now_secs() + state::RETRY_SECS;
        }
        if let Some(o) = self.m.offer.as_ref() {
            eprintln!(
                "nekoterm: update: found {} (announced: {}, installer: {})",
                o.version,
                report.announce,
                o.installer.is_some()
            );
        } else if failed_none {
            eprintln!("nekoterm: update: no newer version");
        }
        self.apply_report(report, cx);
    }

    fn apply_report(&mut self, report: Report, cx: &mut Context<Self>) {
        if report.completed {
            let now = now_secs();
            self.last_check = Some(now);
            self.store_write(
                move |s| {
                    s.extra.insert(KEY_LAST_CHECK.into(), now.into());
                },
                cx,
            );
        }
        if let Some((level, text)) = report.toast {
            let level = match level {
                Level::Info => ToastLevel::Info,
                Level::Error => ToastLevel::Error,
            };
            cx.emit(UpdateEvent::Toast(level, text));
        }
        if report.announce {
            self.strip = true;
            self.problem = None;
        } else if self.m.offer.is_none() {
            self.strip = false;
        }
        if report.open_details {
            cx.emit(UpdateEvent::OpenDetails);
        }
        cx.notify();
    }

    fn store_write(
        &mut self,
        f: impl FnOnce(&mut AppSettings) + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        app::with_store(
            cx,
            move |svc| {
                if let Err(e) = svc.store().update_settings(f) {
                    eprintln!("nekoterm: could not save the update state: {e}");
                }
            },
            |_, _, _| {},
        );
    }

    // ---- the notice and the dialog's choices

    /// "Later" (and the notice's close button): hide the notice until the next check finds
    /// something. Nothing is remembered.
    pub fn later(&mut self, cx: &mut Context<Self>) {
        eprintln!("nekoterm: update: later");
        self.strip = false;
        cx.notify();
    }

    /// "Skip this version": the automatic check does not offer it again.
    pub fn skip(&mut self, cx: &mut Context<Self>) {
        if self.m.phase != Phase::Idle {
            return;
        }
        if let Some(v) = self.m.skip_offered() {
            eprintln!("nekoterm: update: skipped {v}");
            let text = v.to_string();
            self.store_write(
                move |s| {
                    s.extra.insert(KEY_SKIPPED.into(), text.into());
                },
                cx,
            );
        }
        self.strip = false;
        cx.notify();
    }

    // ---- installing

    /// "Install": download, verify, and then ask the root to quit and start the installer.
    pub fn install(&mut self, cx: &mut Context<Self>) {
        let Some(offer) = self.m.offer.clone() else {
            return;
        };
        if !self.installable() {
            return;
        }
        if self.verified.is_some() {
            cx.emit(UpdateEvent::InstallNow);
            return;
        }
        if self.m.phase != Phase::Idle {
            return;
        }
        let Some(dir) = updates_dir() else {
            self.problem = Some("NekoTerm has no folder to download into.".into());
            cx.notify();
            return;
        };
        self.problem = None;
        eprintln!("nekoterm: update: download started");
        self.m.phase = Phase::Downloading;
        self.progress = Arc::new(Progress::new());
        self.cancel = Arc::new(AtomicBool::new(false));
        let (cfg, progress, cancel) =
            (self.cfg.clone(), self.progress.clone(), self.cancel.clone());
        let version = self.running.to_string();
        // A download can take minutes: its own thread, not one of the shared workers.
        let (tx, rx) = futures::channel::oneshot::channel();
        let spawned = std::thread::Builder::new()
            .name("nekoterm-update".into())
            .spawn(move || {
                let r =
                    update::download_and_verify(&cfg, &version, &offer, &dir, &progress, &cancel);
                let _ = tx.send(r);
            });
        if spawned.is_err() {
            self.m.phase = Phase::Idle;
            self.problem = Some("NekoTerm could not start the download.".into());
            cx.notify();
            return;
        }
        cx.spawn(async move |this, cx| {
            let r = rx.await.unwrap_or(Err(UpdateError::Cancelled));
            let _ = this.update(cx, |c, cx| c.finish_download(r, cx));
        })
        .detach();
        self._ticker = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(150))
                    .await;
                let go = this
                    .update(cx, |c, cx| {
                        cx.notify();
                        c.m.phase == Phase::Downloading
                    })
                    .unwrap_or(false);
                if !go {
                    return;
                }
            }
        }));
        cx.notify();
    }

    fn finish_download(&mut self, r: Result<VerifiedFile, UpdateError>, cx: &mut Context<Self>) {
        match r {
            Ok(file) => {
                eprintln!("nekoterm: update: installer verified ({})", file.version());
                self.verified = Some(file);
                self.m.phase = Phase::Ready;
                cx.notify();
                cx.emit(UpdateEvent::InstallNow);
            }
            Err(UpdateError::Cancelled) => {
                self.m.phase = Phase::Idle;
                self.problem = None;
                cx.notify();
            }
            Err(e) => {
                eprintln!("nekoterm: update download failed: {e}");
                self.m.phase = Phase::Idle;
                self.problem = Some(e.to_string());
                cx.notify();
            }
        }
    }

    /// Cancel the running download (the partial file is deleted by the download itself).
    pub fn cancel_download(&mut self, cx: &mut Context<Self>) {
        self.cancel.store(true, Ordering::Relaxed);
        cx.notify();
    }

    /// Start the verified installer. Called by the root at the last moment of quitting, after the
    /// unfinished-work questions. Not run on Windows (see the README).
    pub fn start_installer(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        let since = self.installer_started.map(|t| t.elapsed().as_secs());
        if !state::may_start_installer(since) {
            return Err(
                "The installer was already started and may still be waiting for NekoTerm to close."
                    .into(),
            );
        }
        let file = self
            .verified
            .as_ref()
            .ok_or("no verified installer is ready")?;
        // Written before the installer starts, on this thread: the app quits right after.
        let pending = file.version().to_string();
        if let Some(svc) = app::services(cx)
            && let Err(e) = svc.store().update_settings(|s| {
                s.extra.insert(KEY_PENDING.into(), pending.into());
            })
        {
            eprintln!("nekoterm: could not store the pending update: {e}");
        }
        self.installer_started = Some(std::time::Instant::now());
        update::platform::start_installer(file.path())
            .map(|()| eprintln!("nekoterm: update: installer started"))
            .map_err(|e| format!("The installer could not be started ({e})."))
    }

    /// The fixed address to send people to where there is no installer.
    pub fn releases_page() -> &'static str {
        update::RELEASES_PAGE_URL
    }
}

impl Render for UpdateController {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        match (self.strip_visible(), self.offer()) {
            (true, Some(offer)) => strip::strip(&p, offer.version, cx).into_any_element(),
            _ => div().into_any_element(),
        }
    }
}
