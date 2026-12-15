//! The app side of updates: when to check, the notice, the details dialog, the one setting.
//!
//! Everything that decides (what is signed, what is accepted, what is downloaded) is in
//! `nekoterm_core::update`; the rules about the notice are in [`state`]. This file runs them: one
//! [`UpdateController`] entity, owned by the root, that does the work off the UI thread.
//!
//! * The automatic check starts after a short delay and then once every 24 hours (every 4 hours on
//!   the release-candidate channel) while the app runs ([`state::due`]); the stored time of the last completed check and the skipped version
//!   live in the settings table (`update.last_check`, `update.skipped_version`).
//! * It never runs in a temporary profile or under `NEKOTERM_DATA_DIR` (the test and end-to-end
//!   hook), unless a build with the cargo feature `update-test-hooks` is told where its test
//!   server is (`NEKOTERM_UPDATE_TEST_BASE`).
//! * Nothing is downloaded until the user clicks Install in the details dialog.
//! * Where an installer exists and can run (an installed Windows build), a verified installer is
//!   started by the root's quit path, so the unfinished-work questions run first (always asked
//!   when a session is live: the quit is caused by a download that finished, not by the person at
//!   that moment). Everywhere else the notice says a new version exists and gives the fixed
//!   releases page address.
//! * All of it (check, offer, download, verified file, cancel, quit, spawn guard, the stored last
//!   check and skipped version) is one [`state::Machine`] with unit-tested transitions.
//! * A build whose own version is not `X.Y.Z` or `X.Y.Z-rc.N` has updating switched off: no check, no offer.

pub mod dialog;
pub(crate) mod hooks;
pub mod mark;
pub mod restore;
pub mod state;
pub mod status;
mod strip;

use crate::app;
use crate::ui::palette;
use crate::ui::toast::ToastLevel;
use gpui::{AppContext, Context, EventEmitter, IntoElement, Render, Task, Window, div};
use nekoterm_core::update::{
    self, Config, Offer, Progress, Target, UpdateError, VerifiedFile, Version,
};
use nekoterm_store::settings::{AppSettings, UpdateChannel};
use state::{ChannelSwitch, DownloadEnd, InstallStep, Level, Machine, Phase, Report, Start};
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
/// Settings row with the version an installer was started for and the executable that started it
/// (`state::PendingRow`). At the next start of that executable, a running version lower than it
/// means the update did not happen (the app never sees the installer's exit code). Another
/// executable sharing the data folder (a portable exe beside an installed one) leaves it alone.
pub const KEY_PENDING: &str = "update.pending_version";

/// The running executable's full path as the pending-update row records it: resolved
/// (`canonicalize`) when it can be, so a link or a relative start names the same file.
pub(crate) fn this_exe() -> Option<String> {
    let raw = std::env::current_exe().ok()?;
    let canonical = std::fs::canonicalize(&raw).ok();
    Some(state::exe_path_text(
        &raw.to_string_lossy(),
        canonical.as_ref().map(|c| c.to_string_lossy()).as_deref(),
    ))
}

/// What the controller asks of the root.
pub enum UpdateEvent {
    /// Show the details dialog.
    OpenDetails,
    Toast(ToastLevel, String),
    /// The person clicked Install and the verified installer is there: quit through the normal
    /// path (the questions first) and start it.
    InstallNow,
    /// A download finished and is verified. The root proceeds to the install-quit only when the
    /// person is still looking at the Details dialog; otherwise it just says "ready to install".
    DownloadReady,
}

/// What is written to the settings table (the only two rows the app keeps for the notice).
enum Change {
    LastCheck(u64),
    Skipped(Version),
}

pub struct UpdateController {
    /// Everything about checking and installing, in one place ([`state`]).
    m: Machine<VerifiedFile>,
    cfg: Config,
    target: Target,
    /// Can this build run the installer of the offer? Asked once at start.
    installer_ok: bool,
    /// False under `NEKOTERM_DATA_DIR` and the like (see the module comment).
    env_eligible: bool,
    /// No automatic check before this time (after a failed one), seconds since the epoch.
    retry_after: u64,
    /// The notice strip is shown.
    strip: bool,
    progress: Arc<Progress>,
    cancel: Arc<AtomicBool>,
    /// Why the last install attempt failed, in plain words (shown in the dialog).
    problem: Option<String>,
    started: bool,
    /// The start-up clean-up of the `updates` folder has finished (a download waits for it).
    dir_ready: bool,
    /// The controller's own clock for the 70-second guard.
    epoch: std::time::Instant,
    _schedule: Option<Task<()>>,
    _ticker: Option<Task<()>>,
}

impl EventEmitter<UpdateEvent> for UpdateController {}

pub(crate) fn now_secs() -> u64 {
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
        let running = state::parse_running(env!("CARGO_PKG_VERSION"));
        if running.is_none() {
            // Never a fallback such as 0.0.0: that would offer every release forever.
            eprintln!(
                "nekoterm: update: this build's version ({}) is not X.Y.Z or X.Y.Z-rc.N; updating is off",
                env!("CARGO_PKG_VERSION")
            );
        }
        UpdateController {
            m: Machine::new(running),
            cfg,
            target: hooks::target(),
            installer_ok: update::platform::installer_supported(),
            env_eligible: asked || std::env::var_os("NEKOTERM_DATA_DIR").is_none(),
            retry_after: 0,
            strip: false,
            progress: Arc::new(Progress::new()),
            cancel: Arc::new(AtomicBool::new(false)),
            problem: None,
            started: false,
            dir_ready: false,
            epoch: std::time::Instant::now(),
            _schedule: None,
            _ticker: None,
        }
    }

    fn mono(&self) -> u64 {
        self.epoch.elapsed().as_secs()
    }

    // ---- what the dialog and the strip read

    /// The running version, `None` when this build's version does not parse (updating is off).
    pub fn running(&self) -> Option<Version> {
        self.m.running()
    }
    pub fn offer(&self) -> Option<&Offer> {
        self.m.offer()
    }
    pub fn phase(&self) -> Phase {
        self.m.phase()
    }
    /// A verified installer is held and nothing else is going on.
    pub fn ready(&self) -> bool {
        self.m.ready()
    }
    pub fn checking(&self) -> bool {
        self.m.checking()
    }
    /// Is Cancel meaningful (the download runs and no cancel was asked)?
    pub fn cancellable(&self) -> bool {
        self.m.cancellable()
    }
    pub fn progress(&self) -> (u64, u64) {
        (self.progress.done(), self.progress.total())
    }
    pub fn problem(&self) -> Option<&str> {
        self.problem.as_deref()
    }
    /// The channel a check goes to now (the choice, or the one that follows this build).
    pub fn channel(&self) -> update::Channel {
        self.m.channel()
    }
    /// The version the update mark announces (`mark::mark_version` over this controller's state).
    pub fn mark(&self) -> Option<Version> {
        self.m.mark()
    }
    /// Is updating on in this build (its version parses)?
    pub fn enabled(&self) -> bool {
        self.m.enabled()
    }
    /// Why the automatic check is not running (empty: it runs), for the Updates page.
    pub fn checks_off_reasons(&self, cx: &gpui::App) -> Vec<status::OffReason> {
        status::checks_off(self.m.auto(), !self.env_eligible, app::is_temporary(cx))
    }
    /// The version the person skipped, if any.
    pub fn skipped(&self) -> Option<Version> {
        let v = self.m.record().skipped();
        if state::skip_is_stale(v, self.m.running()) {
            None
        } else {
            v
        }
    }
    /// "Reset" next to the skipped version: the automatic check may announce it again.
    pub fn reset_skipped(&mut self, cx: &mut Context<Self>) {
        if let Some(v) = self.m.clear_skipped() {
            eprintln!("nekoterm: update: the skip of {v} was reset");
            self.clear_skipped_in_store(cx);
        }
        cx.notify();
    }

    fn clear_skipped_in_store(&mut self, cx: &mut Context<Self>) {
        self.store_write(
            |s| {
                s.extra.remove(KEY_SKIPPED);
            },
            cx,
        );
    }
    /// Seconds since the epoch of the last completed check, if any.
    pub fn last_check(&self) -> Option<u64> {
        self.m.record().last_check()
    }
    pub fn strip_visible(&self) -> bool {
        self.strip && self.m.offer().is_some()
    }
    /// Can this build install the offered version itself (an installer exists for this system, and
    /// this build can run it)?
    pub fn installable(&self) -> bool {
        self.m.offer().is_some_and(|o| o.installer.is_some()) && self.installer_ok
    }

    // ---- settings

    /// The settings were loaded or changed. The setting is taken every time; the stored last-check
    /// time and skipped version only the first time (after that the in-memory values are the truth,
    /// see [`state::Record`]). The first call also starts the schedule and empties the `updates`
    /// directory.
    pub fn apply_settings(&mut self, s: &AppSettings, cx: &mut Context<Self>) {
        self.m.set_auto(s.check_updates);
        let was_started = self.started;
        let choice = match s.update_channel {
            UpdateChannel::Follow => None,
            UpdateChannel::Stable => Some(update::Channel::Stable),
            UpdateChannel::Rc => Some(update::Channel::ReleaseCandidates),
        };
        if let ChannelSwitch::Changed { manual } = self.m.set_channel(choice)
            && was_started
        {
            // Nothing found on the other channel may survive: the offer and the notice are
            // gone (a download under way is cancelled, and its file dropped when it ends),
            // and the check is made again on this channel. A manual check stays manual, so
            // the person still gets an answer.
            self.strip = false;
            self.problem = None;
            eprintln!("nekoterm: update: channel is now {:?}", self.m.channel());
            if self.m.phase() == Phase::Downloading {
                self.cancel_download(cx);
            }
            if manual {
                self.start_check(true, cx);
            } else if self.auto_eligible(cx) {
                self.start_check(false, cx);
            }
            // The mark and the Settings row follow, whether or not a check was started.
            cx.notify();
        }
        self.m.load_record(
            s.extra.get(KEY_LAST_CHECK).and_then(|v| v.as_u64()),
            s.extra
                .get(KEY_SKIPPED)
                .and_then(|v| v.as_str())
                .and_then(Version::parse),
        );
        // An update was installed since the skip: the row would name a version that is not newer.
        if state::skip_is_stale(self.m.record().skipped(), self.m.running()) {
            self.reset_skipped(cx);
        }
        if !self.started {
            self.started = true;
            self.check_pending(s, cx);
            match updates_dir() {
                Some(dir) => {
                    // Old and partial downloads from earlier runs (off the UI thread). A download
                    // waits for it: it must not delete a file this run is writing.
                    cx.spawn(async move |this, cx| {
                        cx.background_spawn(async move { update::clean_updates_dir(&dir) })
                            .await;
                        let _ = this.update(cx, |c, _| c.dir_ready = true);
                    })
                    .detach();
                }
                None => self.dir_ready = true,
            }
        }
        self.sync_schedule(cx);
        cx.notify();
    }

    /// Was an update started last time and not installed? Say so once, and clear the row.
    fn check_pending(&mut self, s: &AppSettings, cx: &mut Context<Self>) {
        let Some(running) = self.m.running() else {
            return;
        };
        let this = this_exe();
        let Some(read) = s.extra.get(KEY_PENDING).cloned() else {
            return;
        };
        match state::pending_outcome(
            Some(&read),
            &running,
            this.as_deref(),
            cfg!(windows),
            now_secs(),
        ) {
            state::Pending::Nothing | state::Pending::NotMine => return,
            state::Pending::ClearSilently => {}
            state::Pending::NotInstalled(v) => {
                let mut text = format!(
                    "The update to {v} was not installed; NekoTerm {running} is still running."
                );
                if let Some(log) = update::platform::installer_log_hint() {
                    text.push_str(&format!(" The installer's log is {log}."));
                }
                cx.emit(UpdateEvent::Toast(ToastLevel::Warning, text));
            }
        }
        // Only the rows this executable acts on go; another executable's row stays.
        self.store_write(
            move |s| {
                state::clear_pending_rows(
                    &mut s.extra,
                    KEY_PENDING,
                    &read,
                    this.as_deref(),
                    cfg!(windows),
                    now_secs(),
                );
            },
            cx,
        );
    }

    fn sync_schedule(&mut self, cx: &mut Context<Self>) {
        if !self.auto_eligible(cx) {
            self._schedule = None;
            return;
        }
        if self._schedule.is_none() {
            self.start_schedule(cx);
        }
    }

    fn start_schedule(&mut self, cx: &mut Context<Self>) {
        self._schedule = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(hooks::start_delay()).await;
            loop {
                let next = this.update(cx, |c, cx| {
                    if !c.auto_eligible(cx) {
                        return None;
                    }
                    c.tick(cx);
                    let wait = state::next_check_wait(
                        now_secs(),
                        c.m.record().last_check(),
                        c.retry_after,
                        c.m.channel(),
                    );
                    if c.m.phase() == Phase::Started {
                        Some(wait.min(Duration::from_secs(state::INSTALLER_WAIT_SECS)))
                    } else {
                        Some(wait)
                    }
                });
                match next {
                    Ok(Some(wait)) => cx.background_executor().timer(wait).await,
                    Ok(None) => {
                        let _ = this.update(cx, |c, _| c._schedule = None);
                        return;
                    }
                    Err(_) => return,
                }
            }
        }));
    }

    /// May an automatic check run now? One rule for the schedule and for the re-check after a
    /// channel switch: updating is on for this build, the setting is on, this is not a test
    /// profile run, and not the temporary profile.
    fn auto_eligible(&self, cx: &gpui::App) -> bool {
        self.m.enabled() && self.m.auto() && self.env_eligible && !app::is_temporary(cx)
    }

    /// Does the automatic check run now? (Updating on in this build, the setting on, not a test
    /// profile run, not the temporary profile.)
    pub fn auto_checks_on(&self, cx: &gpui::App) -> bool {
        self.auto_eligible(cx)
    }

    /// A channel switch that happened while a download or an install was under way left a check
    /// owed: make it now, if an automatic check may run.
    fn recheck_if_owed(&mut self, cx: &mut Context<Self>) {
        if self.m.take_recheck() && self.auto_eligible(cx) {
            self.start_check(false, cx);
        }
    }

    /// The schedule looks at the clock.
    fn tick(&mut self, cx: &mut Context<Self>) {
        let before = self.m.phase();
        self.m.settle(self.mono());
        if self.m.phase() != before {
            cx.notify();
        }
        self.recheck_if_owed(cx);
        if state::auto_check_now(
            self.auto_eligible(cx),
            true,
            self.m.phase(),
            now_secs(),
            self.m.record().last_check(),
            self.retry_after,
            self.m.channel(),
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
        match self.m.start_check(manual, self.mono()) {
            Start::Disabled => {
                if manual {
                    cx.emit(UpdateEvent::Toast(
                        ToastLevel::Info,
                        "This build of NekoTerm cannot check for updates.".into(),
                    ));
                }
            }
            Start::Joined => {}
            Start::Busy => {
                if manual {
                    if self.m.offer().is_some() {
                        cx.emit(UpdateEvent::OpenDetails);
                    } else {
                        cx.emit(UpdateEvent::Toast(
                            ToastLevel::Info,
                            "An update is being prepared.".into(),
                        ));
                    }
                }
            }
            Start::Started(id) => {
                eprintln!(
                    "nekoterm: update: check started ({})",
                    if manual { "manual" } else { "automatic" }
                );
                let (cfg, target, channel) = (self.cfg.clone(), self.target, self.m.channel());
                let skipped = if manual {
                    None
                } else {
                    self.m.effective_skipped_for_check()
                };
                let filtered_skipped = skipped.is_some();
                let Some(running) = self.m.running() else {
                    return;
                };
                cx.spawn(async move |this, cx| {
                    let r = cx
                        .background_spawn(async move {
                            update::check_on(&cfg, &running, target, channel, skipped)
                        })
                        .await;
                    let _ = this.update(cx, |c, cx| c.finish_check(id, filtered_skipped, r, cx));
                })
                .detach();
            }
        }
    }

    fn finish_check(
        &mut self,
        id: u64,
        filtered_skipped: bool,
        r: Result<update::CheckOutcome, UpdateError>,
        cx: &mut Context<Self>,
    ) {
        let recheck_manual =
            state::should_recheck_without_skip(self.m.phase(), filtered_skipped, &r);
        let failed = r.as_ref().err().map(|e| e.to_string());
        let succeeded = r.is_ok();
        let only_skipped = matches!(
            r,
            Ok(update::CheckOutcome::NoUpdate(update::NoUpdate::Skipped))
        );
        let Some(report) = self.m.finish_check(id, r) else {
            eprintln!("nekoterm: update: a check result was dropped (not wanted any more)");
            cx.notify();
            return;
        };
        if recheck_manual {
            // A manual check joined an in-flight automatic check that skipped the only newer
            // release: re-run immediately without the skip filter so the user sees it at once.
            self.start_check(true, cx);
            cx.notify();
            return;
        }
        if let Some(why) = failed {
            // An automatic failure is silent; it is logged, and tried again in an hour.
            eprintln!("nekoterm: update check failed: {why}");
            self.retry_after = now_secs() + state::RETRY_SECS;
        }
        if let Some(o) = self.m.offer() {
            eprintln!(
                "nekoterm: update: found {} (announced: {}, installer: {})",
                o.version,
                report.announce,
                o.installer.is_some()
            );
        } else if only_skipped {
            eprintln!("nekoterm: update: no newer version (only the skipped one)");
        } else if succeeded {
            eprintln!("nekoterm: update: no newer version");
        }
        if report.dropped_file {
            eprintln!("nekoterm: update: the downloaded installer was dropped (another release)");
        }
        self.apply_report(report, cx);
    }

    fn apply_report(&mut self, report: Report, cx: &mut Context<Self>) {
        if report.completed {
            let now = now_secs();
            self.m.record_last_check(now);
            self.write_record(Change::LastCheck(now), cx);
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
        } else if self.m.offer().is_none() {
            self.strip = false;
        }
        if report.open_details {
            cx.emit(UpdateEvent::OpenDetails);
        }
        cx.notify();
    }

    /// The one place the two persisted notice values are written (memory was set by the machine).
    fn write_record(&mut self, change: Change, cx: &mut Context<Self>) {
        match change {
            Change::LastCheck(t) => self.store_write(
                move |s| {
                    s.extra.insert(KEY_LAST_CHECK.into(), t.into());
                },
                cx,
            ),
            Change::Skipped(v) => {
                let text = v.to_string();
                self.store_write(
                    move |s| {
                        s.extra.insert(KEY_SKIPPED.into(), text.into());
                    },
                    cx,
                )
            }
        }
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
        if let Some(v) = self.m.skip_offered() {
            eprintln!("nekoterm: update: skipped {v}");
            self.write_record(Change::Skipped(v), cx);
            self.strip = false;
        }
        cx.notify();
    }

    // ---- installing

    /// "Install": download and verify, or (when the installer is already verified) ask the root to
    /// quit and start it.
    pub fn install(&mut self, cx: &mut Context<Self>) {
        let step = self.m.install_click(self.installable(), self.mono());
        match step {
            InstallStep::Nothing | InstallStep::Busy => {}
            InstallStep::WaitForCheck => cx.emit(UpdateEvent::Toast(
                ToastLevel::Info,
                "NekoTerm is checking for updates. Click Install again in a moment.".into(),
            )),
            InstallStep::InstallerAlreadyStarted => cx.emit(UpdateEvent::Toast(
                ToastLevel::Info,
                "The installer was already started and may still be waiting for NekoTerm to close."
                    .into(),
            )),
            InstallStep::Quit => cx.emit(UpdateEvent::InstallNow),
            InstallStep::Download { lost } => {
                if let Some(why) = lost {
                    eprintln!("nekoterm: update: the held installer is not usable: {why}");
                }
                self.begin_download(cx);
            }
        }
        cx.notify();
    }

    /// The machine says `Downloading`; start the thread, or take that back.
    fn begin_download(&mut self, cx: &mut Context<Self>) {
        let Some(offer) = self.m.offer().cloned() else {
            self.m.download_not_started();
            return;
        };
        let dir = match updates_dir() {
            Some(d) if self.dir_ready => d,
            Some(_) => {
                self.m.download_not_started();
                self.problem = Some(
                    "NekoTerm is still tidying its download folder. Try again in a moment.".into(),
                );
                return;
            }
            None => {
                self.m.download_not_started();
                self.problem = Some("NekoTerm has no folder to download into.".into());
                return;
            }
        };
        let Some(running) = self.m.running() else {
            self.m.download_not_started();
            return;
        };
        self.problem = None;
        eprintln!("nekoterm: update: download started");
        self.progress = Arc::new(Progress::new());
        self.cancel = Arc::new(AtomicBool::new(false));
        let (cfg, progress, cancel) =
            (self.cfg.clone(), self.progress.clone(), self.cancel.clone());
        let clean_stale = self.m.verified().is_none();
        let version = running.to_string();
        // A download can take minutes: its own thread, not one of the shared workers.
        let (tx, rx) = futures::channel::oneshot::channel();
        let spawned = std::thread::Builder::new()
            .name("nekoterm-update".into())
            .spawn(move || {
                if clean_stale {
                    update::clean_updates_dir(&dir);
                }
                let r =
                    update::download_and_verify(&cfg, &version, &offer, &dir, &progress, &cancel);
                let _ = tx.send(r);
            });
        if spawned.is_err() {
            self.m.download_not_started();
            self.problem = Some("NekoTerm could not start the download.".into());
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
                        c.m.phase() == Phase::Downloading
                    })
                    .unwrap_or(false);
                if !go {
                    return;
                }
            }
        }));
    }

    fn finish_download(&mut self, r: Result<VerifiedFile, UpdateError>, cx: &mut Context<Self>) {
        let had_skipped = self.m.record().skipped().is_some();
        match self.m.download_finished(r) {
            DownloadEnd::Verified => {
                eprintln!("nekoterm: update: installer verified");
                self.problem = None;
                if had_skipped && self.m.record().skipped().is_none() {
                    self.clear_skipped_in_store(cx);
                }
                // Said in the notice too: if nobody is looking, this is how the person finds out.
                self.strip = true;
                cx.emit(UpdateEvent::DownloadReady);
            }
            DownloadEnd::Cancelled => {
                eprintln!("nekoterm: update: download cancelled");
                self.problem = None;
            }
            DownloadEnd::Failed(why) => {
                eprintln!("nekoterm: update download failed: {why}");
                self.problem = Some(why);
            }
            DownloadEnd::ChannelChanged => {
                eprintln!("nekoterm: update: download dropped (the update channel changed)");
                self.problem = None;
                self.strip = false;
            }
            DownloadEnd::Stale => {}
        }
        cx.notify();
        self.recheck_if_owed(cx);
    }

    /// Cancel the running download (the partial file is deleted by the download itself). Once it
    /// can no longer be honoured nothing happens.
    pub fn cancel_download(&mut self, cx: &mut Context<Self>) {
        if self.m.request_cancel() {
            self.cancel.store(true, Ordering::Relaxed);
        }
        cx.notify();
    }

    /// The person agreed to quit for the install. Before anything is shut down: is the verified
    /// file still there, and may an installer be started? `Err` is told to the person in plain
    /// words; nothing was changed in the app.
    pub fn commit_install_quit(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        let r = self.m.commit_quit(self.mono());
        if r.is_err() {
            cx.notify();
        }
        r
    }

    /// Start the verified installer. Called by the root at the last moment of quitting, after the
    /// unfinished-work questions and the shutdown. The pending row is written right before the
    /// spawn and removed again if the spawn fails; the 70-second guard starts only after a spawn
    /// that worked. `restart_file` is what the quit did about the restart file; it goes into the
    /// row so the next start can report a failed or missing file. On failure the verified file is
    /// dropped and the state is `Idle`. Not run on
    /// Windows (see the README).
    pub fn start_installer(
        &mut self,
        restart_file: restore::RestartFile,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let (path, version) = match self.m.verified() {
            Some(f) if self.m.phase() == Phase::Quitting => {
                (f.path().to_path_buf(), f.version().to_string())
            }
            _ => return Err("No verified installer is ready.".into()),
        };
        // Written before the installer starts, on this thread: the app quits right after.
        let services = app::services(cx);
        // The row names this executable too: only it reports on the update (audit 2 L11).
        let row = state::PendingRow {
            version: version.clone(),
            exe: this_exe(),
            written: now_secs(),
            restart_file,
        };
        if let Some(svc) = &services
            && let Err(e) = svc.store().update_settings(|s| {
                // One row per executable: another exe's row stays beside this one.
                state::upsert_pending(&mut s.extra, KEY_PENDING, &row, cfg!(windows), now_secs());
            })
        {
            eprintln!("nekoterm: could not store the pending update: {e}");
        }
        match update::platform::start_installer(&path) {
            Ok(()) => {
                self.m.installer_started(self.mono());
                // If the process stays alive past the 70-second guard (for example when the
                // installer exits or auto-checks are off), settle `Started` back to `Idle` once
                // the guard elapses so any pending channel recheck runs promptly.
                cx.spawn(async move |this, cx| {
                    cx.background_executor()
                        .timer(Duration::from_secs(state::INSTALLER_WAIT_SECS + 1))
                        .await;
                    let _ = this.update(cx, |c, cx| c.tick(cx));
                })
                .detach();
                eprintln!("nekoterm: update: installer started");
                Ok(())
            }
            Err(e) => {
                if let Some(svc) = &services
                    && let Err(e2) = svc.store().update_settings(|s| {
                        // The row just written, not another executable's.
                        state::clear_pending_rows(
                            &mut s.extra,
                            KEY_PENDING,
                            &row.to_value(),
                            this_exe().as_deref(),
                            cfg!(windows),
                            now_secs(),
                        );
                    })
                {
                    eprintln!("nekoterm: could not clear the pending update: {e2}");
                }
                eprintln!("nekoterm: update: the installer could not be started: {e}");
                self.m.installer_failed();
                self.recheck_if_owed(cx);
                self.strip = false;
                cx.notify();
                Err(format!(
                    "The installer could not be started ({e}). The update was not installed."
                ))
            }
        }
    }

    /// The version being installed: the offer, while the verified installer is the one for it.
    pub fn install_version(&self) -> Option<String> {
        let o = self.m.offer()?;
        let v = self.m.verified()?;
        (v.version().to_string() == o.version.to_string()).then(|| o.version.to_string())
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
            (true, Some(offer)) => {
                strip::strip(&p, offer.version, self.m.ready(), cx).into_any_element()
            }
            _ => div().into_any_element(),
        }
    }
}
