//! The rules of the update notice and of the install, with no UI and no network, in one place.
//!
//! **The install is one transaction with one state.** [`Machine`] holds everything that belongs
//! together: what the controller is doing ([`Phase`]), the offer, the verified installer file, the
//! cancel request, the 70-second "an installer was started" guard and the persisted record (last
//! check, skipped version). Every change is a method here, so each can be tested without gpui; the
//! controller (`mod.rs`) only runs what these say.
//!
//! ```text
//!   Idle ──check──▶ Checking ──▶ Idle            (an offer is kept, or dropped)
//!   Idle ──click Install, no file──▶ Downloading ──▶ Idle (+ a verified file: "ready to install")
//!   Idle + file ──click Install, file still valid──▶ [the root asks its questions]
//!        ──user confirms (commit_quit)──▶ Quitting ──spawn ok──▶ Started
//!                                              └─spawn failed: file dropped──▶ Idle (the app closes)
//! ```
//!
//! "Ready to install" is `Idle` with a verified file ([`Machine::ready`]); nothing is shut down for
//! an install until [`Machine::commit_quit`] has re-opened that file and agreed that an installer
//! may be started. A cancelled question changes nothing, so automatic checks go on.

use nekoterm_core::update::{
    Channel, CheckOutcome, NoUpdate, Offer, UpdateError, VerifiedFile, Version,
};

/// The automatic check runs about once in this time (seconds).
pub const INTERVAL_SECS: u64 = 24 * 60 * 60;
/// On the release-candidate channel (the default of a release-candidate build) the check runs about
/// every 4 hours: those builds change fast, and a person testing one wants the next one soon.
pub const RC_INTERVAL_SECS: u64 = 4 * 60 * 60;
/// After a failed automatic check, the next one waits this long (seconds).
pub const RETRY_SECS: u64 = 60 * 60;
/// How long after start-up the first automatic check waits.
pub const START_DELAY: std::time::Duration = std::time::Duration::from_secs(20);

/// Is an automatic check due? `last` is the stored time of the last completed check (seconds
/// since the epoch). A time in the future (the clock was set back) counts as due.
pub fn due(now: u64, last: Option<u64>, interval: u64) -> bool {
    match last {
        None => true,
        Some(l) => l > now || now - l >= interval,
    }
}

/// How often the automatic check runs on a channel (seconds).
pub fn interval_for(channel: Channel) -> u64 {
    match channel {
        Channel::Stable => INTERVAL_SECS,
        Channel::ReleaseCandidates => RC_INTERVAL_SECS,
    }
}

/// A skipped version that is not newer than the running build means nothing: the update to it (or to
/// something newer) was installed. The Updates page does not show it, and it is cleared.
pub fn skip_is_stale(skipped: Option<Version>, running: Option<Version>) -> bool {
    matches!((skipped, running), (Some(s), Some(r)) if s <= r)
}

/// The version this build runs, parsed strictly. `None` (never a fallback such as `0.0.0`, which
/// would offer every release forever) turns updating off.
pub fn parse_running(cargo_pkg_version: &str) -> Option<Version> {
    Version::parse(cargo_pkg_version)
}

/// What the controller is doing. One of these at a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Idle,
    /// A check is running. `manual`: a person asked (a manual request during an automatic check
    /// joins it and turns this on, so its result is reported).
    Checking {
        manual: bool,
    },
    /// The installer is being downloaded and verified.
    Downloading,
    /// The user agreed to quit for the install; the app is shutting down and will start the installer.
    Quitting,
    /// The installer was started (at that moment the app exits).
    Started,
}

/// What asking for a check did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Start {
    /// A new check must be started; its result must come back with this id.
    Started(u64),
    /// One is already running; this request joined it (no second request goes out).
    Joined,
    /// A download or an install-quit is in progress: no check now.
    Busy,
    /// This build does not know its own version: nothing is checked, ever.
    Disabled,
}

/// What a finished check means for the UI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    /// A message for a toast: level and text. Never for an automatic check that failed or found
    /// nothing.
    pub toast: Option<(Level, String)>,
    /// Show the notice strip for this offer.
    pub announce: bool,
    /// Open the details dialog (a manual check that found a version).
    pub open_details: bool,
    /// The check completed (not an error): store the time.
    pub completed: bool,
    /// The verified installer that was held is not wanted any more (the release it belonged to is
    /// gone or replaced by a newer one): it was deleted.
    pub dropped_file: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Info,
    Error,
}

/// What a click on Install means now.
#[derive(Debug, PartialEq, Eq)]
pub enum InstallStep {
    /// Nothing to install (no offer, or this build cannot install).
    Nothing,
    /// A check is running; the click is answered when it ends (the person is told to click again).
    WaitForCheck,
    /// A download or a quit is already in progress.
    Busy,
    /// An installer was started a moment ago and may still be waiting for this process to close.
    InstallerAlreadyStarted,
    /// Download now (the phase is `Downloading`). `lost` is set when a verified file was held and
    /// is gone: it was dropped, and the person is told why before a new download.
    Download { lost: Option<String> },
    /// The verified file is there: ask the questions, then call [`Machine::commit_quit`].
    Quit,
}

/// What a change of the channel setting did ([`Machine::set_channel`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelSwitch {
    /// The channel it leads to is the one in use.
    Same,
    /// Another channel. `manual`: a manual check was running and was dropped; restart it as manual.
    Changed { manual: bool },
}

/// How a download ended.
#[derive(Debug, PartialEq, Eq)]
pub enum DownloadEnd {
    /// Verified and held: "ready to install".
    Verified,
    /// Cancelled (a cancel that arrived after the file was verified counts: the file was deleted).
    Cancelled,
    /// Failed, in plain words.
    Failed(String),
    /// The channel changed during the download: the file and the offer were dropped; check again.
    ChannelChanged,
    /// Nobody waits for this result any more (it was deleted).
    Stale,
}

/// What the machine needs of a verified installer file: the part of `VerifiedFile` the rules use.
pub trait Held {
    fn version(&self) -> Version;
    /// Is the file still there, the one that was verified?
    fn revalidate(&self) -> Result<(), String>;
    /// Close and delete it.
    fn discard(self);
}

impl Held for VerifiedFile {
    fn version(&self) -> Version {
        VerifiedFile::version(self)
    }
    fn revalidate(&self) -> Result<(), String> {
        VerifiedFile::revalidate(self)
    }
    fn discard(self) {
        VerifiedFile::discard(self)
    }
}

/// What is stored between runs (settings rows `update.last_check`, `update.skipped_version`).
/// The app is the only writer of these two rows: they are read from the store once, at the first
/// load, and from then on this in-memory value is the truth. A settings reload that read the store
/// before one of our writes reached it cannot revert them.
#[derive(Debug, Default)]
pub struct Record {
    loaded: bool,
    last_check: Option<u64>,
    skipped: Option<Version>,
}

impl Record {
    pub fn last_check(&self) -> Option<u64> {
        self.last_check
    }
    pub fn skipped(&self) -> Option<Version> {
        self.skipped
    }
}

/// The install and check state of the app, in one place.
#[derive(Debug)]
pub struct Machine<F: Held> {
    running: Option<Version>,
    phase: Phase,
    offer: Option<Offer>,
    verified: Option<F>,
    /// A cancel was asked for during `Downloading`.
    cancel_requested: bool,
    /// The setting "Check for updates automatically".
    auto: bool,
    /// The person's choice of channel (`None`: follow this build). See [`Machine::channel`].
    channel_choice: Option<Channel>,
    /// The channel changed during a download or an install-quit: what that holds is from the old
    /// channel and goes when it ends ([`Machine::set_channel`]).
    channel_dirty: bool,
    /// A check on the current channel is owed (see [`Machine::take_recheck`]).
    recheck: bool,
    /// Which check a result belongs to; a result with another id is stale and dropped.
    check_id: u64,
    /// When (seconds on the controller's clock) an installer was last started successfully.
    started_at: Option<u64>,
    record: Record,
}

impl<F: Held> Machine<F> {
    /// `running` is `None` when the version of this build does not parse: updating is then off.
    pub fn new(running: Option<Version>) -> Machine<F> {
        Machine {
            running,
            phase: Phase::Idle,
            offer: None,
            verified: None,
            cancel_requested: false,
            auto: true,
            channel_choice: None,
            channel_dirty: false,
            recheck: false,
            check_id: 0,
            started_at: None,
            record: Record::default(),
        }
    }

    // ---- what the UI reads

    pub fn running(&self) -> Option<Version> {
        self.running
    }
    pub fn enabled(&self) -> bool {
        self.running.is_some()
    }
    /// The setting "Check for updates automatically".
    pub fn auto(&self) -> bool {
        self.auto
    }
    pub fn phase(&self) -> Phase {
        self.phase
    }
    pub fn offer(&self) -> Option<&Offer> {
        self.offer.as_ref()
    }
    pub fn record(&self) -> &Record {
        &self.record
    }
    /// The skipped version to pass to an automatic check: `None` when a verified installer for
    /// that version is currently held, so a release-candidate check never filters it out and
    /// discards the file.
    pub fn effective_skipped_for_check(&self) -> Option<Version> {
        let skipped = self.record.skipped?;
        if self
            .verified
            .as_ref()
            .is_some_and(|f| f.version() == skipped)
        {
            return None;
        }
        Some(skipped)
    }
    /// The version the update mark announces, or `None`. See [`super::mark::mark_version`].
    ///
    /// While a channel switch waits for a download or an install to end (`channel_dirty`) the offer
    /// is the old channel's: no mark. Any phase but `Idle` counts as a held installer, so a version
    /// the person skipped and then chose to install keeps its mark while it downloads.
    pub fn mark(&self) -> Option<Version> {
        if self.channel_dirty {
            return None;
        }
        super::mark::mark_version(
            self.running,
            self.offer.as_ref().map(|o| o.version),
            self.record.skipped,
            self.verified.is_some() || self.phase != Phase::Idle,
        )
    }
    pub fn verified(&self) -> Option<&F> {
        self.verified.as_ref()
    }
    /// A verified installer is held and nothing else is going on: "ready to install".
    pub fn ready(&self) -> bool {
        self.verified.is_some() && matches!(self.phase, Phase::Idle | Phase::Checking { .. })
    }
    pub fn checking(&self) -> bool {
        matches!(self.phase, Phase::Checking { .. })
    }
    /// Is Cancel meaningful? Only while the download runs and no cancel was asked yet.
    pub fn cancellable(&self) -> bool {
        self.phase == Phase::Downloading && !self.cancel_requested
    }

    // ---- settings and the stored record

    /// The setting changed. Turning it off while an automatic check runs drops that check: its
    /// result will be stale. (A manual request that joined it keeps it.)
    pub fn set_auto(&mut self, on: bool) {
        self.auto = on;
        if !on && self.phase == (Phase::Checking { manual: false }) {
            self.phase = Phase::Idle;
            self.check_id += 1;
        }
    }

    /// The channel a check goes to: the choice, else the one that follows this build (release
    /// candidates for an rc build, stable otherwise).
    pub fn channel(&self) -> Channel {
        match self.running {
            Some(r) => Channel::resolve(self.channel_choice, &r),
            None => self.channel_choice.unwrap_or(Channel::Stable),
        }
    }

    /// The channel setting changed. When the channel it leads to is another one, nothing found on
    /// the old one may survive: a running check is dropped (its result will be stale; a manual one
    /// is reported as manual in [`ChannelSwitch::Changed`] so the caller restarts it as manual), and
    /// an idle machine forgets its offer and its held installer. While a download or an install-quit
    /// is under way the machine is marked instead (`channel_dirty`): when that ends (the download
    /// finishes or is cancelled, the installer fails to start, the 70-second guard runs out) the
    /// offer and the file are dropped and [`Machine::take_recheck`] says to look again. An installer
    /// that has already been started cannot be recalled.
    pub fn set_channel(&mut self, choice: Option<Channel>) -> ChannelSwitch {
        let before = self.channel();
        self.channel_choice = choice;
        if self.channel() == before {
            return ChannelSwitch::Same;
        }
        let mut manual = false;
        match self.phase {
            Phase::Checking { manual: m } => {
                manual = m;
                self.phase = Phase::Idle;
                self.check_id += 1;
                self.offer = None;
                self.drop_file();
            }
            Phase::Idle => {
                self.offer = None;
                self.drop_file();
            }
            Phase::Downloading | Phase::Quitting | Phase::Started => self.channel_dirty = true,
        }
        ChannelSwitch::Changed { manual }
    }

    /// A channel switch left work for later (a download or install that was under way ended): look
    /// again on the new channel. True once, then false.
    pub fn take_recheck(&mut self) -> bool {
        std::mem::take(&mut self.recheck)
    }

    /// What was held for the old channel is dropped, now that nothing is running.
    fn forget_old_channel(&mut self) {
        if std::mem::take(&mut self.channel_dirty) {
            self.offer = None;
            self.drop_file();
            self.recheck = true;
        }
    }

    /// The store was read. Only the first call takes anything: after that the values are ours.
    pub fn load_record(&mut self, last_check: Option<u64>, skipped: Option<Version>) {
        if self.record.loaded {
            return;
        }
        self.record.loaded = true;
        self.record.last_check = last_check;
        self.record.skipped = skipped;
    }

    pub fn settle(&mut self, now: u64) {
        if self.phase == Phase::Started
            && may_start_installer(self.started_at.map(|t| now.saturating_sub(t)))
        {
            // The installer gave up waiting for us and we are still here: a new start is allowed
            // (the verified file, if still held, is ready again).
            self.phase = Phase::Idle;
            self.forget_old_channel();
        }
    }

    // ---- checking

    pub fn start_check(&mut self, manual: bool, now: u64) -> Start {
        if self.running.is_none() {
            return Start::Disabled;
        }
        self.settle(now);
        match self.phase {
            Phase::Idle => {
                self.phase = Phase::Checking { manual };
                self.check_id += 1;
                Start::Started(self.check_id)
            }
            Phase::Checking { manual: m } => {
                self.phase = Phase::Checking {
                    manual: m || manual,
                };
                Start::Joined
            }
            Phase::Downloading | Phase::Quitting | Phase::Started => Start::Busy,
        }
    }

    /// A check ended. Returns what to show; `None` when the result is stale (not the running
    /// check, or the setting was turned off for an automatic one) and was dropped.
    pub fn finish_check(
        &mut self,
        id: u64,
        result: Result<CheckOutcome, UpdateError>,
    ) -> Option<Report> {
        let running = self.running?;
        let Phase::Checking { manual } = self.phase else {
            return None;
        };
        if id != self.check_id {
            return None;
        }
        self.phase = Phase::Idle;
        if !manual && !self.auto {
            // The setting was turned off while the check ran: its result is not wanted.
            return None;
        }
        let mut dropped_file = false;
        let mut report = match result {
            Err(e) => Report {
                toast: manual.then(|| (Level::Error, format!("Could not check for updates. {e}"))),
                announce: false,
                open_details: false,
                completed: false,
                dropped_file: false,
            },
            Ok(CheckOutcome::NoUpdate(why)) => {
                self.offer = None;
                dropped_file = self.drop_file();
                Report {
                    toast: manual.then(|| (Level::Info, up_to_date_text(&running, why))),
                    announce: false,
                    open_details: false,
                    completed: true,
                    dropped_file: false,
                }
            }
            Ok(CheckOutcome::Available(offer)) => {
                // A held installer belongs to one version: a different offer makes it obsolete.
                if self.verified.as_ref().map(|f| f.version()) != Some(offer.version) {
                    dropped_file = self.drop_file();
                }
                let skipped = self.record.skipped == Some(offer.version);
                let show = manual || !skipped || self.verified.is_some();
                self.offer = Some(offer);
                Report {
                    toast: None,
                    announce: show,
                    open_details: manual,
                    completed: true,
                    dropped_file: false,
                }
            }
        };
        report.dropped_file = dropped_file;
        Some(report)
    }

    /// Delete the held installer, if any. Returns whether there was one.
    fn drop_file(&mut self) -> bool {
        match self.verified.take() {
            Some(f) => {
                f.discard();
                true
            }
            None => false,
        }
    }

    /// The completed check's time, remembered in memory (the caller writes it to the store).
    pub fn record_last_check(&mut self, t: u64) {
        self.record.last_check = Some(t);
    }

    /// The user chose "Skip this version" for the offered one: remembered in memory (the caller
    /// writes it to the store). A held installer for it is dropped. Only when nothing is running.
    pub fn skip_offered(&mut self) -> Option<Version> {
        if self.phase != Phase::Idle {
            return None;
        }
        let v = self.offer.as_ref()?.version;
        self.record.skipped = Some(v);
        self.drop_file();
        Some(v)
    }

    /// "Reset" next to the skipped version: the automatic check may offer it again. Remembered in
    /// memory (the caller removes the stored row). Returns the version that was skipped, if any.
    pub fn clear_skipped(&mut self) -> Option<Version> {
        self.record.skipped.take()
    }

    // ---- installing

    /// The user clicked Install (`installable`: this build can run an installer for the offer).
    pub fn install_click(&mut self, installable: bool, now: u64) -> InstallStep {
        if self.offer.is_none() || !installable || self.running.is_none() {
            return InstallStep::Nothing;
        }
        self.settle(now);
        match self.phase {
            Phase::Checking { .. } => return InstallStep::WaitForCheck,
            Phase::Downloading | Phase::Quitting => return InstallStep::Busy,
            Phase::Started => return InstallStep::InstallerAlreadyStarted,
            Phase::Idle => {}
        }
        if let Some(f) = self.verified.as_ref() {
            match f.revalidate() {
                Ok(()) => return InstallStep::Quit,
                Err(why) => {
                    // Not ready after all: reset, and download again (the person asked to install).
                    self.drop_file();
                    return self.begin_download(Some(why));
                }
            }
        }
        self.begin_download(None)
    }

    fn begin_download(&mut self, lost: Option<String>) -> InstallStep {
        self.phase = Phase::Downloading;
        self.cancel_requested = false;
        InstallStep::Download { lost }
    }

    /// The download could not be started after all (no folder, no thread): back to `Idle`.
    pub fn download_not_started(&mut self) {
        if self.phase == Phase::Downloading {
            self.phase = Phase::Idle;
            self.cancel_requested = false;
            self.forget_old_channel();
        }
    }

    /// Cancel was pressed. True when it can still be honoured (the download is running).
    pub fn request_cancel(&mut self) -> bool {
        if self.cancellable() {
            self.cancel_requested = true;
            true
        } else {
            false
        }
    }

    /// The download thread ended.
    pub fn download_finished(&mut self, r: Result<F, UpdateError>) -> DownloadEnd {
        if self.phase != Phase::Downloading {
            // Nobody waits for it: a file that arrives is not kept.
            if let Ok(f) = r {
                f.discard();
            }
            return DownloadEnd::Stale;
        }
        let cancelled = std::mem::take(&mut self.cancel_requested);
        self.phase = Phase::Idle;
        if std::mem::take(&mut self.channel_dirty) {
            // The channel changed while this ran: the file and the offer are from the old one.
            if let Ok(f) = r {
                f.discard();
            }
            self.cancel_requested = false;
            self.offer = None;
            self.drop_file();
            self.recheck = true;
            return DownloadEnd::ChannelChanged;
        }
        match r {
            Ok(f) if cancelled => {
                // Cancel wins until the app commits to quitting: the file is not kept.
                f.discard();
                DownloadEnd::Cancelled
            }
            Ok(f) => {
                let ver = f.version();
                self.verified = Some(f);
                if self.record.skipped == Some(ver) {
                    self.clear_skipped();
                }
                DownloadEnd::Verified
            }
            Err(UpdateError::Cancelled) => DownloadEnd::Cancelled,
            Err(e) => DownloadEnd::Failed(e.to_string()),
        }
    }

    /// The person agreed to quit for the install (the questions were answered, or none were
    /// needed): before anything is shut down, re-open the file and check that an installer may
    /// be started. `Ok`: the phase is `Quitting`; go ahead. `Err`: nothing may be shut down; the
    /// reason is in plain words, and a file that is gone was dropped (the state is `Idle`, a new
    /// download is possible).
    pub fn commit_quit(&mut self, now: u64) -> Result<(), String> {
        self.settle(now);
        match self.phase {
            Phase::Downloading => return Err("The installer is still downloading.".into()),
            Phase::Quitting => return Err("NekoTerm is already closing for the update.".into()),
            Phase::Started => {
                return Err(
                    "The installer was already started and may still be waiting for NekoTerm to close."
                        .into(),
                );
            }
            Phase::Checking { .. } | Phase::Idle => {}
        }
        let Some(f) = self.verified.as_ref() else {
            return Err("There is no verified installer to start.".into());
        };
        if let Err(why) = f.revalidate() {
            self.drop_file();
            if matches!(self.phase, Phase::Checking { .. }) {
                self.check_id += 1;
            }
            self.phase = Phase::Idle;
            return Err(format!(
                "The downloaded installer is gone ({why}). Click Install to download it again."
            ));
        }
        if matches!(self.phase, Phase::Checking { .. }) {
            // The running check no longer matters: the app is leaving.
            self.check_id += 1;
        }
        self.phase = Phase::Quitting;
        Ok(())
    }

    /// The installer was started (the spawn succeeded). Only now does the 70-second guard start.
    pub fn installer_started(&mut self, now: u64) {
        if self.phase == Phase::Quitting {
            self.phase = Phase::Started;
            self.started_at = Some(now);
        }
    }

    /// The installer could not be started: the verified file is dropped and the state is `Idle`
    /// again (a new download is possible). No guard time is set.
    pub fn installer_failed(&mut self) {
        if self.phase == Phase::Quitting {
            self.drop_file();
            self.phase = Phase::Idle;
            self.forget_old_channel();
        }
    }
}

fn up_to_date_text(running: &Version, why: NoUpdate) -> String {
    match why {
        NoUpdate::Older => format!(
            "NekoTerm {running} is newer than the latest release. There is nothing to update."
        ),
        NoUpdate::Skipped => format!(
            "NekoTerm {running} is up to date, apart from a version you skipped. Check again to see it."
        ),
        NoUpdate::NoPackage => format!(
            "A newer NekoTerm release exists, but it has no package for this computer. NekoTerm {running} is the latest one available for it."
        ),
        NoUpdate::NoRelease => {
            format!("NekoTerm {running} is up to date. No release has been published yet.")
        }
        _ => format!("NekoTerm {running} is up to date."),
    }
}

/// The setup waits this long for the app to exit; a second installer is not started inside it.
pub const INSTALLER_WAIT_SECS: u64 = 70;

/// May an installer be started now, `since` seconds after the last one was started (None: never)?
/// One apply at a time: while an earlier one may still be waiting for this process, no second one.
pub fn may_start_installer(since: Option<u64>) -> bool {
    since.is_none_or(|s| s >= INSTALLER_WAIT_SECS)
}

/// What the stored `update.pending_version` means at start-up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pending {
    /// Nothing stored.
    Nothing,
    /// Another executable started that update (the installed and a portable exe share one data
    /// folder): it is that one's to report. Leave the row alone, say nothing.
    NotMine,
    /// Clear the row, say nothing (the update happened, or the value is not a version).
    ClearSilently,
    /// The update to this version was started but the running version is lower: say so, clear the row.
    NotInstalled(Version),
}

/// A pending-update row older than this many days is cleared silently by any executable: the
/// one that wrote it is gone (deleted, moved) or no longer started, and a row nobody acts on must
/// not stay for ever.
pub const PENDING_ROW_DAYS: u64 = 30;

/// The pending-update row: the version an installer was started for, the executable that started
/// it (its full path; None when it could not be told), when (seconds since the epoch) and what
/// the quit did about the restart file, stored together as one value so they cannot disagree.
/// Only that executable acts on it at its next start (audit 2 L11).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingRow {
    pub version: String,
    pub exe: Option<String>,
    pub written: u64,
    pub restart_file: super::restore::RestartFile,
}

impl PendingRow {
    /// The stored form: `{"version": "X.Y.Z", "exe": "<path>" | null, "written": <secs>,
    /// "restart_file": {"written": n} | {"failed": "<reason>"}}`; the last field is left out when
    /// no restart file was meant to be written.
    pub fn to_value(&self) -> serde_json::Value {
        let mut v = serde_json::json!({ "version": self.version, "exe": self.exe, "written": self.written });
        if let (Some(f), Some(o)) = (self.restart_file.to_value(), v.as_object_mut()) {
            o.insert(super::restore::ROW_FIELD.to_string(), f);
        }
        v
    }
}

/// Is the stored row `o` fresh and this executable's (or anyone's, when it names none)?
fn row_is_mine(
    o: &serde_json::Map<String, serde_json::Value>,
    this_exe: Option<&str>,
    windows: bool,
    now: u64,
) -> bool {
    let Some(written) = o.get("written").and_then(|w| w.as_u64()) else {
        return false;
    };
    if now.saturating_sub(written) > PENDING_ROW_DAYS * 24 * 60 * 60 {
        return false;
    }
    match o.get("exe") {
        None | Some(serde_json::Value::Null) => true,
        Some(serde_json::Value::String(exe)) => {
            this_exe.is_some_and(|me| same_exe(exe, me, windows))
        }
        Some(_) => false,
    }
}

/// Drop the `restart_file` field from this executable's rows once the start has reported it, so
/// it is said once, whether or not the row itself is cleared (the update check may not run).
/// True when the stored value changed.
pub fn clear_restart_file(
    extra: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    this_exe: Option<&str>,
    windows: bool,
    now: u64,
) -> bool {
    let Some(serde_json::Value::Array(rows)) = extra.get_mut(key) else {
        return false;
    };
    let mut changed = false;
    for row in rows {
        if let Some(o) = row.as_object_mut()
            && row_is_mine(o, this_exe, windows, now)
            && o.remove(super::restore::ROW_FIELD).is_some()
        {
            changed = true;
        }
    }
    changed
}

/// A row without its `restart_file` field: rows are the same row whatever the field says.
fn without_restart_field(row: &serde_json::Value) -> serde_json::Value {
    let mut r = row.clone();
    if let Some(o) = r.as_object_mut() {
        o.remove(super::restore::ROW_FIELD);
    }
    r
}

/// What the quit recorded about the restart file for the executable `this_exe` (None: its path is
/// unknown): the newest fresh row this executable owns (or one whose executable was not known).
/// `NotWanted` when there is no such row or it carries no field.
pub fn restart_file_expected(
    stored: Option<&serde_json::Value>,
    this_exe: Option<&str>,
    windows: bool,
    now: u64,
) -> super::restore::RestartFile {
    use super::restore::RestartFile;
    let Some(value) = stored else {
        return RestartFile::NotWanted;
    };
    pending_rows(value)
        .into_iter()
        .filter_map(|r| {
            let o = r.as_object()?;
            if !row_is_mine(o, this_exe, windows, now) {
                return None;
            }
            Some((o.get("written")?.as_u64()?, RestartFile::from_row(r)))
        })
        .max_by_key(|(written, _)| *written)
        .map(|(_, f)| f)
        .unwrap_or(RestartFile::NotWanted)
}

/// The running executable's path as the row records it: the resolved path when there is one,
/// else the path the OS reported. Linux reports a binary replaced while it runs as
/// `<path> (deleted)`, which does not resolve: the row keeps `<path>`, the file that was running.
pub fn exe_path_text(raw: &str, canonical: Option<&str>) -> String {
    match canonical {
        Some(c) => c.to_string(),
        None => raw.strip_suffix(" (deleted)").unwrap_or(raw).to_string(),
    }
}

/// Are two executable paths (as [`PendingRow::exe`] holds them) the same file? On Windows
/// (`windows`) case does not matter, `/` is `\`, and the `\\?\` (or `\\?\UNC\`) prefix and a
/// trailing separator do not count. Elsewhere they are compared as they are.
pub fn same_exe(a: &str, b: &str, windows: bool) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if !windows {
        return a == b;
    }
    fn norm(s: &str) -> String {
        let s = s.replace('/', "\\");
        let s = if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{rest}")
        } else {
            s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
        };
        s.trim_end_matches('\\').to_lowercase()
    }
    let (a, b) = (norm(a), norm(b));
    !a.is_empty() && a == b
}

/// The rows a stored pending value holds: an array of rows (one per executable, audit 3 P8), or
/// one row or bare version as earlier versions wrote it.
fn pending_rows(value: &serde_json::Value) -> Vec<&serde_json::Value> {
    match value {
        serde_json::Value::Array(rows) => rows.iter().collect(),
        one => vec![one],
    }
}

/// What the stored pending value means to the executable `this_exe` (None: its path is unknown)
/// at `now` (seconds since the epoch). It holds one row per executable that started an installer
/// (the installed and a portable exe share one data folder). Per row:
/// - a bare version (written before rows named their executable), or a row whose executable was
///   not known when it was written (`exe: null`): anyone's, the next start reports it once;
/// - a row older than [`PENDING_ROW_DAYS`]: cleared without a notice, whoever starts;
/// - a row written by another executable: [`Pending::NotMine`], left alone;
/// - else by the version, parsed strictly. Anything malformed is cleared without a notice.
///
/// Over all rows: a not-installed update wins, then a silent clear, then "not mine".
pub fn pending_outcome(
    stored: Option<&serde_json::Value>,
    running: &Version,
    this_exe: Option<&str>,
    windows: bool,
    now: u64,
) -> Pending {
    let Some(value) = stored else {
        return Pending::Nothing;
    };
    let mut best = Pending::Nothing;
    for row in pending_rows(value) {
        match row_outcome(row, Some(running), this_exe, windows, now) {
            n @ Pending::NotInstalled(_) => return n,
            Pending::ClearSilently => best = Pending::ClearSilently,
            Pending::NotMine if best == Pending::Nothing => best = Pending::NotMine,
            _ => {}
        }
    }
    if matches!(value, serde_json::Value::Array(rows) if rows.is_empty()) {
        return Pending::ClearSilently;
    }
    best
}

fn row_outcome(
    value: &serde_json::Value,
    running: Option<&Version>,
    this_exe: Option<&str>,
    windows: bool,
    now: u64,
) -> Pending {
    let text = match value {
        serde_json::Value::String(s) => s.as_str(),
        serde_json::Value::Object(o) => {
            let (Some(version), Some(written)) = (
                o.get("version").and_then(|v| v.as_str()),
                o.get("written").and_then(|v| v.as_u64()),
            ) else {
                return Pending::ClearSilently;
            };
            if now.saturating_sub(written) > PENDING_ROW_DAYS * 24 * 60 * 60 {
                return Pending::ClearSilently;
            }
            match o.get("exe") {
                None | Some(serde_json::Value::Null) => {}
                Some(serde_json::Value::String(exe)) => {
                    if !this_exe.is_some_and(|me| same_exe(exe, me, windows)) {
                        return Pending::NotMine;
                    }
                }
                Some(_) => return Pending::ClearSilently,
            }
            version
        }
        _ => return Pending::ClearSilently,
    };
    match Version::parse(text) {
        None => Pending::ClearSilently,
        Some(v) if running.is_some_and(|r| *r < v) => Pending::NotInstalled(v),
        Some(_) => Pending::ClearSilently,
    }
}

/// Store `row` under `key` next to the rows of other executables: a row of the same executable
/// (or one whose executable is unknown, or a stale or malformed one) is replaced or dropped, the
/// rest stay. One row per executable, so the installed and a portable exe no longer overwrite
/// each other.
pub fn upsert_pending(
    extra: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    row: &PendingRow,
    windows: bool,
    now: u64,
) {
    let mut rows: Vec<serde_json::Value> = extra
        .get(key)
        .map(|v| pending_rows(v).into_iter().cloned().collect())
        .unwrap_or_default();
    rows.retain(|r| keep_row_beside(r, row.exe.as_deref(), windows, now));
    rows.push(row.to_value());
    extra.insert(key.to_string(), serde_json::Value::Array(rows));
}

/// Is `other` still worth keeping when `exe` writes a row of its own?
fn keep_row_beside(other: &serde_json::Value, exe: Option<&str>, windows: bool, now: u64) -> bool {
    let Some(o) = other.as_object() else {
        return false;
    };
    let (Some(_), Some(written)) = (
        o.get("version").and_then(|v| v.as_str()),
        o.get("written").and_then(|v| v.as_u64()),
    ) else {
        return false;
    };
    if now.saturating_sub(written) > PENDING_ROW_DAYS * 24 * 60 * 60 {
        return false;
    }
    match (o.get("exe").and_then(|e| e.as_str()), exe) {
        (Some(theirs), Some(mine)) => !same_exe(theirs, mine, windows),
        (Some(_), None) => true,
        // Unknown executable: anyone's row, replaced by this write.
        (None, _) => false,
    }
}

/// Remove the rows the executable `this_exe` acted on at its start. `read` is the value this
/// start read: of its rows, those this executable acts on (its own, anyone's, the stale or
/// malformed ones) are removed from what is stored now, and only if they are still there as they
/// were read. A row written since (another executable's, or this one's newer) stays (audit 2
/// L11 (e)). The key goes when none is left. True when the stored value changed.
pub fn clear_pending_rows(
    extra: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    read: &serde_json::Value,
    this_exe: Option<&str>,
    windows: bool,
    now: u64,
) -> bool {
    let Some(value) = extra.get(key) else {
        return false;
    };
    let acted: Vec<serde_json::Value> = pending_rows(read)
        .into_iter()
        .filter(|r| row_outcome(r, None, this_exe, windows, now) != Pending::NotMine)
        .map(without_restart_field)
        .collect();
    let all = pending_rows(value);
    let kept: Vec<serde_json::Value> = all
        .iter()
        .filter(|r| !acted.contains(&without_restart_field(r)))
        .map(|r| (*r).clone())
        .collect();
    if kept.len() == all.len() {
        return false;
    }
    if kept.is_empty() {
        extra.remove(key);
    } else {
        extra.insert(key.to_string(), serde_json::Value::Array(kept));
    }
    true
}

/// A download finished and is verified: may the app go on to quit for the install by itself? Only
/// when the person is still looking at the Details dialog (it is the topmost dialog) and no quit is
/// under way or being asked. Otherwise the update just becomes "ready to install".
pub fn proceed_after_download(details_dialog_on_top: bool, quit_in_progress: bool) -> bool {
    details_dialog_on_top && !quit_in_progress
}

/// Must a quit ask about the live sessions? A plain quit asks when "confirm on close" is on. An
/// install-quit asks whenever a session is live: it is caused by a download that finished, not by the
/// person at that moment.
pub fn ask_about_sessions(install: bool, confirm_on_close: bool, live: usize) -> bool {
    live > 0 && (install || confirm_on_close)
}

/// True when an automatic check that filtered out a skipped version was joined by a manual check
/// and came back with only that skipped release, so the controller should immediately re-check
/// without the skip filter instead of telling the user to check again.
pub fn should_recheck_without_skip(
    phase: Phase,
    filtered_skipped: bool,
    result: &Result<CheckOutcome, UpdateError>,
) -> bool {
    filtered_skipped
        && matches!(phase, Phase::Checking { manual: true })
        && matches!(result, Ok(CheckOutcome::NoUpdate(NoUpdate::Skipped)))
}

/// Should the schedule start an automatic check now?
pub fn auto_check_now(
    enabled: bool,
    eligible: bool,
    phase: Phase,
    now: u64,
    last: Option<u64>,
    retry_after: u64,
    channel: Channel,
) -> bool {
    enabled
        && eligible
        && phase == Phase::Idle
        && now >= retry_after
        && due(now, last, interval_for(channel))
}

/// Duration to sleep before checking again while automatic updates are eligible, clamped to
/// `[60s, 3600s]`.
pub fn next_check_wait(
    now: u64,
    last: Option<u64>,
    retry_after: u64,
    channel: Channel,
) -> std::time::Duration {
    let interval = interval_for(channel);
    let due_remaining = match last {
        None => 0,
        Some(l) if l > now => 0,
        Some(l) => interval.saturating_sub(now - l),
    };
    let retry_remaining = retry_after.saturating_sub(now);
    let remaining = due_remaining.max(retry_remaining);
    std::time::Duration::from_secs(remaining).clamp(
        std::time::Duration::from_secs(60),
        std::time::Duration::from_secs(3600),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    fn v(a: u32, b: u32, c: u32) -> Version {
        Version::new(a, b, c)
    }

    fn offer(ver: Version) -> Offer {
        Offer {
            version: ver,
            title: String::new(),
            notes: String::new(),
            installer: None,
        }
    }

    /// A stand-in for the verified file: what it says about itself, and a log of what happened to it.
    #[derive(Debug)]
    struct Fake {
        version: Version,
        valid: Rc<RefCell<Result<(), String>>>,
        discarded: Rc<RefCell<bool>>,
    }

    impl Held for Fake {
        fn version(&self) -> Version {
            self.version
        }
        fn revalidate(&self) -> Result<(), String> {
            self.valid.borrow().clone()
        }
        fn discard(self) {
            *self.discarded.borrow_mut() = true;
        }
    }

    type Probe = (Rc<RefCell<Result<(), String>>>, Rc<RefCell<bool>>);

    fn fake(ver: Version) -> (Fake, Probe) {
        let valid = Rc::new(RefCell::new(Ok(())));
        let discarded = Rc::new(RefCell::new(false));
        (
            Fake {
                version: ver,
                valid: valid.clone(),
                discarded: discarded.clone(),
            },
            (valid, discarded),
        )
    }

    fn machine() -> Machine<Fake> {
        Machine::new(Some(v(0, 1, 0)))
    }

    /// A machine that has an offer for 0.2.0 and is Idle.
    fn offered() -> Machine<Fake> {
        let mut m = machine();
        let Start::Started(id) = m.start_check(true, 0) else {
            panic!("not started")
        };
        m.finish_check(id, Ok(CheckOutcome::Available(offer(v(0, 2, 0)))));
        assert!(m.offer().is_some());
        m
    }

    /// A machine that holds a verified file for 0.2.0.
    fn ready() -> (Machine<Fake>, Probe) {
        let mut m = offered();
        assert_eq!(
            m.install_click(true, 0),
            InstallStep::Download { lost: None }
        );
        let (f, probe) = fake(v(0, 2, 0));
        assert_eq!(m.download_finished(Ok(f)), DownloadEnd::Verified);
        assert!(m.ready());
        (m, probe)
    }

    #[test]
    fn due_after_a_day_or_when_never_checked_or_the_clock_went_back() {
        let i = INTERVAL_SECS;
        assert!(due(1_000, None, i));
        assert!(!due(1_000 + i - 1, Some(1_000), i));
        assert!(due(1_000 + i, Some(1_000), i));
        assert!(due(10, Some(1_000), i), "a stored time in the future");
    }

    #[test]
    fn release_candidates_are_checked_every_four_hours_and_final_builds_once_a_day() {
        assert_eq!(interval_for(Channel::ReleaseCandidates), 4 * 60 * 60);
        assert_eq!(interval_for(Channel::Stable), 24 * 60 * 60);
        // Through the schedule: 5 hours after the last check is due on the rc channel, not on stable.
        let at = |h: u64, ch| {
            auto_check_now(
                true,
                true,
                Phase::Idle,
                1_000 + h * 3600,
                Some(1_000),
                0,
                ch,
            )
        };
        assert!(at(5, Channel::ReleaseCandidates));
        assert!(!at(5, Channel::Stable));
        assert!(!at(3, Channel::ReleaseCandidates), "not before four hours");
        assert!(at(24, Channel::Stable));
    }

    #[test]
    fn the_schedule_needs_the_setting_eligibility_idleness_and_the_retry_wait() {
        let ok = |e, el, ph, now, last, retry| {
            auto_check_now(e, el, ph, now, last, retry, Channel::Stable)
        };
        assert!(ok(true, true, Phase::Idle, 100_000, None, 0));
        assert!(
            !ok(false, true, Phase::Idle, 100_000, None, 0),
            "setting off"
        );
        assert!(
            !ok(true, false, Phase::Idle, 100_000, None, 0),
            "temporary profile or test dir"
        );
        for p in [
            Phase::Checking { manual: false },
            Phase::Downloading,
            Phase::Quitting,
            Phase::Started,
        ] {
            assert!(!ok(true, true, p, 100_000, None, 0), "{p:?}");
        }
        assert!(
            !ok(true, true, Phase::Idle, 100_000, None, 100_001),
            "waiting after a failure"
        );
        assert!(
            !ok(true, true, Phase::Idle, 100_000, Some(99_000), 0),
            "checked an hour ago"
        );
    }

    #[test]
    fn the_version_of_this_build_parses_and_a_bad_one_turns_updating_off() {
        // The real value: if this stops parsing, updating would silently be off.
        assert!(
            parse_running(env!("CARGO_PKG_VERSION")).is_some(),
            "{} does not parse as X.Y.Z or X.Y.Z-rc.N",
            env!("CARGO_PKG_VERSION")
        );
        for bad in ["", "1", "1.2", "1.2.3-rc1", "1.2.3.4", "v1.2.3", "x.y.z"] {
            assert_eq!(parse_running(bad), None, "{bad}");
        }
        // Disabled: no check starts, no offer, no install, whatever is asked.
        let mut m: Machine<Fake> = Machine::new(parse_running("1.2.3-rc1"));
        assert!(!m.enabled());
        assert_eq!(m.start_check(true, 0), Start::Disabled);
        assert_eq!(m.start_check(false, 0), Start::Disabled);
        assert_eq!(m.phase(), Phase::Idle);
        assert!(m.offer().is_none());
        assert_eq!(m.install_click(true, 0), InstallStep::Nothing);
        assert!(
            m.finish_check(1, Ok(CheckOutcome::Available(offer(v(9, 9, 9)))))
                .is_none()
        );
        assert!(m.offer().is_none());
    }

    #[test]
    fn the_channel_follows_the_build_and_a_choice_wins() {
        let rc = parse_running("1.2.3-rc.1").expect("parses");
        let mut m: Machine<Fake> = Machine::new(Some(rc));
        assert_eq!(m.channel(), Channel::ReleaseCandidates);
        assert!(changed(&mut m, Some(Channel::Stable)));
        assert_eq!(m.channel(), Channel::Stable);
        assert!(!changed(&mut m, Some(Channel::Stable)), "no change");
        assert!(changed(&mut m, None));
        assert_eq!(m.channel(), Channel::ReleaseCandidates);
        let mut f = machine();
        assert_eq!(f.channel(), Channel::Stable);
        assert!(changed(&mut f, Some(Channel::ReleaseCandidates)));
        assert_eq!(f.channel(), Channel::ReleaseCandidates);
        // Choosing what "follow" already leads to changes nothing.
        let mut g = machine();
        assert!(!changed(&mut g, Some(Channel::Stable)));
    }

    #[test]
    fn no_mark_for_an_offer_of_the_old_channel_while_a_switch_waits_for_a_download() {
        let mut m = offered();
        assert_eq!(m.mark(), Some(v(0, 2, 0)));
        assert_eq!(
            m.install_click(true, 0),
            InstallStep::Download { lost: None }
        );
        assert!(m.mark().is_some(), "a download of the offer shows it");
        // The channel changes during the download: the offer is the old channel's until it ends.
        assert!(changed(&mut m, Some(Channel::ReleaseCandidates)));
        assert!(m.offer().is_some());
        assert_eq!(m.mark(), None);
    }

    #[test]
    fn a_skipped_version_keeps_its_mark_while_its_installer_downloads() {
        let mut m = offered();
        m.skip_offered();
        assert_eq!(m.mark(), None, "skipped and idle: hidden");
        // The person then installs it anyway (from the manual check's Details).
        assert_eq!(
            m.install_click(true, 0),
            InstallStep::Download { lost: None }
        );
        assert_eq!(m.mark(), Some(v(0, 2, 0)), "not while it downloads");
    }

    #[test]
    fn a_channel_switch_drops_the_offer_the_file_and_a_running_check() {
        let (mut m, (_, discarded)) = ready();
        assert!(changed(&mut m, Some(Channel::ReleaseCandidates)));
        assert!(m.offer().is_none());
        assert!(m.verified().is_none());
        assert!(*discarded.borrow());
        // A check that was running for the old channel is stale.
        let mut c = machine();
        let Start::Started(id) = c.start_check(false, 0) else {
            panic!()
        };
        assert!(changed(&mut c, Some(Channel::ReleaseCandidates)));
        assert_eq!(c.phase(), Phase::Idle);
        assert!(
            c.finish_check(id, Ok(CheckOutcome::Available(offer(v(0, 2, 0)))))
                .is_none()
        );
        assert!(c.offer().is_none());
    }

    fn changed(m: &mut Machine<Fake>, c: Option<Channel>) -> bool {
        matches!(m.set_channel(c), ChannelSwitch::Changed { .. })
    }

    const TO_RC: Option<Channel> = Some(Channel::ReleaseCandidates);

    #[test]
    fn a_switch_during_a_download_drops_the_file_and_the_offer_when_it_ends() {
        let mut d = offered();
        d.install_click(true, 0);
        assert_eq!(d.phase(), Phase::Downloading);
        assert_eq!(
            d.set_channel(TO_RC),
            ChannelSwitch::Changed { manual: false }
        );
        // The running download is not interrupted by the machine itself.
        assert_eq!(d.phase(), Phase::Downloading);
        let (f, (_, discarded)) = fake(v(0, 2, 0));
        assert_eq!(d.download_finished(Ok(f)), DownloadEnd::ChannelChanged);
        assert!(*discarded.borrow(), "the file is deleted");
        assert!(d.verified().is_none());
        assert!(d.offer().is_none());
        assert_eq!(d.phase(), Phase::Idle);
        assert!(!d.ready());
        assert!(d.take_recheck(), "a new check is owed");
        assert!(!d.take_recheck(), "once");
    }

    #[test]
    fn a_switch_during_a_download_that_is_cancelled_or_fails_still_clears_the_offer() {
        for end in 0..2 {
            let mut d = offered();
            d.install_click(true, 0);
            assert!(changed(&mut d, TO_RC));
            let r = if end == 0 {
                Err(UpdateError::Cancelled)
            } else {
                Err(UpdateError::Status(500))
            };
            assert_eq!(d.download_finished(r), DownloadEnd::ChannelChanged);
            assert!(d.offer().is_none());
            assert!(d.take_recheck());
        }
        // The download could not even start.
        let mut d = offered();
        d.install_click(true, 0);
        assert!(changed(&mut d, TO_RC));
        d.download_not_started();
        assert!(d.offer().is_none());
        assert!(d.take_recheck());
    }

    #[test]
    fn a_switch_during_the_install_quit_clears_the_old_offer_if_the_installer_fails() {
        let (mut m, (_, discarded)) = ready();
        assert_eq!(m.commit_quit(0), Ok(()));
        assert_eq!(m.phase(), Phase::Quitting);
        assert!(changed(&mut m, TO_RC));
        // Nothing is dropped while the quit is under way (the installer may still start).
        assert_eq!(m.phase(), Phase::Quitting);
        assert!(m.offer().is_some() && m.verified().is_some());
        m.installer_failed();
        assert!(*discarded.borrow());
        assert!(m.offer().is_none() && m.verified().is_none());
        assert!(m.take_recheck());
    }

    #[test]
    fn a_switch_after_the_installer_started_clears_the_old_offer_when_the_guard_runs_out() {
        let (mut m, _) = ready();
        assert_eq!(m.commit_quit(0), Ok(()));
        m.installer_started(10);
        assert!(changed(&mut m, TO_RC));
        assert!(m.offer().is_some());
        // Inside the 70 seconds nothing changes; after them the app is still here.
        assert!(matches!(m.start_check(false, 20), Start::Busy));
        assert!(matches!(
            m.start_check(false, 10 + INSTALLER_WAIT_SECS),
            Start::Started(_)
        ));
        assert!(m.offer().is_none() && m.verified().is_none());
        assert!(m.take_recheck());
    }

    #[test]
    fn a_switch_during_a_manual_check_keeps_the_manual_flag() {
        let mut m = machine();
        let Start::Started(id) = m.start_check(true, 0) else {
            panic!()
        };
        assert_eq!(
            m.set_channel(TO_RC),
            ChannelSwitch::Changed { manual: true }
        );
        assert!(
            m.finish_check(id, Ok(CheckOutcome::NoUpdate(NoUpdate::Same)))
                .is_none()
        );
        // The restart as manual is answered.
        let Start::Started(id2) = m.start_check(true, 0) else {
            panic!()
        };
        let r = m
            .finish_check(id2, Ok(CheckOutcome::NoUpdate(NoUpdate::Same)))
            .expect("report");
        assert!(r.toast.is_some());
    }

    #[test]
    fn a_release_without_a_package_is_reported_to_a_manual_check_and_silent_otherwise() {
        let mut m = machine();
        let Start::Started(id) = m.start_check(false, 0) else {
            panic!()
        };
        let r = m
            .finish_check(id, Ok(CheckOutcome::NoUpdate(NoUpdate::NoPackage)))
            .expect("report");
        assert!(r.toast.is_none() && !r.announce && r.completed);
        assert!(m.offer().is_none());
        let Start::Started(id) = m.start_check(true, 0) else {
            panic!()
        };
        let r = m
            .finish_check(id, Ok(CheckOutcome::NoUpdate(NoUpdate::NoPackage)))
            .expect("report");
        let (_, text) = r.toast.expect("toast");
        assert!(
            text.starts_with(
                "A newer NekoTerm release exists, but it has no package for this computer."
            ),
            "{text}"
        );
    }

    #[test]
    fn a_skipped_result_is_reported_to_a_manual_check_and_is_silent_for_an_automatic_one() {
        let mut m = machine();
        let Start::Started(id) = m.start_check(false, 0) else {
            panic!()
        };
        let r = m
            .finish_check(id, Ok(CheckOutcome::NoUpdate(NoUpdate::Skipped)))
            .expect("report");
        assert!(r.toast.is_none() && !r.announce && r.completed);
        assert!(m.offer().is_none());
        let Start::Started(id) = m.start_check(true, 0) else {
            panic!()
        };
        let r = m
            .finish_check(id, Ok(CheckOutcome::NoUpdate(NoUpdate::Skipped)))
            .expect("report");
        assert!(r.toast.is_some());
    }

    #[test]
    fn a_release_candidate_build_keeps_updating_on() {
        let rc = parse_running("1.2.3-rc.1").expect("an rc version parses");
        assert_eq!(rc.to_string(), "1.2.3-rc.1");
        let mut m: Machine<Fake> = Machine::new(Some(rc));
        assert!(m.enabled());
        assert_eq!(m.running(), Some(rc));
        // The final release it leads up to is an offer.
        assert!(rc < v(1, 2, 3));
        assert!(!matches!(m.start_check(true, 0), Start::Disabled));
    }

    #[test]
    fn one_check_at_a_time_and_a_manual_request_joins_an_automatic_one() {
        let mut m = machine();
        let Start::Started(id) = m.start_check(false, 0) else {
            panic!()
        };
        assert_eq!(m.start_check(false, 0), Start::Joined);
        assert_eq!(m.start_check(true, 0), Start::Joined);
        assert_eq!(m.phase(), Phase::Checking { manual: true });
        // The joined request is answered when the one check ends.
        let r = m
            .finish_check(id, Ok(CheckOutcome::NoUpdate(NoUpdate::Same)))
            .expect("report");
        assert!(r.toast.is_some());
        assert_eq!(m.phase(), Phase::Idle);
        // A result nobody waits for is dropped.
        assert!(
            m.finish_check(id, Ok(CheckOutcome::NoUpdate(NoUpdate::Same)))
                .is_none()
        );
        assert!(matches!(m.start_check(false, 0), Start::Started(_)));
    }

    #[test]
    fn no_check_while_a_download_or_an_install_quit_is_in_progress() {
        let mut m = offered();
        m.install_click(true, 0);
        assert_eq!(m.phase(), Phase::Downloading);
        assert_eq!(m.start_check(true, 0), Start::Busy);
        assert_eq!(m.phase(), Phase::Downloading);
        let (mut m, _) = ready();
        m.commit_quit(0).unwrap();
        assert_eq!(m.start_check(true, 0), Start::Busy);
        m.installer_started(0);
        assert_eq!(m.phase(), Phase::Started);
        assert_eq!(m.start_check(true, 1), Start::Busy);
    }

    #[test]
    fn a_failed_automatic_check_is_silent_and_a_failed_manual_one_says_why() {
        let e = || Err(UpdateError::Network("timed out".into()));
        let mut m = machine();
        let Start::Started(id) = m.start_check(false, 0) else {
            panic!()
        };
        let r = m.finish_check(id, e()).expect("report");
        assert_eq!(r.toast, None);
        assert!(!r.announce && !r.completed);
        let Start::Started(id) = m.start_check(true, 0) else {
            panic!()
        };
        let r = m.finish_check(id, e()).expect("report");
        let (level, text) = r.toast.expect("toast");
        assert_eq!(level, Level::Error);
        assert!(text.contains("timed out"), "{text}");
    }

    #[test]
    fn no_published_release_is_reported_as_up_to_date_not_as_an_error() {
        let mut m = machine();
        let Start::Started(id) = m.start_check(true, 0) else {
            panic!()
        };
        let r = m
            .finish_check(id, Ok(CheckOutcome::NoUpdate(NoUpdate::NoRelease)))
            .expect("report");
        let (level, text) = r.toast.expect("toast");
        assert_eq!(level, Level::Info);
        assert!(text.contains("up to date"), "{text}");
        assert!(!text.contains("error"), "{text}");
        assert!(r.completed, "the check completed");
    }

    #[test]
    fn a_skipped_version_is_not_announced_by_the_automatic_check_but_the_manual_one_shows_it() {
        let mut m = machine();
        m.load_record(None, Some(v(0, 2, 0)));
        let Start::Started(id) = m.start_check(false, 0) else {
            panic!()
        };
        let r = m
            .finish_check(id, Ok(CheckOutcome::Available(offer(v(0, 2, 0)))))
            .expect("report");
        assert!(!r.announce && !r.open_details);
        assert!(
            r.completed,
            "a skipped version still counts as a completed check"
        );
        // The manual check shows it.
        let Start::Started(id) = m.start_check(true, 0) else {
            panic!()
        };
        let r = m
            .finish_check(id, Ok(CheckOutcome::Available(offer(v(0, 2, 0)))))
            .expect("report");
        assert!(r.announce && r.open_details);
        // A newer version than the skipped one is announced again.
        let Start::Started(id) = m.start_check(false, 0) else {
            panic!()
        };
        let r = m
            .finish_check(id, Ok(CheckOutcome::Available(offer(v(0, 3, 0)))))
            .expect("report");
        assert!(r.announce);
    }

    #[test]
    fn a_settings_reload_cannot_revert_the_skip_or_the_last_check() {
        // The first load takes what the store has.
        let mut m = machine();
        m.load_record(Some(50), None);
        assert_eq!(m.record().last_check(), Some(50));
        let Start::Started(id) = m.start_check(true, 0) else {
            panic!()
        };
        m.finish_check(id, Ok(CheckOutcome::Available(offer(v(0, 2, 0)))));
        assert_eq!(m.skip_offered(), Some(v(0, 2, 0)));
        m.record_last_check(900);
        // A reload that read the store before our two writes reached it:
        m.load_record(Some(50), None);
        assert_eq!(
            m.record().skipped(),
            Some(v(0, 2, 0)),
            "the skip was reverted"
        );
        assert_eq!(
            m.record().last_check(),
            Some(900),
            "the last check was reverted"
        );
    }

    #[test]
    fn resetting_the_skip_clears_it_and_the_automatic_check_offers_it_again() {
        let (mut m, _) = ready();
        m.load_record(None, None); // the first load from the store: after it the memory is the truth
        assert_eq!(m.skip_offered(), Some(v(0, 2, 0)));
        assert_eq!(m.record().skipped(), Some(v(0, 2, 0)));
        assert_eq!(m.clear_skipped(), Some(v(0, 2, 0)));
        assert_eq!(
            m.record().skipped(),
            None,
            "the Updates page has nothing to show"
        );
        assert_eq!(m.clear_skipped(), None, "a second reset finds nothing");
        // A reload that read the store before the reset reached it cannot bring the skip back.
        m.load_record(Some(50), Some(v(0, 2, 0)));
        assert_eq!(m.record().skipped(), None);
    }

    #[test]
    fn skip_records_the_offered_version_only_and_drops_a_held_file() {
        let mut m = machine();
        assert_eq!(m.skip_offered(), None);
        let (mut m, (_, discarded)) = ready();
        assert_eq!(m.skip_offered(), Some(v(0, 2, 0)));
        assert_eq!(m.record().skipped(), Some(v(0, 2, 0)));
        assert!(
            *discarded.borrow(),
            "the held installer was kept after a skip"
        );
        assert!(!m.ready());
    }

    #[test]
    fn the_pending_update_row_at_start_up() {
        let run = v(0, 1, 0);
        let s = |t: &str| serde_json::Value::String(t.into());
        let pending_outcome = |stored: Option<serde_json::Value>, run: &Version| -> Pending {
            super::pending_outcome(
                stored.as_ref(),
                run,
                Some("/opt/nekoterm/nekoterm"),
                false,
                0,
            )
        };
        assert_eq!(pending_outcome(None, &run), Pending::Nothing);
        assert_eq!(
            pending_outcome(Some(s("0.2.0")), &run),
            Pending::NotInstalled(v(0, 2, 0))
        );
        assert_eq!(
            pending_outcome(Some(s("0.1.0")), &run),
            Pending::ClearSilently
        );
        assert_eq!(
            pending_outcome(Some(s("0.0.9")), &run),
            Pending::ClearSilently
        );
        assert_eq!(
            pending_outcome(Some(serde_json::json!(5)), &run),
            Pending::ClearSilently
        );
        for bad in [
            "",
            "x",
            "0.2",
            "0.2.0-rc1",
            " 0.2.0",
            "0.2.0\n",
            "9999999.0.0",
        ] {
            assert_eq!(
                pending_outcome(Some(s(bad)), &run),
                Pending::ClearSilently,
                "{bad:?}"
            );
        }
    }

    const DAY: u64 = 24 * 60 * 60;
    const NOW: u64 = 1_800_000_000;

    fn row(exe: Option<&str>, written: u64) -> serde_json::Value {
        PendingRow {
            version: "0.2.0".into(),
            exe: exe.map(str::to_string),
            written,
            restart_file: crate::update::restore::RestartFile::NotWanted,
        }
        .to_value()
    }

    #[test]
    fn only_the_exe_that_started_an_update_acts_on_its_pending_row() {
        // Audit 2 L11: the installed and a portable exe share the data folder. The installed
        // one starts an installer; the portable one (older, still 0.1.0) starts next. It must
        // not report "the update to 0.2.0 was not installed" nor clear the row: the row is the
        // installed exe's.
        let run = v(0, 1, 0);
        let installed = r"C:\Users\u\AppData\Local\Programs\NekoTerm\nekoterm.exe";
        let portable = r"D:\tools\nekoterm-portable.exe";
        let r = row(Some(installed), NOW);
        assert_eq!(
            pending_outcome(Some(&r), &run, Some(portable), true, NOW),
            Pending::NotMine
        );
        assert_eq!(
            pending_outcome(Some(&r), &run, None, true, NOW),
            Pending::NotMine
        );
        // The exe that wrote it, spelled with another case and separator on Windows.
        let same = installed.to_uppercase().replace('\\', "/");
        assert_eq!(
            pending_outcome(Some(&r), &run, Some(&same), true, NOW),
            Pending::NotInstalled(v(0, 2, 0))
        );
        // Updated: the same exe now runs 0.2.0.
        assert_eq!(
            pending_outcome(Some(&r), &v(0, 2, 0), Some(installed), true, NOW),
            Pending::ClearSilently
        );
        // Elsewhere the path is compared as it is.
        let r = row(Some("/opt/nekoterm/nekoterm"), NOW);
        assert_eq!(
            pending_outcome(Some(&r), &run, Some("/opt/NekoTerm/nekoterm"), false, NOW),
            Pending::NotMine
        );
        // A row with no version, or not saying when, is cleared without a notice.
        let broken = serde_json::json!({ "exe": installed, "written": NOW });
        assert_eq!(
            pending_outcome(Some(&broken), &run, Some(installed), true, NOW),
            Pending::ClearSilently
        );
        let undated = serde_json::json!({ "version": "0.2.0", "exe": installed });
        assert_eq!(
            pending_outcome(Some(&undated), &run, Some(installed), true, NOW),
            Pending::ClearSilently
        );
    }

    #[test]
    fn a_row_whose_exe_was_not_known_is_anyones_once() {
        // Review L11 (a): the writer could not tell its own path. The row says so (null), and
        // the next exe to start reports it, as a row from before exes were recorded did.
        let r = row(None, NOW);
        assert_eq!(r["exe"], serde_json::Value::Null);
        assert_eq!(
            pending_outcome(Some(&r), &v(0, 1, 0), Some("/x/nekoterm"), false, NOW),
            Pending::NotInstalled(v(0, 2, 0))
        );
        assert_eq!(
            pending_outcome(Some(&r), &v(0, 1, 0), None, false, NOW),
            Pending::NotInstalled(v(0, 2, 0))
        );
    }

    #[test]
    fn a_replaced_running_binary_is_recorded_by_its_path() {
        // Review L11 (b): Linux reports a binary replaced while it runs as "<path> (deleted)",
        // which cannot be resolved; the row keeps the path that was running.
        assert_eq!(
            exe_path_text("/opt/nekoterm/nekoterm (deleted)", None),
            "/opt/nekoterm/nekoterm"
        );
        assert_eq!(
            exe_path_text("/opt/nekoterm/nekoterm", Some("/srv/nekoterm/nekoterm")),
            "/srv/nekoterm/nekoterm"
        );
        assert_eq!(
            exe_path_text("/opt/a b/nekoterm", None),
            "/opt/a b/nekoterm"
        );
    }

    #[test]
    fn windows_paths_compare_without_prefix_or_trailing_separator() {
        // Review L11 (c).
        let a = r"C:\Programs\NekoTerm\nekoterm.exe";
        assert!(same_exe(a, r"\\?\C:\Programs\NekoTerm\nekoterm.exe", true));
        assert!(same_exe(a, r"c:/programs/nekoterm/NEKOTERM.EXE\", true));
        assert!(same_exe(
            r"\\server\share\nekoterm.exe",
            r"\\?\UNC\server\share\nekoterm.exe",
            true
        ));
        assert!(!same_exe(a, r"C:\Programs\NekoTerm\other.exe", true));
        // Not Windows: as it is.
        assert!(!same_exe("/a/b", "/a/b/", false));
        assert!(!same_exe("", "", true));
    }

    #[test]
    fn a_row_nobody_acts_on_goes_after_its_days() {
        // Review L11 (d): a row whose writer is gone is not kept for ever.
        let r = row(Some("/gone/nekoterm"), NOW - PENDING_ROW_DAYS * DAY - 1);
        assert_eq!(
            pending_outcome(Some(&r), &v(0, 1, 0), Some("/x/nekoterm"), false, NOW),
            Pending::ClearSilently
        );
        let fresh = row(Some("/gone/nekoterm"), NOW - DAY);
        assert_eq!(
            pending_outcome(Some(&fresh), &v(0, 1, 0), Some("/x/nekoterm"), false, NOW),
            Pending::NotMine
        );
        // A clock that went back does not make a row older.
        let future = row(Some("/gone/nekoterm"), NOW + 400 * DAY);
        assert_eq!(
            pending_outcome(Some(&future), &v(0, 1, 0), Some("/x/nekoterm"), false, NOW),
            Pending::NotMine
        );
    }

    fn pending_row(exe: &str, version: &str, written: u64) -> PendingRow {
        PendingRow {
            version: version.into(),
            exe: Some(exe.into()),
            written,
            restart_file: crate::update::restore::RestartFile::NotWanted,
        }
    }

    #[test]
    fn each_exe_keeps_its_own_pending_row() {
        // Audit 3 P8: the installed and a portable exe each started an installer. Both rows
        // stay; each exe sees its own at its next start; writing again replaces only its own.
        let installed = "/opt/NekoTerm/nekoterm";
        let portable = "/home/u/portable/nekoterm";
        let mut extra = serde_json::Map::new();
        upsert_pending(
            &mut extra,
            "k",
            &pending_row(installed, "0.2.0", NOW),
            false,
            NOW,
        );
        upsert_pending(
            &mut extra,
            "k",
            &pending_row(portable, "0.3.0", NOW + 1),
            false,
            NOW + 1,
        );
        let stored = extra.get("k").cloned();
        assert_eq!(
            pending_outcome(
                stored.as_ref(),
                &v(0, 1, 0),
                Some(installed),
                false,
                NOW + 2
            ),
            Pending::NotInstalled(v(0, 2, 0))
        );
        assert_eq!(
            pending_outcome(stored.as_ref(), &v(0, 1, 0), Some(portable), false, NOW + 2),
            Pending::NotInstalled(v(0, 3, 0))
        );
        assert_eq!(
            pending_outcome(
                stored.as_ref(),
                &v(0, 1, 0),
                Some("/else/nekoterm"),
                false,
                NOW + 2
            ),
            Pending::NotMine
        );
        // The installed exe was acted on: only its row goes.
        let read = stored.clone().expect("stored");
        assert!(clear_pending_rows(
            &mut extra,
            "k",
            &read,
            Some(installed),
            false,
            NOW + 2
        ));
        let left = extra.get("k").cloned();
        assert_eq!(
            pending_outcome(left.as_ref(), &v(0, 1, 0), Some(installed), false, NOW + 2),
            Pending::NotMine
        );
        assert_eq!(
            pending_outcome(left.as_ref(), &v(0, 1, 0), Some(portable), false, NOW + 2),
            Pending::NotInstalled(v(0, 3, 0))
        );
        // The portable exe starts another installer: its row is replaced, not doubled.
        upsert_pending(
            &mut extra,
            "k",
            &pending_row(portable, "0.4.0", NOW + 9),
            false,
            NOW + 9,
        );
        assert_eq!(extra["k"].as_array().map(|a| a.len()), Some(1));
        let read = extra["k"].clone();
        assert!(clear_pending_rows(
            &mut extra,
            "k",
            &read,
            Some(portable),
            false,
            NOW + 10
        ));
        assert!(
            !extra.contains_key("k"),
            "the last row takes the key with it"
        );
    }

    #[test]
    fn only_the_rows_that_were_read_are_removed() {
        // Audit 2 L11 (e), kept: a row written between this start's read and its clear stays,
        // also one of this executable's own.
        let me = "/a/nekoterm";
        let read = row(Some(me), NOW);
        let mut extra = serde_json::Map::new();
        extra.insert("k".into(), row(Some(me), NOW + 5));
        assert!(!clear_pending_rows(
            &mut extra,
            "k",
            &read,
            Some(me),
            false,
            NOW + 6
        ));
        assert_eq!(extra["k"], row(Some(me), NOW + 5));
        // Another exe's row written since is kept beside the one that was read.
        extra.insert(
            "k".into(),
            serde_json::Value::Array(vec![read.clone(), row(Some("/b/nekoterm"), NOW + 5)]),
        );
        assert!(clear_pending_rows(
            &mut extra,
            "k",
            &read,
            Some(me),
            false,
            NOW + 6
        ));
        assert_eq!(
            extra["k"],
            serde_json::Value::Array(vec![row(Some("/b/nekoterm"), NOW + 5)])
        );
    }

    #[test]
    fn upsert_drops_rows_nobody_will_act_on_and_reads_the_old_single_row() {
        let mut extra = serde_json::Map::new();
        // A single row as an earlier version wrote it.
        extra.insert(
            "k".into(),
            row(Some("/a/nekoterm"), NOW - PENDING_ROW_DAYS * DAY - 1),
        );
        upsert_pending(
            &mut extra,
            "k",
            &pending_row("/b/nekoterm", "0.2.0", NOW),
            false,
            NOW,
        );
        assert_eq!(
            extra["k"].as_array().map(|a| a.len()),
            Some(1),
            "the old row was stale"
        );
        let mut old = serde_json::Map::new();
        old.insert("k".into(), row(Some("/a/nekoterm"), NOW));
        upsert_pending(
            &mut old,
            "k",
            &pending_row("/b/nekoterm", "0.3.0", NOW),
            false,
            NOW,
        );
        assert_eq!(
            old["k"].as_array().map(|a| a.len()),
            Some(2),
            "a live old row is kept"
        );
    }

    #[test]
    fn one_installer_at_a_time() {
        assert!(may_start_installer(None));
        assert!(!may_start_installer(Some(0)));
        assert!(!may_start_installer(Some(INSTALLER_WAIT_SECS - 1)));
        assert!(may_start_installer(Some(INSTALLER_WAIT_SECS)));
    }

    #[test]
    fn a_finished_download_quits_by_itself_only_while_the_details_dialog_is_in_front() {
        assert!(proceed_after_download(true, false));
        assert!(
            !proceed_after_download(false, false),
            "Details was closed meanwhile"
        );
        assert!(
            !proceed_after_download(true, true),
            "a quit is already under way"
        );
        assert!(!proceed_after_download(false, true));
    }

    #[test]
    fn an_install_quit_asks_about_live_sessions_whatever_confirm_on_close_says() {
        assert!(ask_about_sessions(true, false, 1));
        assert!(ask_about_sessions(true, true, 3));
        assert!(
            !ask_about_sessions(true, false, 0),
            "nothing live: nothing to ask"
        );
        // A plain quit still follows the setting.
        assert!(!ask_about_sessions(false, false, 2));
        assert!(ask_about_sessions(false, true, 2));
    }

    // ---- the install transaction

    #[test]
    fn install_while_a_check_runs_is_not_silently_ignored() {
        let mut m = offered();
        let Start::Started(_) = m.start_check(false, 0) else {
            panic!()
        };
        assert_eq!(m.install_click(true, 0), InstallStep::WaitForCheck);
        assert_eq!(m.phase(), Phase::Checking { manual: false });
    }

    #[test]
    fn install_needs_an_offer_and_an_installable_build() {
        let mut m = machine();
        assert_eq!(m.install_click(true, 0), InstallStep::Nothing);
        let mut m = offered();
        assert_eq!(m.install_click(false, 0), InstallStep::Nothing);
        assert_eq!(m.phase(), Phase::Idle);
    }

    #[test]
    fn a_cancel_that_arrives_after_the_file_was_verified_still_wins() {
        let mut m = offered();
        m.install_click(true, 0);
        assert!(m.cancellable());
        assert!(m.request_cancel());
        assert!(!m.cancellable(), "Cancel is not offered twice");
        // The download thread had already finished and verified.
        let (f, (_, discarded)) = fake(v(0, 2, 0));
        assert_eq!(m.download_finished(Ok(f)), DownloadEnd::Cancelled);
        assert!(*discarded.borrow(), "the cancelled file was kept");
        assert!(!m.ready());
        assert_eq!(m.phase(), Phase::Idle);
        // And a download without a cancel is kept.
        m.install_click(true, 0);
        let (f, _) = fake(v(0, 2, 0));
        assert_eq!(m.download_finished(Ok(f)), DownloadEnd::Verified);
    }

    #[test]
    fn cancel_is_only_honoured_while_downloading() {
        let (mut m, _) = ready();
        assert!(!m.request_cancel(), "cancel with nothing downloading");
        m.commit_quit(0).unwrap();
        assert!(!m.request_cancel(), "cancel once the app is quitting");
        assert!(!m.cancellable());
    }

    #[test]
    fn download_ends_are_classified() {
        let mut m = offered();
        m.install_click(true, 0);
        assert_eq!(
            m.download_finished(Err(UpdateError::Cancelled)),
            DownloadEnd::Cancelled
        );
        m.install_click(true, 0);
        let end = m.download_finished(Err(UpdateError::Refused("no".into())));
        assert!(matches!(end, DownloadEnd::Failed(t) if t.contains("refused")));
        assert_eq!(m.phase(), Phase::Idle);
        // A result nobody waits for: the file is deleted.
        let (f, (_, discarded)) = fake(v(0, 2, 0));
        assert_eq!(m.download_finished(Ok(f)), DownloadEnd::Stale);
        assert!(*discarded.borrow());
    }

    #[test]
    fn a_verified_file_that_is_gone_is_not_ready_and_is_reset_on_use() {
        let (mut m, (valid, discarded)) = ready();
        *valid.borrow_mut() = Err("the downloaded installer is no longer there".into());
        // Install: reset and download again, saying why.
        let step = m.install_click(true, 0);
        assert!(
            matches!(&step, InstallStep::Download { lost: Some(w) } if w.contains("no longer there")),
            "{step:?}"
        );
        assert!(*discarded.borrow());
        assert!(!m.ready());
        assert_eq!(m.phase(), Phase::Downloading);
    }

    #[test]
    fn nothing_is_shut_down_for_a_file_that_vanished_while_the_question_was_open() {
        let (mut m, (valid, discarded)) = ready();
        assert_eq!(m.install_click(true, 0), InstallStep::Quit);
        // The question is open; the file disappears; the person confirms.
        *valid.borrow_mut() = Err("gone".into());
        let err = m.commit_quit(0).unwrap_err();
        assert!(
            err.contains("gone") && err.contains("download it again"),
            "{err}"
        );
        assert_eq!(
            m.phase(),
            Phase::Idle,
            "the state must not stay in Quitting"
        );
        assert!(*discarded.borrow());
        assert!(!m.ready());
        // A new download is possible.
        assert_eq!(
            m.install_click(true, 0),
            InstallStep::Download { lost: None }
        );
    }

    #[test]
    fn a_cancelled_question_changes_nothing_and_checks_go_on() {
        let (mut m, (_, discarded)) = ready();
        assert_eq!(m.install_click(true, 0), InstallStep::Quit);
        // The person said Cancel: the root simply does not call commit_quit.
        assert_eq!(m.phase(), Phase::Idle);
        assert!(m.ready());
        assert!(!*discarded.borrow());
        // Automatic checks continue, and a newer release replaces the held file.
        assert!(auto_check_now(
            true,
            true,
            m.phase(),
            10_000_000,
            None,
            0,
            m.channel()
        ));
        let Start::Started(id) = m.start_check(false, 0) else {
            panic!("a check must be possible after a cancelled question")
        };
        let r = m
            .finish_check(id, Ok(CheckOutcome::Available(offer(v(0, 3, 0)))))
            .expect("report");
        assert!(r.announce && r.dropped_file);
        assert!(
            *discarded.borrow(),
            "the file of the older release was kept"
        );
        assert!(!m.ready());
        assert_eq!(m.offer().map(|o| o.version), Some(v(0, 3, 0)));
    }

    #[test]
    fn the_same_release_found_again_keeps_the_held_file_and_none_found_drops_it() {
        let (mut m, (_, discarded)) = ready();
        let Start::Started(id) = m.start_check(false, 0) else {
            panic!()
        };
        // While a check runs the file is still "ready", and is still valid.
        assert!(m.ready());
        let r = m
            .finish_check(id, Ok(CheckOutcome::Available(offer(v(0, 2, 0)))))
            .expect("report");
        assert!(!r.dropped_file && m.ready() && !*discarded.borrow());
        let Start::Started(id) = m.start_check(false, 0) else {
            panic!()
        };
        let r = m
            .finish_check(id, Ok(CheckOutcome::NoUpdate(NoUpdate::NoRelease)))
            .expect("report");
        assert!(r.dropped_file && !m.ready() && *discarded.borrow());
    }

    #[test]
    fn the_guard_starts_only_after_a_successful_spawn() {
        let (mut m, (_, discarded)) = ready();
        m.commit_quit(100).unwrap();
        assert_eq!(m.phase(), Phase::Quitting);
        // Spawn failed: no guard time, the file is dropped, a new download is possible at once.
        m.installer_failed();
        assert_eq!(m.phase(), Phase::Idle);
        assert!(*discarded.borrow(), "the failed installer was kept");
        assert!(!m.ready());
        assert_eq!(
            m.install_click(true, 101),
            InstallStep::Download { lost: None },
            "a failed start must not lock out the next attempt for 70 s"
        );
        // Spawn succeeded: the guard holds for 70 s and then lets go.
        let (f, _) = fake(v(0, 2, 0));
        m.download_finished(Ok(f));
        m.commit_quit(200).unwrap();
        m.installer_started(200);
        assert_eq!(m.phase(), Phase::Started);
        assert_eq!(
            m.install_click(true, 210),
            InstallStep::InstallerAlreadyStarted
        );
        assert!(m.commit_quit(210).is_err());
        assert_eq!(
            m.install_click(true, 200 + INSTALLER_WAIT_SECS),
            InstallStep::Quit
        );
    }

    #[test]
    fn a_second_commit_while_quitting_is_refused() {
        let (mut m, _) = ready();
        m.commit_quit(0).unwrap();
        assert!(m.commit_quit(0).is_err());
        assert_eq!(m.install_click(true, 0), InstallStep::Busy);
    }

    #[test]
    fn commit_without_a_file_or_during_a_download_is_refused() {
        let mut m = offered();
        assert!(m.commit_quit(0).is_err());
        assert_eq!(m.phase(), Phase::Idle);
        m.install_click(true, 0);
        assert!(m.commit_quit(0).is_err());
        assert_eq!(m.phase(), Phase::Downloading);
    }

    #[test]
    fn turning_the_setting_off_drops_a_running_automatic_check_and_its_result() {
        let mut m = machine();
        let Start::Started(id) = m.start_check(false, 0) else {
            panic!()
        };
        m.set_auto(false);
        assert_eq!(m.phase(), Phase::Idle);
        // The late result of the dropped check changes nothing.
        assert!(
            m.finish_check(id, Ok(CheckOutcome::Available(offer(v(0, 2, 0)))))
                .is_none()
        );
        assert!(m.offer().is_none());
        // A manual check that joined it survives the setting change.
        m.set_auto(true);
        let Start::Started(id) = m.start_check(false, 0) else {
            panic!()
        };
        m.start_check(true, 0);
        m.set_auto(false);
        assert_eq!(m.phase(), Phase::Checking { manual: true });
        assert!(
            m.finish_check(id, Ok(CheckOutcome::Available(offer(v(0, 2, 0)))))
                .is_some()
        );
    }

    #[test]
    fn a_stale_check_result_is_dropped_even_when_another_check_runs() {
        let mut m = machine();
        let Start::Started(old) = m.start_check(false, 0) else {
            panic!()
        };
        m.set_auto(false);
        m.set_auto(true);
        let Start::Started(new) = m.start_check(false, 0) else {
            panic!()
        };
        assert_ne!(old, new);
        assert!(
            m.finish_check(old, Ok(CheckOutcome::Available(offer(v(0, 9, 0)))))
                .is_none()
        );
        assert_eq!(m.phase(), Phase::Checking { manual: false });
    }

    #[test]
    fn commit_quit_without_verified_file_does_not_wedge_checking() {
        let mut m = machine();
        let Start::Started(id) = m.start_check(false, 0) else {
            panic!()
        };
        assert_eq!(m.phase(), Phase::Checking { manual: false });
        // Calling commit_quit while Checking with no verified file must fail without invalidating
        // `id`, so the in-flight check can still complete and return `phase` to `Idle`.
        assert!(m.commit_quit(0).is_err());
        assert!(
            m.finish_check(id, Ok(CheckOutcome::NoUpdate(NoUpdate::Same)))
                .is_some(),
            "in-flight check must not be orphaned"
        );
        assert_eq!(m.phase(), Phase::Idle);
    }

    #[test]
    fn settle_exits_started_guard_and_queues_pending_channel_recheck() {
        let (mut m, _) = ready();
        m.commit_quit(100).unwrap();
        m.installer_started(100);
        assert_eq!(m.phase(), Phase::Started);

        // Changing channel during Started defers the recheck until the guard expires.
        assert!(changed(&mut m, Some(Channel::ReleaseCandidates)));
        m.settle(100 + INSTALLER_WAIT_SECS - 1);
        assert_eq!(m.phase(), Phase::Started);
        assert!(!m.take_recheck());

        // Once the 70 s guard elapses, settle transitions back to Idle and triggers the recheck.
        m.settle(100 + INSTALLER_WAIT_SECS);
        assert_eq!(m.phase(), Phase::Idle);
        assert!(m.offer().is_none());
        assert!(m.take_recheck());
    }

    #[test]
    fn manual_check_joining_inflight_auto_check_rechecks_when_only_skipped() {
        let mut m = machine();
        // Record 0.2.0 as skipped.
        let Start::Started(id) = m.start_check(false, 0) else {
            panic!()
        };
        m.finish_check(id, Ok(CheckOutcome::Available(offer(v(0, 2, 0)))))
            .expect("report");
        assert_eq!(m.skip_offered(), Some(v(0, 2, 0)));

        // Start an automatic check (filtered_skipped = true), then upgrade it to manual while in flight.
        let Start::Started(id) = m.start_check(false, 10) else {
            panic!()
        };
        assert_eq!(m.start_check(true, 11), Start::Joined);
        let skipped_res = Ok(CheckOutcome::NoUpdate(NoUpdate::Skipped));
        assert!(should_recheck_without_skip(m.phase(), true, &skipped_res));
        assert!(!should_recheck_without_skip(m.phase(), false, &skipped_res));
        assert!(m.finish_check(id, skipped_res).is_some());

        // The immediate manual follow-up runs with filtered_skipped = false and announces 0.2.0.
        let Start::Started(id2) = m.start_check(true, 12) else {
            panic!()
        };
        let rep = m
            .finish_check(id2, Ok(CheckOutcome::Available(offer(v(0, 2, 0)))))
            .expect("report");
        assert!(rep.announce);
        assert!(rep.open_details);
    }

    #[test]
    fn next_check_wait_clamps_remaining_time_to_one_minute_and_one_hour() {
        use std::time::Duration;
        let now = 1_000_000;
        // 24h away -> capped at 3600s.
        assert_eq!(
            next_check_wait(now, Some(now), 0, Channel::Stable),
            Duration::from_secs(3600)
        );
        // 30m away on Stable -> 1800s.
        assert_eq!(
            next_check_wait(now, Some(now - (INTERVAL_SECS - 1800)), 0, Channel::Stable),
            Duration::from_secs(1800)
        );
        // Due right now -> floored at 60s.
        assert_eq!(
            next_check_wait(now, None, 0, Channel::Stable),
            Duration::from_secs(60)
        );
        // Failed check retry_after 900s in the future -> 900s.
        assert_eq!(
            next_check_wait(now, None, now + 900, Channel::Stable),
            Duration::from_secs(900)
        );
        // RC channel 4h interval: 20m remaining -> 1200s.
        assert_eq!(
            next_check_wait(
                now,
                Some(now - (RC_INTERVAL_SECS - 1200)),
                0,
                Channel::ReleaseCandidates
            ),
            Duration::from_secs(1200)
        );
    }

    fn rc(a: u32, b: u32, c: u32, n: u32) -> Version {
        Version {
            rc: Some(n),
            ..Version::new(a, b, c)
        }
    }

    #[test]
    fn rc_verified_download_of_skipped_version_clears_skipped_and_survives_next_auto_check() {
        let mut m: Machine<Fake> = Machine::new(Some(rc(0, 1, 0, 1)));
        assert_eq!(m.channel(), Channel::ReleaseCandidates);

        let Start::Started(id) = m.start_check(false, 0) else {
            panic!()
        };
        m.finish_check(id, Ok(CheckOutcome::Available(offer(rc(0, 1, 0, 2)))))
            .expect("report");
        assert_eq!(m.skip_offered(), Some(rc(0, 1, 0, 2)));
        assert_eq!(m.record().skipped(), Some(rc(0, 1, 0, 2)));

        // User runs a manual check, sees the skipped RC, and downloads & verifies it.
        let Start::Started(id) = m.start_check(true, 1) else {
            panic!()
        };
        let rep = m
            .finish_check(id, Ok(CheckOutcome::Available(offer(rc(0, 1, 0, 2)))))
            .expect("report");
        assert!(rep.announce && rep.open_details);
        assert_eq!(
            m.install_click(true, 2),
            InstallStep::Download { lost: None }
        );
        let (f, (_, discarded)) = fake(rc(0, 1, 0, 2));
        assert_eq!(m.download_finished(Ok(f)), DownloadEnd::Verified);
        assert_eq!(m.record().skipped(), None);
        assert_eq!(m.effective_skipped_for_check(), None);

        // Next automatic check on RC channel does not filter out rc.2, so the verified installer survives.
        let Start::Started(id) = m.start_check(false, 3) else {
            panic!()
        };
        assert_eq!(m.effective_skipped_for_check(), None);
        let rep = m
            .finish_check(id, Ok(CheckOutcome::Available(offer(rc(0, 1, 0, 2)))))
            .expect("report");
        assert!(!rep.dropped_file);
        assert!(m.ready());
        assert!(!*discarded.borrow());
    }

    #[test]
    fn effective_skipped_for_check_never_filters_currently_verified_version() {
        let mut m: Machine<Fake> = Machine::new(Some(rc(0, 1, 0, 1)));
        let Start::Started(id) = m.start_check(true, 0) else {
            panic!()
        };
        m.finish_check(id, Ok(CheckOutcome::Available(offer(rc(0, 1, 0, 2)))))
            .expect("report");
        m.install_click(true, 1);
        let (f, _) = fake(rc(0, 1, 0, 2));
        assert_eq!(m.download_finished(Ok(f)), DownloadEnd::Verified);

        // Even if record.skipped is set to the same version, check filter must return None.
        m.record.skipped = Some(rc(0, 1, 0, 2));
        assert_eq!(m.effective_skipped_for_check(), None);

        // A different skipped version is still filtered.
        m.record.skipped = Some(rc(0, 1, 0, 3));
        assert_eq!(m.effective_skipped_for_check(), Some(rc(0, 1, 0, 3)));
    }

    #[test]
    fn rc_manual_check_joining_auto_check_with_skipped_version_rechecks_and_clears_on_verify() {
        let mut m: Machine<Fake> = Machine::new(Some(rc(0, 1, 0, 1)));
        m.load_record(None, Some(rc(0, 1, 0, 2)));
        assert_eq!(m.effective_skipped_for_check(), Some(rc(0, 1, 0, 2)));

        // Auto-check starts with skipped filter, then a manual check joins it.
        let Start::Started(id) = m.start_check(false, 10) else {
            panic!()
        };
        assert_eq!(m.start_check(true, 11), Start::Joined);
        let skipped_res = Ok(CheckOutcome::NoUpdate(NoUpdate::Skipped));
        assert!(should_recheck_without_skip(m.phase(), true, &skipped_res));
        assert!(m.finish_check(id, skipped_res).is_some());

        // Manual recheck finds rc.2; user installs and verifies it, clearing skipped.
        let Start::Started(id2) = m.start_check(true, 12) else {
            panic!()
        };
        let rep = m
            .finish_check(id2, Ok(CheckOutcome::Available(offer(rc(0, 1, 0, 2)))))
            .expect("report");
        assert!(rep.announce && rep.open_details);
        assert_eq!(
            m.install_click(true, 13),
            InstallStep::Download { lost: None }
        );
        let (f, _) = fake(rc(0, 1, 0, 2));
        assert_eq!(m.download_finished(Ok(f)), DownloadEnd::Verified);
        assert_eq!(m.record().skipped(), None);
        assert_eq!(m.effective_skipped_for_check(), None);
    }

    #[test]
    fn the_restart_file_outcome_travels_in_the_pending_row() {
        use crate::update::restore::RestartFile;
        let exe = r"C:\a\nekoterm.exe";
        let other = r"D:\b\nekoterm.exe";
        let mk = |exe: &str, written: u64, f: RestartFile| PendingRow {
            version: "0.2.0".into(),
            exe: Some(exe.into()),
            written,
            restart_file: f,
        };
        let value = |rows: Vec<PendingRow>| {
            serde_json::Value::Array(rows.iter().map(PendingRow::to_value).collect())
        };
        let expect =
            |v: &serde_json::Value, me: &str| restart_file_expected(Some(v), Some(me), true, NOW);
        // Written and failed both come back for the exe that wrote them.
        let w = value(vec![mk(exe, NOW, RestartFile::Written(4))]);
        assert_eq!(expect(&w, exe), RestartFile::Written(4));
        let f = value(vec![mk(exe, NOW, RestartFile::Failed("denied".into()))]);
        assert_eq!(expect(&f, exe), RestartFile::Failed("denied".into()));
        // Another exe's row says nothing to this one.
        assert_eq!(expect(&w, other), RestartFile::NotWanted);
        // No field (NotWanted, or a row from before the field): nothing expected.
        let n = value(vec![mk(exe, NOW, RestartFile::NotWanted)]);
        assert_eq!(expect(&n, exe), RestartFile::NotWanted);
        assert!(n[0].get("restart_file").is_none());
        // A stale row is not believed; no row at all is nothing.
        let old = value(vec![mk(exe, NOW - 31 * DAY, RestartFile::Written(4))]);
        assert_eq!(expect(&old, exe), RestartFile::NotWanted);
        assert_eq!(
            restart_file_expected(None, Some(exe), true, NOW),
            RestartFile::NotWanted
        );
        // The row stored by the installer start carries the field (one row per exe).
        let mut extra = serde_json::Map::new();
        upsert_pending(
            &mut extra,
            "k",
            &mk(exe, NOW, RestartFile::Written(4)),
            true,
            NOW,
        );
        assert_eq!(
            restart_file_expected(extra.get("k"), Some(exe), true, NOW),
            RestartFile::Written(4)
        );
        // Said once: the start drops the field, the row stays, and the update check still
        // clears it as the row it read (the field does not make it another row).
        let read = extra.get("k").cloned().unwrap();
        assert!(clear_restart_file(&mut extra, "k", Some(exe), true, NOW));
        assert_eq!(
            restart_file_expected(extra.get("k"), Some(exe), true, NOW),
            RestartFile::NotWanted
        );
        assert!(!clear_restart_file(&mut extra, "k", Some(exe), true, NOW));
        assert!(clear_pending_rows(
            &mut extra,
            "k",
            &read,
            Some(exe),
            true,
            NOW
        ));
        assert!(!extra.contains_key("k"));
        // The row still parses as before: the field does not change what the version says.
        assert_eq!(
            pending_outcome(Some(&w), &v(0, 1, 0), Some(exe), true, NOW),
            Pending::NotInstalled(v(0, 2, 0))
        );
    }
}

#[cfg(test)]
mod stale_skip_tests {
    use super::*;

    #[test]
    fn a_skip_at_or_below_the_running_version_is_stale() {
        let v = |a, b, c| Version::new(a, b, c);
        assert!(!skip_is_stale(None, Some(v(0, 1, 0))));
        assert!(
            !skip_is_stale(Some(v(0, 2, 0)), Some(v(0, 1, 0))),
            "still ahead"
        );
        assert!(
            skip_is_stale(Some(v(0, 2, 0)), Some(v(0, 2, 0))),
            "installed"
        );
        assert!(skip_is_stale(Some(v(0, 2, 0)), Some(v(0, 3, 0))), "passed");
        assert!(
            !skip_is_stale(Some(v(0, 2, 0)), None),
            "no running version: nothing to compare"
        );
    }
}
