//! Randomized model-based test of remote edit (upload on save).
//!
//! Mirrors the actions of `specs/RemoteEdit.tla` against the real pure parts of `edit.rs`
//! (`EditManager`, `EditSession`, `poll_step`, `link_step`, `stop_plan`, `stop_all_keeping`,
//! `rearm_unsent`, `sweep_stale_sessions`, `keep_files`) on real files in a temporary folder, with a
//! small in-test model of the server and of what the user saved. After every step it checks the
//! spec's invariants. A failure panics with the sequence number and the full action trace.
//!
//! The glue between those parts lives in `mod.rs` (`on_edit_polled`, `on_edit_read`, the
//! `Msg::EditUploaded` arm, the conflict question, `set_link`, "Stop editing") and needs gpui, so
//! `Sim` below repeats it field by field; a change there needs the same change here. Not covered:
//! the upload itself (`upload_from_edit`, a stand-in server is used), gpui, timing, a cancelled
//! task that outlives its session. What `Sim` copies from `mod.rs` instead of calling is listed in
//! `specs/README.md`; the clean fix is to move that glue into plain `EditManager` functions that
//! `mod.rs` and this test both call.
//!
//! Replay one sequence with `NEKOTERM_EDIT_MODEL_SEED=<sequence>`; change the number of sequences
//! with `NEKOTERM_EDIT_MODEL_CASES=<n>` (default 100).

use super::*;
use crate::files::Link;
use std::collections::HashMap;

const OPS_PER_SEQUENCE: usize = 150;
const MAX_VERSIONS: u32 = 3;
const MAX_CRASHES: u32 = 2;

/// xorshift64*: small, deterministic, no dependency.
struct Rng(u64);

impl Rng {
    fn for_sequence(index: u64) -> Self {
        let mut r = Rng(index.wrapping_add(1).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        for _ in 0..4 {
            r.next();
        }
        r
    }

    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        ((self.next() >> 11) % n as u64) as usize
    }
}

/// What someone else did to the server file.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Remote {
    Same,
    Changed,
    NotFile,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Outcome {
    Ok,
    Fail,
    /// An error after the write landed (the final lstat of `upload_from_edit`) and the read of the
    /// server copy back failed too (`landed_copy`): the server has our file, the session's
    /// baseline was not updated. When the read back works the real code reports Uploaded
    /// (`landed_baseline`) and the model ends it as `Ok`.
    FailAfterWrite,
    Conflict,
    NotFile,
}

/// The one upload a session can have: reading the snapshot, running, or finished and not yet
/// handled (`Msg::EditUploaded` in the channel).
enum Task {
    Read {
        stamp: LocalStamp,
        snap: PathBuf,
    },
    Up {
        stamp: LocalStamp,
        hash: [u8; 32],
        snap: PathBuf,
        force: bool,
    },
    Ack {
        stamp: LocalStamp,
        hash: [u8; 32],
        snap: PathBuf,
        outcome: Outcome,
    },
}

struct File {
    name: String,
    remote: RemotePath,
    /// The live session's id.
    id: Option<u64>,
    started: bool,
    /// The user's file while the session lives, and after a crash.
    local: Option<PathBuf>,
    versions: u32,
    /// The last saved content.
    latest: Vec<u8>,
    /// What the server has of ours.
    server: Vec<u8>,
    remote_state: Remote,
    /// The server has our own write that the session's baseline does not know (FailAfterWrite,
    /// not recovered): the next upload reports "changed on the server" (spec: `own`; a known
    /// follow-up, RemoteEditBaseline.cfg).
    own: bool,
    /// Reading the file fails for good (spec: `rbad`); only the ignored test sets it.
    read_broken: bool,
    discarded: bool,
    task: Option<Task>,
    /// The conflict question is on screen.
    dlg: bool,
}

struct Sim {
    seq: u64,
    trace: Vec<String>,
    rng: Rng,
    data: PathBuf,
    mgr: EditManager,
    link: Link,
    files: Vec<File>,
    clock: u64,
    crashes: u32,
    /// "Stop editing" question: the names it listed.
    ask: Option<Vec<String>>,
    /// Files seen in edit-kept; they must stay with the same content.
    kept_seen: HashMap<PathBuf, Vec<u8>>,
    /// Bugs to inject so the checks can be shown to fire (test-only knob, see the tests).
    bug: Option<Bug>,
    /// Conflicts reported for our own earlier write (FailAfterWrite whose read back failed): the
    /// known follow-up of RemoteEditBaseline.cfg, counted so it is not hidden.
    known_false_conflicts: u32,
}

/// Deliberate mistakes in the driver, to show the invariants fire.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Bug {
    /// Link Down removes the unsent files instead of keeping them.
    DownDeletes,
    /// The sweep is given a file's marker as "synced" however the file was edited.
    SweepTrustsMarkerOfEditedFile,
}

fn base_time() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(1_700_000_000)
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            walk(&p, out);
        } else {
            out.push(p);
        }
    }
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut v = Vec::new();
    walk(dir, &mut v);
    v
}

impl Sim {
    fn new(seq: u64, data: &Path) -> Sim {
        let mk = |n: &str| File {
            name: n.to_string(),
            remote: RemotePath::from(format!("/srv/{n}").as_str()),
            id: None,
            started: false,
            local: None,
            versions: 0,
            latest: Vec::new(),
            server: Vec::new(),
            remote_state: Remote::Same,
            own: false,
            read_broken: false,
            discarded: false,
            task: None,
            dlg: false,
        };
        Sim {
            seq,
            trace: Vec::new(),
            rng: Rng::for_sequence(seq),
            data: data.to_path_buf(),
            mgr: EditManager::new(data),
            link: Link::Up,
            files: vec![mk("f1.txt"), mk("f2.txt"), mk("f3.txt"), mk("f4.txt")],
            clock: 0,
            crashes: 0,
            ask: None,
            kept_seen: HashMap::new(),
            bug: None,
            known_false_conflicts: 0,
        }
    }

    fn fail(&self, what: &str) -> ! {
        panic!(
            "edit model: {what}\nsequence (NEKOTERM_EDIT_MODEL_SEED) = {}\ntrace:\n  {}",
            self.seq,
            self.trace.join("\n  ")
        )
    }

    fn kept_root(&self) -> PathBuf {
        self.data.join("edit-kept")
    }

    fn root(&self) -> PathBuf {
        self.data.join("edit-tmp")
    }

    fn up(&self) -> bool {
        self.link == Link::Up
    }

    fn content_of(f: &File, v: u32) -> Vec<u8> {
        format!("{}-v{v}", f.name).into_bytes()
    }

    // ---- the user and the server ------------------------------------------------------------

    /// "Edit locally": begin_download, the file arrives, activate.
    fn start_edit(&mut self, i: usize) {
        if self.files[i].started || !self.up() {
            return;
        }
        self.trace.push(format!("start_edit {i}"));
        let (name, remote) = (self.files[i].name.clone(), self.files[i].remote.clone());
        let (id, epoch, local, _c) = match self.mgr.begin_download(&remote, name.as_bytes()) {
            Ok(x) => x,
            Err(e) => self.fail(&format!("begin_download: {e}")),
        };
        let content = Self::content_of(&self.files[i], 0);
        write_owner_only_atomic(&local, &content).expect("write download");
        let stamp = stamp_of(&local);
        let ok = self.mgr.activate(
            id,
            epoch,
            remote,
            name,
            local.clone(),
            edit_baseline(),
            stamp,
            sha256_bytes(&content),
        );
        if !ok {
            self.fail("activate refused a current epoch");
        }
        let f = &mut self.files[i];
        f.started = true;
        f.id = Some(id);
        f.local = Some(local);
        f.latest = content.clone();
        f.server = content;
        f.remote_state = Remote::Same;
    }

    /// The editor saves the file (also an orphaned file after a crash: the editor is still open).
    fn save(&mut self, i: usize) {
        let f = &self.files[i];
        let Some(path) = f.local.clone() else {
            return;
        };
        if f.versions >= MAX_VERSIONS || !path.exists() {
            return;
        }
        self.trace.push(format!("save {i}"));
        self.clock += 1;
        let f = &mut self.files[i];
        f.versions += 1;
        f.latest = Self::content_of(f, f.versions);
        std::fs::write(&path, &f.latest).expect("save");
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("open");
        file.set_modified(base_time() + Duration::from_secs(10 * self.clock))
            .expect("mtime");
    }

    fn server_change(&mut self, i: usize) {
        let f = &mut self.files[i];
        if f.local.is_none() || f.remote_state != Remote::Same {
            return;
        }
        f.remote_state = if self.rng.below(2) == 0 {
            Remote::Changed
        } else {
            Remote::NotFile
        };
        self.trace.push(format!(
            "server_change {i} {:?}",
            self.files[i].remote_state
        ));
    }

    // ---- poll, read, upload, result (mod.rs) -------------------------------------------------

    /// `on_edit_polled` for one file.
    fn poll(&mut self, i: usize) {
        let Some(id) = self.files[i].id else {
            return;
        };
        let dlg = self.files[i].dlg;
        let link_up = self.up();
        let Some(s) = self.mgr.find_by_id_mut(id) else {
            return;
        };
        let now = stamp_of(&s.local_path);
        s.local_now = now;
        if s.in_flight || s.conflict.is_some() || dlg {
            return;
        }
        s.forget_stale_reason(now);
        if !link_up {
            return;
        }
        let (step, seen) = poll_step(s.local_handled, s.local_seen, now);
        s.local_seen = seen;
        if let (PollStep::Read, Some(stamp)) = (step, now) {
            s.in_flight = true;
            let snap = self.mgr.next_snapshot_path(id);
            self.trace.push(format!("poll {i}: read"));
            self.files[i].task = Some(Task::Read { stamp, snap });
        } else {
            self.trace.push(format!("poll {i}: {step:?}"));
        }
    }

    /// `on_edit_read`: the snapshot was read.
    fn read_done(&mut self, i: usize) {
        if !matches!(self.files[i].task, Some(Task::Read { .. })) {
            return;
        }
        let Some(Task::Read { stamp, snap }) = self.files[i].task.take() else {
            return;
        };
        let id = self.files[i].id.expect("a task has a session");
        if !self.up() {
            // `self.slot.get()` is None: nothing happens, the file stays as it was.
            let _ = std::fs::remove_file(&snap);
            self.mgr.find_by_id_mut(id).expect("session").in_flight = false;
            self.trace.push(format!("read_done {i}: no client"));
            return;
        }
        let local = self.files[i].local.clone().expect("local");
        let res = if self.files[i].read_broken {
            Err(EditReadError::Io("unreadable".into()))
        } else {
            read_edit_snapshot(&local, stamp, &snap)
        };
        let s = self.mgr.find_by_id_mut(id).expect("session");
        if res.is_ok() {
            s.read_succeeded();
        }
        match res {
            Err(EditReadError::TooLarge) => unreachable!("small files"),
            Err(EditReadError::Io(_) | EditReadError::Snapshot(_)) => {
                let _ = std::fs::remove_file(&snap);
                // Quiet retries first (EditSession::read_error), then shown.
                let lasting = s.read_error(stamp, UnsentReason::ReadFailed);
                self.trace
                    .push(format!("read_done {i}: read error (lasting {lasting})"));
            }
            Err(_) => {
                let _ = std::fs::remove_file(&snap);
                s.in_flight = false;
                s.local_seen = None;
                self.trace.push(format!("read_done {i}: file changed"));
            }
            Ok(hash) if hash == s.local_hash => {
                let _ = std::fs::remove_file(&snap);
                s.in_flight = false;
                s.local_handled = Some(stamp);
                s.local_seen = None;
                self.mgr.mark_uploaded(id, stamp);
                self.trace.push(format!("read_done {i}: same bytes"));
            }
            Ok(hash) => {
                self.trace.push(format!("read_done {i}: upload starts"));
                self.files[i].task = Some(Task::Up {
                    stamp,
                    hash,
                    snap,
                    force: false,
                });
            }
        }
    }

    /// The server side of `upload_from_edit`: check the server copy, then replace it; or fail.
    fn upload_step(&mut self, i: usize) {
        if !matches!(self.files[i].task, Some(Task::Up { .. })) {
            return;
        }
        let Some(Task::Up {
            stamp,
            hash,
            snap,
            force,
        }) = self.files[i].task.take()
        else {
            return;
        };
        let fail = self.rng.below(6) == 0;
        let remote = self.files[i].remote_state;
        let own = self.files[i].own;
        // The write happens when the server copy matches the baseline (or the user chose to
        // overwrite): `own` is a server copy that does not.
        let can_write =
            (remote == Remote::Same && (!own || force)) || (force && remote == Remote::Changed);
        let outcome = if fail {
            if can_write && self.rng.below(2) == 0 {
                Outcome::FailAfterWrite
            } else {
                Outcome::Fail
            }
        } else {
            match remote {
                Remote::Same if own && !force => {
                    self.known_false_conflicts += 1;
                    Outcome::Conflict
                }
                Remote::Same => Outcome::Ok,
                Remote::Changed if force => Outcome::Ok,
                Remote::Changed => Outcome::Conflict,
                Remote::NotFile => Outcome::NotFile,
            }
        };
        // After an error that came after the write, `upload_from_edit` reads the server copy
        // back: when it is our snapshot the upload is reported as done (recovered); when that
        // read fails too the error stands and the baseline stays old.
        let recovered = outcome == Outcome::FailAfterWrite && self.rng.below(2) == 0;
        if matches!(outcome, Outcome::Ok | Outcome::FailAfterWrite) {
            self.files[i].own = outcome == Outcome::FailAfterWrite && !recovered;
            self.files[i].server = std::fs::read(&snap).expect("snapshot");
            self.files[i].remote_state = Remote::Same;
        }
        self.trace.push(format!(
            "upload_step {i}: {outcome:?} (force {force}, recovered {recovered})"
        ));
        let outcome = if recovered { Outcome::Ok } else { outcome };
        self.files[i].task = Some(Task::Ack {
            stamp,
            hash,
            snap,
            outcome,
        });
    }

    /// The `Msg::EditUploaded` arm.
    fn ack(&mut self, i: usize) {
        if !matches!(self.files[i].task, Some(Task::Ack { .. })) {
            return;
        }
        let Some(Task::Ack {
            stamp,
            hash,
            snap,
            outcome,
        }) = self.files[i].task.take()
        else {
            return;
        };
        let id = self.files[i].id.expect("session");
        self.mgr.finish_upload(id, self.mgr.epoch());
        let s = self.mgr.find_by_id_mut(id).expect("session");
        let replaced = s.end_upload();
        self.trace
            .push(format!("ack {i}: {outcome:?} replaced={replaced}"));
        match outcome {
            Outcome::Ok => {
                let _ = std::fs::remove_file(&snap);
                if let Some(old) = s.conflict.take() {
                    let _ = std::fs::remove_file(&old.snapshot_path);
                }
                s.local_handled = Some(stamp);
                s.local_seen = None;
                s.local_hash = hash;
                self.mgr.mark_uploaded(id, stamp);
                self.files[i].dlg = false;
            }
            Outcome::Conflict => {
                s.local_handled = Some(stamp);
                s.local_seen = None;
                s.local_now = Some(stamp);
                s.unsent_reason = Some(UnsentReason::Declined);
                if let Some(old) = s.conflict.replace(ActiveConflict {
                    local_stamp: stamp,
                    local_hash: hash,
                    snapshot_path: snap.clone(),
                }) && old.snapshot_path != snap
                {
                    let _ = std::fs::remove_file(&old.snapshot_path);
                }
                self.files[i].dlg = true;
            }
            Outcome::NotFile => {
                s.local_handled = Some(stamp);
                s.local_seen = None;
                s.local_now = Some(stamp);
                s.unsent_reason = Some(UnsentReason::ServerChanged);
                let _ = std::fs::remove_file(&snap);
                if let Some(old) = s.conflict.take() {
                    let _ = std::fs::remove_file(&old.snapshot_path);
                }
                self.files[i].dlg = false;
            }
            Outcome::Fail | Outcome::FailAfterWrite => {
                let _ = std::fs::remove_file(&snap);
                if let Some(old) = s.conflict.take() {
                    let _ = std::fs::remove_file(&old.snapshot_path);
                }
                s.local_handled = if replaced { s.uploaded } else { Some(stamp) };
                s.local_seen = None;
                s.local_now = Some(stamp);
                s.unsent_reason = Some(UnsentReason::Failed);
                self.files[i].dlg = false;
            }
        }
    }

    /// The conflict question: Overwrite (`force_upload_edit`) or Cancel.
    fn answer(&mut self, i: usize) {
        if !self.files[i].dlg {
            return;
        }
        let id = self.files[i].id.expect("session");
        let overwrite = self.rng.below(2) == 0;
        let link_up = self.up();
        let s = self.mgr.find_by_id_mut(id).expect("session");
        self.files[i].dlg = false;
        if overwrite {
            if !link_up {
                // "Not connected": the conflict is dropped.
                if let Some(old) = s.conflict.take() {
                    let _ = std::fs::remove_file(&old.snapshot_path);
                }
                self.trace.push(format!("overwrite {i}: not connected"));
                return;
            }
            if s.in_flight {
                return;
            }
            let c = s.conflict.clone().expect("a question has a conflict");
            s.in_flight = true;
            self.trace.push(format!("overwrite {i}"));
            self.files[i].task = Some(Task::Up {
                stamp: c.local_stamp,
                hash: c.local_hash,
                snap: c.snapshot_path,
                force: true,
            });
        } else {
            if let Some(old) = s.conflict.take() {
                let _ = std::fs::remove_file(&old.snapshot_path);
                s.unsent_reason = Some(UnsentReason::Declined);
            }
            self.trace.push(format!("decline {i}"));
        }
    }

    // ---- links ------------------------------------------------------------------------------

    fn connecting(&mut self) {
        if self.link == Link::Connecting {
            return;
        }
        self.leave_up(Link::Connecting, "link Connecting");
    }

    /// The link dropped and an automatic reconnect is pending (spec: `LinkWaiting`): like
    /// Connecting for the sessions, which stay.
    fn waiting_for_reconnect(&mut self) {
        // Spec `LinkWaiting`: from Up or Connecting only (Down to Waiting is not a step).
        if !matches!(self.link, Link::Up | Link::Connecting) {
            return;
        }
        self.leave_up(Link::lost("lost".into(), true), "link Waiting");
    }

    /// The automatic reconnect ended without a connection (spec: `ReconnectCancelled`): the waiting
    /// link goes Down for good and the sessions stop, keeping unsent files.
    fn reconnect_ends(&mut self) {
        if let Some(down) = self.link.without_reconnect() {
            assert_eq!(link_step(self.up(), &down), LinkStep::StopKeepingUnsent);
            self.link_down();
        }
    }

    /// A change of the link that is not Up and does not stop the sessions.
    fn leave_up(&mut self, to: Link, name: &str) {
        let step = link_step(self.up(), &to);
        assert_eq!(step, LinkStep::Nothing);
        self.trace.push(name.into());
        self.link = to;
        // close_edit_conflict_dialogs_for_link_change: the questions go.
        for f in &mut self.files {
            f.dlg = false;
        }
        // The same for the sessions: a conflict nobody can answer is dropped, and the file is
        // uploaded again when the link is back (`drop_conflict_to_reask`).
        for f in &self.files {
            if let Some(id) = f.id
                && let Some(s) = self.mgr.find_by_id_mut(id)
            {
                s.drop_conflict_to_reask();
            }
        }
    }

    fn link_down(&mut self) {
        if matches!(self.link, Link::Down(_)) {
            return;
        }
        let to = Link::Down("lost".into());
        let step = link_step(self.up(), &to);
        assert_eq!(step, LinkStep::StopKeepingUnsent);
        self.trace.push("link Down".into());
        self.link = to;
        for f in &mut self.files {
            f.dlg = false;
        }
        if self.mgr.has_any() {
            self.stop_keeping();
        }
    }

    fn link_up(&mut self, attach: bool) {
        let was_up = self.up();
        let step = link_step(was_up, &Link::Up);
        self.trace.push(format!("link Up (attach {attach})"));
        self.link = Link::Up;
        if attach || step == LinkStep::Resume {
            self.mgr.rearm_unsent();
        }
    }

    // ---- stopping ---------------------------------------------------------------------------

    /// A running upload task may have landed on the server before it is cancelled (spec: `Ended`
    /// with `w`). Call it BEFORE the stop: the snapshot is read from the session folder, which the
    /// cleanup removes.
    fn land_running_uploads(&mut self, landed: bool) {
        if !landed {
            return;
        }
        let mut n = 0;
        for f in &mut self.files {
            if f.id.is_none() {
                continue;
            }
            if let Some(Task::Up { snap, force, .. }) = &f.task
                && (*force || (f.remote_state == Remote::Same && !f.own))
                && let Ok(b) = std::fs::read(snap)
            {
                f.server = b;
                f.own = false;
                n += 1;
            }
        }
        if n > 0 {
            self.trace
                .push(format!("upload landed during the stop ({n})"));
        }
    }

    /// What a stop leaves with the files: the sessions are gone.
    fn sessions_ended(&mut self, discarded: &[String]) {
        for f in &mut self.files {
            if f.id.is_none() {
                continue;
            }
            f.id = None;
            f.task = None;
            f.dlg = false;
            if discarded.contains(&f.name) {
                f.discarded = true;
            }
        }
    }

    /// stop_all_keeping, then the cleanup of the old session folder.
    fn stop_keeping(&mut self) {
        // Sometimes the kept folder cannot be made: a plain file is in its place.
        let block = self.rng.below(5) == 0 && !self.kept_root().exists();
        if block {
            std::fs::write(self.kept_root(), b"in the way").expect("block");
            self.trace.push("kept folder blocked".into());
        }
        let landed = self.rng.below(2) == 0;
        self.trace.push("stop keeping unsent".into());
        self.land_running_uploads(landed);
        if self.bug == Some(Bug::DownDeletes) {
            let stop = self.mgr.stop_all();
            if let Some(dir) = &stop.old_session_dir {
                cleanup_session_dir(dir, &stop.edit_tmp_root);
            }
            self.sessions_ended(&[]);
            return;
        }
        let (stop, report) = self.mgr.stop_all_keeping(SystemTime::now());
        if let Some(dir) = &stop.old_session_dir {
            cleanup_session_dir(dir, &stop.edit_tmp_root);
        }
        if block {
            let _ = std::fs::remove_file(self.kept_root());
        }
        self.sessions_ended(&[]);
        let _ = report;
    }

    /// stop_all (nothing kept), then the cleanup.
    fn stop_discarding(&mut self, discarded: Vec<String>) {
        let landed = self.rng.below(2) == 0;
        self.trace.push(format!("stop discarding {discarded:?}"));
        self.land_running_uploads(landed);
        let stop = self.mgr.stop_all();
        if let Some(dir) = &stop.old_session_dir {
            cleanup_session_dir(dir, &stop.edit_tmp_root);
        }
        self.sessions_ended(&discarded);
    }

    /// `stop_editing_clicked`.
    fn stop_click(&mut self) {
        if self.mgr.is_empty() || self.ask.is_some() {
            return;
        }
        let unsent = self.mgr.unsent_files();
        if stop_plan(unsent.len()) == StopPlan::JustStop {
            self.stop_discarding(Vec::new());
        } else {
            let names: Vec<String> = unsent.into_iter().map(|(n, _)| n).collect();
            self.trace.push(format!("stop click: asks about {names:?}"));
            self.ask = Some(names);
        }
    }

    /// An answer to the question: keep, discard or cancel.
    fn ask_answer(&mut self) {
        let Some(asked) = self.ask.take() else {
            return;
        };
        match self.rng.below(3) {
            0 => {
                self.trace.push("ask: keep".into());
                self.stop_keeping();
            }
            1 => {
                let now: Vec<String> = self
                    .mgr
                    .unsent_files()
                    .into_iter()
                    .map(|(n, _)| n)
                    .collect();
                if now != asked {
                    self.trace.push("ask: discard, asks again".into());
                    self.ask = None;
                    self.stop_click();
                } else {
                    self.stop_discarding(asked);
                }
            }
            _ => self.trace.push("ask: cancel".into()),
        }
    }

    /// shutdown / Drop: stop_edits_keeping_quietly.
    fn close_view(&mut self) {
        self.trace.push("close view".into());
        self.ask = None;
        self.stop_keeping();
    }

    // ---- crash and sweep --------------------------------------------------------------------

    /// The process dies: nothing is cleaned up, the lock goes, the next process starts.
    fn crash(&mut self) {
        if self.crashes >= MAX_CRASHES {
            return;
        }
        self.crashes += 1;
        self.trace.push("crash + restart".into());
        let landed = self.rng.below(2) == 0;
        self.land_running_uploads(landed);
        let fresh = EditManager::new(&self.data);
        drop(std::mem::replace(&mut self.mgr, fresh));
        self.sessions_ended(&[]);
        self.ask = None;
        self.link = Link::Connecting;
    }

    fn sweep(&mut self) {
        self.trace.push("sweep".into());
        if self.bug == Some(Bug::SweepTrustsMarkerOfEditedFile) {
            // Rewrite every marker to the file's own time first, as a sweep that cannot tell.
            for dir in std::fs::read_dir(self.root())
                .into_iter()
                .flatten()
                .flatten()
            {
                for m in std::fs::read_dir(dir.path())
                    .into_iter()
                    .flatten()
                    .flatten()
                {
                    let p = m.path();
                    if p.extension().is_some_and(|e| e == "synced")
                        && let Some(id) = p.file_stem().and_then(|s| s.to_str())
                        && let Ok(rd) = std::fs::read_dir(dir.path().join(id))
                        && let Some(file) = rd.flatten().next()
                        && let Ok(t) = std::fs::metadata(file.path()).and_then(|m| m.modified())
                        && let Ok(f) = std::fs::OpenOptions::new().write(true).open(&p)
                    {
                        let _ = f.set_modified(t);
                    }
                }
            }
        }
        let root = self.root();
        let kept = self.kept_root();
        let _ = sweep_stale_sessions(&root, &kept, SystemTime::now());
        // Orphaned files that left the disk are no longer the user's to edit.
        for f in &mut self.files {
            if f.id.is_none()
                && let Some(p) = &f.local
                && !p.exists()
            {
                f.local = None;
            }
        }
    }

    // ---- invariants -------------------------------------------------------------------------

    /// The content of every user-visible file under edit-tmp and edit-kept (not the upload copies).
    fn contents_on_disk(&self) -> Vec<Vec<u8>> {
        [self.root(), self.kept_root()]
            .iter()
            .flat_map(|d| files_under(d))
            .filter(|p| !p.components().any(|c| c.as_os_str() == "snaps"))
            .filter(|p| {
                // Bookkeeping, never a user file: the unannounced marker and the origin notes.
                p.file_name().and_then(|n| n.to_str()).is_none_or(|n| {
                    n != UNANNOUNCED_NAME
                        && !n.ends_with(".nekoterm-origin")
                        && !n.ends_with(ORIGIN_SUFFIX)
                })
            })
            .filter_map(|p| std::fs::read(p).ok())
            .collect()
    }

    fn check(&mut self) {
        let at_risk = |f: &File| f.started && f.latest != f.server && !f.discarded;
        let on_disk = if self.files.iter().any(at_risk) {
            self.contents_on_disk()
        } else {
            Vec::new()
        };
        for f in self.files.iter().filter(|f| at_risk(f)) {
            // NoLostEdit: what the user saved is on the server, in the session or an unowned
            // folder (the sweep recovers it), in edit-kept, or discarded on purpose.
            if !on_disk.contains(&f.latest) {
                self.fail(&format!(
                    "NoLostEdit: {} saved {:?} is nowhere (server has {:?})",
                    f.name,
                    String::from_utf8_lossy(&f.latest),
                    String::from_utf8_lossy(&f.server)
                ));
            }
        }
        // KeptIsNeverRemoved.
        for (p, b) in &self.kept_seen {
            match std::fs::read(p) {
                Ok(now) if now == *b => {}
                _ => self.fail(&format!(
                    "KeptIsNeverRemoved: {} changed or went",
                    p.display()
                )),
            }
        }
        // The marker of an unannounced folder is bookkeeping: the next sweep clears it on purpose.
        for p in files_under(&self.kept_root())
            .into_iter()
            .filter(|p| p.file_name().is_none_or(|n| n != UNANNOUNCED_NAME))
        {
            if let Ok(b) = std::fs::read(&p) {
                self.kept_seen.insert(p, b);
            }
        }
        // The session records match the folder and the tasks.
        let live: Vec<usize> = (0..self.files.len())
            .filter(|&i| self.files[i].id.is_some())
            .collect();
        if self.mgr.sessions().len() != live.len() {
            self.fail("SessionMatchesFolder: session count differs from the files in a session");
        }
        for i in live {
            let f = &self.files[i];
            let id = f.id.expect("live");
            let local = f.local.clone().expect("local");
            let s = self
                .mgr
                .sessions()
                .iter()
                .find(|s| s.id == id)
                .unwrap_or_else(|| self.fail("a live file has no session"));
            if !local.exists() || !local.starts_with(self.mgr.session_dir()) {
                self.fail("SessionMatchesFolder: a live file is not in this process's folder");
            }
            // NoOverlappingUploads: one task per file, and in_flight says whether there is one.
            if s.in_flight != f.task.is_some() {
                self.fail(&format!(
                    "NoOverlappingUploads: in_flight={} but task present={}",
                    s.in_flight,
                    f.task.is_some()
                ));
            }
            // QuestionHasConflict.
            if f.dlg && s.conflict.is_none() {
                self.fail("QuestionHasConflict: a question without a conflict");
            }
            // UploadedIsTruthful: a file the session calls synced has the server's content, and so
            // does one whose marker carries its own modified time.
            let disk = std::fs::read(&local).expect("read local");
            let synced = s.state_at(stamp_of(&local)) == EditState::Synced;
            if synced && disk != f.server {
                self.fail(&format!(
                    "UploadedIsTruthful: {} is Synced but the server has {:?}, the file {:?}",
                    f.name,
                    String::from_utf8_lossy(&f.server),
                    String::from_utf8_lossy(&disk)
                ));
            }
            let marker = self.mgr.session_dir().join(format!("{id}{SYNCED_SUFFIX}"));
            let mtime = std::fs::metadata(&local).and_then(|m| m.modified()).ok();
            let mark = std::fs::metadata(&marker).and_then(|m| m.modified()).ok();
            if mark.is_some() && mark == mtime && disk != f.server {
                self.fail(&format!(
                    "UploadedIsTruthful: the marker of {} says synced but the server differs",
                    f.name
                ));
            }
        }
    }

    // ---- driving ----------------------------------------------------------------------------

    /// The next step of the file's upload: a poll, the snapshot read, the server, the result.
    fn advance(&mut self, i: usize) {
        match self.files[i].task {
            None => self.poll(i),
            Some(Task::Read { .. }) => self.read_done(i),
            Some(Task::Up { .. }) => self.upload_step(i),
            Some(Task::Ack { .. }) => self.ack(i),
        }
    }

    fn step(&mut self) {
        let i = self.rng.below(self.files.len());
        // A file with a session, for the actions that move an upload along.
        let live: Vec<usize> = (0..self.files.len())
            .filter(|&k| self.files[k].id.is_some())
            .collect();
        let live_pick = if live.is_empty() {
            i
        } else {
            live[self.rng.below(live.len())]
        };
        // Per thousand: uploads mostly go through; link changes, closes and crashes are rare.
        let r = self.rng.below(1000);
        let mut at = 0;
        let mut hit = |weight: usize| {
            at += weight;
            r < at
        };
        if hit(40) {
            self.start_edit(i)
        } else if hit(150) {
            self.save(i)
        } else if hit(60) {
            self.server_change(i)
        } else if hit(500) {
            // The server is slow two times in three: an upload task stays in the Up stage long
            // enough for a stop or a crash to meet it (the "landed" branch).
            let slow = matches!(self.files[live_pick].task, Some(Task::Up { .. }))
                && self.rng.below(3) != 0;
            if !slow {
                self.advance(live_pick)
            }
        } else if hit(120) {
            // Answer a question that is on screen when there is one.
            let asked = (0..self.files.len()).find(|&k| self.files[k].dlg);
            self.answer(asked.unwrap_or(i))
        } else if hit(12) {
            self.connecting()
        } else if hit(8) {
            self.waiting_for_reconnect()
        } else if hit(6) {
            self.reconnect_ends()
        } else if hit(10) {
            self.link_down()
        } else if hit(25) {
            let attach = self.rng.below(2) == 0;
            self.link_up(attach)
        } else if hit(15) {
            self.stop_click()
        } else if hit(25) {
            self.ask_answer()
        } else if hit(3) {
            self.close_view()
        } else if hit(4) {
            self.crash()
        } else {
            self.sweep()
        }
        self.check();
    }

    /// Fairness: the link stays up, nothing is saved, every step runs: then each saved edit is
    /// uploaded, or shown as failed or conflicted (SavedEditSettles).
    fn settle(&mut self) {
        self.trace.push("settle".into());
        if !matches!(self.link, Link::Up) {
            self.link_up(true);
        }
        for _ in 0..12 {
            for i in 0..self.files.len() {
                self.poll(i);
                self.read_done(i);
                self.upload_step(i);
                self.ack(i);
            }
            self.check();
        }
        for f in &self.files {
            let Some(id) = f.id else {
                continue;
            };
            let s = self
                .mgr
                .sessions()
                .iter()
                .find(|s| s.id == id)
                .expect("session");
            let state = s.state_at(stamp_of(&s.local_path));
            let shown = match state {
                EditState::Synced | EditState::Conflict => true,
                // A reason counts only when it is for the file as it is now: the code keeps
                // unsent_reason when the file is saved again (the spec's whyc).
                EditState::NotUploaded(r) => {
                    r != UnsentReason::Saved && s.local_handled == stamp_of(&s.local_path)
                }
                EditState::Uploading => false,
            };
            if !shown {
                self.fail(&format!(
                    "SavedEditSettles: {} is {state:?}, neither uploaded nor shown as failed",
                    f.name
                ));
            }
        }
    }

    /// The conflict is answerable: a session in Conflict has its question on screen. The pure
    /// `rearm_unsent` skips such a session and the poll does too, so only the question can end it.
    fn check_conflicts_answerable(&self) {
        for f in &self.files {
            let Some(id) = f.id else {
                continue;
            };
            let s = self
                .mgr
                .sessions()
                .iter()
                .find(|s| s.id == id)
                .expect("session");
            if s.conflict.is_some() && !f.dlg && !s.in_flight {
                self.fail(&format!(
                    "ConflictGetsAnswered: {} is in Conflict (\"waiting for you\") with no question on screen",
                    f.name
                ));
            }
        }
    }
}

fn run_sequence(seq: u64, bug: Option<Bug>, answerable: bool) -> Vec<String> {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut sim = Sim::new(seq, dir.path());
    sim.bug = bug;
    for _ in 0..OPS_PER_SEQUENCE {
        sim.step();
        if answerable {
            sim.check_conflicts_answerable();
        }
    }
    sim.settle();
    drop(sim.mgr.stop_all());
    sim.trace
}

fn cases() -> std::ops::Range<u64> {
    if let Some(s) = std::env::var("NEKOTERM_EDIT_MODEL_SEED")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        return s..s + 1;
    }
    let n: u64 = std::env::var("NEKOTERM_EDIT_MODEL_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(100);
    0..n
}

/// A trace line without its numbers, for counting what the random sequences did.
fn action_key(line: &str) -> String {
    line.split_whitespace()
        .map(|w| w.trim_end_matches(':'))
        .filter(|w| {
            !w.chars()
                .all(|c| c.is_ascii_digit() || c == '(' || c == ')')
        })
        .take(3)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Actions the default run must reach, so a branch that cannot happen any more (the snapshot
/// gone before a stop reads it, a question closed before it is answered) is noticed.
const MUST_HAPPEN: &[&str] = &[
    "ack Ok",
    "ack Conflict",
    "ack NotFile",
    "ack Fail",
    "upload_step FailAfterWrite (force",
    "overwrite",
    "overwrite not connected",
    "decline",
    "upload landed during",
    "stop keeping unsent",
    "stop discarding",
    "crash + restart",
    "sweep",
    "link Down",
    "link Waiting",
];

#[test]
fn remote_edit_matches_the_spec_model_on_random_sequences() {
    let range = cases();
    let all = std::env::var("NEKOTERM_EDIT_MODEL_SEED").is_err();
    let mut tally = std::collections::BTreeMap::<String, usize>::new();
    for seq in range {
        for line in run_sequence(seq, None, false) {
            *tally.entry(action_key(&line)).or_default() += 1;
        }
    }
    if all {
        let missing: Vec<&&str> = MUST_HAPPEN
            .iter()
            .filter(|k| !tally.keys().any(|t| t.starts_with(**k)))
            .collect();
        assert!(
            missing.is_empty(),
            "the random sequences never did {missing:?}; counts: {tally:?}"
        );
    }
}

/// The checks fire: a driver that deletes unsent files on Down, or whose sweep cannot tell an
/// edited file, is caught within the default number of sequences.
#[test]
fn the_model_checks_catch_deliberate_bugs() {
    for bug in [Bug::DownDeletes, Bug::SweepTrustsMarkerOfEditedFile] {
        let caught = (0..400).any(|seq| {
            // run_sequence returns the trace; a caught bug panics before that
            std::panic::catch_unwind(|| drop(run_sequence(seq, Some(bug), false))).is_err()
        });
        assert!(caught, "{bug:?} was not caught by any sequence");
    }
}

/// specs/RemoteEditConflict.cfg: a conflict question closed by a link change must not leave the
/// session in Conflict with nothing to answer. `Sim::connecting()` is our copy of what
/// `FilesView::set_link` does (it calls the real `drop_conflict_to_reask`); the gpui test next to
/// `edit_conflict_dialog_pauses_polling_and_rejects_stale_overwrite` drives the real `set_link`.
#[test]
fn model_of_glue_conflict_question_closed_by_a_link_change() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut sim = Sim::new(0, dir.path());
    sim.start_edit(0);
    sim.save(0);
    sim.server_change(0);
    sim.files[0].remote_state = Remote::Changed;
    for _ in 0..3 {
        sim.poll(0);
    }
    sim.read_done(0);
    sim.upload_step(0);
    sim.mgr_force_outcome_conflict(0);
    sim.ack(0);
    assert!(sim.files[0].dlg, "the conflict question is open");
    sim.connecting();
    sim.link_up(false);
    sim.check_conflicts_answerable();
}

/// specs/RemoteEditReadErr.cfg: a file that stays unreadable is shown as "could not read the
/// file" and not read again (`on_edit_read`, Io: the real `EditSession::read_failed`).
#[test]
fn model_of_glue_lasting_read_error_is_shown() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut sim = Sim::new(0, dir.path());
    sim.start_edit(0);
    sim.save(0);
    sim.files[0].read_broken = true;
    sim.settle();
}

impl Sim {
    /// Test helper: make the finished upload of file `i` a conflict (the server changed).
    fn mgr_force_outcome_conflict(&mut self, i: usize) {
        if let Some(Task::Ack { outcome, .. }) = &mut self.files[i].task {
            *outcome = Outcome::Conflict;
        }
    }
}
