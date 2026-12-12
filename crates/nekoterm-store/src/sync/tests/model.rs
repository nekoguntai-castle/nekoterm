//! Randomized model-based test of sync (`specs/Sync.tla`) against the real `prepare_sync` and
//! `apply_sync`: two devices (an in-memory store with a vault each, a state folder each) and one
//! sync file in a temporary folder. Two bookmarks are the entities; a title is a unique token, a
//! saved password another. A run is a slot: one manual plan per device (planned, then applied
//! later) and one automatic plan per device (made as the worker does, never with conflicts or
//! passwords, applied later), so plans overlap with edits and with the other device's applies.
//!
//! Checked after every apply, against the spec's rules:
//! * a plan is refused (`RemoteChangedDuringReview` / `LocalChangedDuringReview`) exactly when the
//!   file or the local titles changed after it was made;
//! * an applied entity equals the three-way merge of the plan's local, remote and baseline value
//!   (a conflict is in the plan and the answer decides) on both sides (`NoSilentEntityLoss`);
//! * a run without passwords leaves every password, local and in the file, as it was;
//! * a password that is neither the one both sides had at the last include sync nor asked about
//!   is never dropped (`NoSilentSecretLoss`); `secrets_hold` turns this check on;
//! * the file's revision never goes down.
//!
//! At the end of each sequence both devices sync with no edits left (the first keeps its side of
//! a conflict, the second takes the file's, the first syncs again) and must hold the file's
//! content. The stamp recording of the app (`AutoSyncGuard`) is not driven here.
//!
//! Replay one sequence with `NEKOTERM_SYNC_MODEL_SEED=<n>`; raise the number of sequences with
//! `NEKOTERM_SYNC_MODEL_CASES=<n>` (default 24).

use super::super::*;
use super::{init_vault, open_test_store, WEAK};
use crate::vault::Vault;

const PASS: &str = "model-pass";
const STEPS: usize = 40;
const ENTS: usize = 2;

struct Rng(u64);

impl Rng {
    fn new(seq: u64) -> Self {
        let mut r = Rng(seq.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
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

type Vals = Vec<Option<String>>;

struct Run {
    plan: SyncPlan,
    inc: bool,
    titles: Vals,
    secs: Vals,
    rtitles: Vals,
    rsecs: Vals,
    sha: Option<[u8; 32]>,
}

struct Dev {
    store: Store,
    vault: Vault,
    dir: PathBuf,
    inc: bool,
    /// Ghost: the title each entity had after this device's last sync (the baseline).
    base: Vals,
    /// Ghost: the password both sides had after this device's last include sync.
    known: Vals,
    slots: [Option<Run>; 2],
}

#[derive(Default)]
struct Counts {
    applied: usize,
    stale_remote: usize,
    stale_local: usize,
    conflicts: usize,
    auto_conflicts: usize,
    deletes: usize,
    inc_applied: usize,
    secret_asks: usize,
    secret_silent: usize,
}

struct Model {
    seq: u64,
    file: PathBuf,
    ids: Vec<String>,
    devs: Vec<Dev>,
    tok: u64,
    log: Vec<String>,
    secrets_hold: bool,
    c: Counts,
    _tmp: tempfile::TempDir,
}

impl Model {
    fn fail(&self, what: &str) -> ! {
        let tail: Vec<&str> = self.log.iter().rev().take(14).map(String::as_str).collect();
        panic!(
            "sync model: {what}\nsequence (NEKOTERM_SYNC_MODEL_SEED) = {}\nlast actions (newest first):\n  {}",
            self.seq,
            tail.join("\n  ")
        );
    }

    fn title(&self, d: usize, e: usize) -> Option<String> {
        self.devs[d]
            .store
            .get_bookmark(&self.ids[e])
            .ok()
            .map(|b| b.title)
    }

    fn secret(&self, d: usize, e: usize) -> Option<String> {
        let dev = &self.devs[d];
        let b = dev.store.get_bookmark(&self.ids[e]).ok()?;
        match dev
            .store
            .read_secret(&dev.vault, &SecretKey::password(&b.id), Some(&b))
        {
            Ok(SecretRead::Value(v)) => Some(v.expose().to_string()),
            _ => None,
        }
    }

    fn titles(&self, d: usize) -> Vals {
        (0..ENTS).map(|e| self.title(d, e)).collect()
    }

    fn secs(&self, d: usize) -> Vals {
        (0..ENTS).map(|e| self.secret(d, e)).collect()
    }

    /// The file's titles, passwords, revision and hash.
    fn remote(&self) -> Option<(Vals, Vals, u64, [u8; 32])> {
        let (bytes, stamp) = read_sync_file_bounded(&self.file).ok()?;
        let env = parse_envelope(&bytes).ok()?;
        let doc = open_envelope(&env, PASS).ok()?;
        let titles = self
            .ids
            .iter()
            .map(|id| {
                doc.bookmarks
                    .iter()
                    .find(|b| &b.id == id)
                    .map(|b| b.title.clone())
            })
            .collect();
        let items = match &doc.secrets {
            Some(enc) => decrypt_secrets(enc, PASS).ok()?,
            None => Vec::new(),
        };
        let secs = self
            .ids
            .iter()
            .map(|id| {
                items
                    .iter()
                    .find(|(k, _, _)| &k.owner == id)
                    .map(|(_, v, _)| v.expose().to_string())
            })
            .collect();
        Some((titles, secs, env.revision, stamp.sha256))
    }

    fn fresh(&mut self) -> String {
        self.tok += 1;
        format!("t{}", self.tok)
    }

    fn opts<'a>(&'a self, d: usize, inc: bool) -> SyncOptions<'a> {
        let dev = &self.devs[d];
        SyncOptions {
            sync_path: &self.file,
            state_dir: &dev.dir,
            passphrase: PASS,
            include_secrets: inc,
            secret_store: inc.then_some(&dev.vault as &dyn SecretStore),
            kdf: WEAK,
        }
    }

    fn make_run(&mut self, d: usize, inc: bool, rng: &mut Rng, answer: Option<bool>) -> Run {
        let mut plan = match prepare_sync(&self.devs[d].store, &self.opts(d, inc)) {
            Ok(p) => p,
            Err(e) => self.fail(&format!("prepare failed: {e}")),
        };
        for i in 0..plan.conflicts.len() {
            let keep_local = answer.unwrap_or_else(|| rng.below(2) == 0);
            plan.set_conflict_resolution(
                i,
                if keep_local {
                    ConflictChoice::KeepLocal
                } else {
                    ConflictChoice::KeepRemote
                },
            );
        }
        let (rtitles, rsecs, sha) = match self.remote() {
            Some((t, s, _, h)) => (t, s, Some(h)),
            None => (vec![None; ENTS], vec![None; ENTS], None),
        };
        Run {
            plan,
            inc,
            titles: self.titles(d),
            secs: self.secs(d),
            rtitles,
            rsecs,
            sha,
        }
    }

    fn apply(&mut self, d: usize, run: Run) {
        let remote_stale = self.remote().map(|r| r.3) != run.sha;
        let local_stale = self.titles(d) != run.titles || (run.inc && self.secs(d) != run.secs);
        let tok = run.inc.then(|| self.devs[d].store.lock_token());
        let sec = run.inc.then_some(&self.devs[d].vault as &dyn SecretStore);
        let before_rev = self.remote().map_or(0, |r| r.2);
        let pre_secs = self.secs(d);
        let res = apply_sync(&self.devs[d].store, &run.plan, PASS, sec, tok);
        match (&res, remote_stale, local_stale) {
            (Err(SyncError::RemoteChangedDuringReview), true, _) => {
                self.c.stale_remote += 1;
                return;
            }
            (Err(SyncError::LocalChangedDuringReview), false, true) => {
                self.c.stale_local += 1;
                return;
            }
            (Ok(_), false, false) => {}
            (r, rs, ls) => self.fail(&format!(
                "apply result {:?} but the file changed = {rs}, the store changed = {ls}",
                r.as_ref().map(|_| "ok").map_err(|e| e.to_string())
            )),
        }
        self.c.applied += 1;
        if run.inc {
            self.c.inc_applied += 1;
        }
        let Some((rt, rsx, rev, _)) = self.remote() else {
            self.fail("the file is unreadable after an apply")
        };
        if rev < before_rev {
            self.fail("the file's revision went down");
        }
        let lt = self.titles(d);
        let ls = self.secs(d);
        for e in 0..ENTS {
            let (lv, rv, bv) = (&run.titles[e], &run.rtitles[e], &self.devs[d].base[e]);
            let conflict = lv != rv && lv != bv && rv != bv;
            let answer = run
                .plan
                .conflicts
                .iter()
                .find(|c| c.id == self.ids[e])
                .map(|c| c.resolution);
            let want = if lv == rv {
                lv.clone()
            } else if lv == bv {
                rv.clone()
            } else if rv == bv {
                lv.clone()
            } else {
                match answer {
                    Some(ConflictChoice::KeepRemote) => rv.clone(),
                    Some(_) => lv.clone(),
                    None => self.fail(&format!("entity {e}: a conflict is not in the plan")),
                }
            };
            if conflict {
                self.c.conflicts += 1;
            }
            if want.is_none() && lv.is_some() {
                self.c.deletes += 1;
            }
            if lt[e] != want || rt[e] != want {
                self.fail(&format!(
                    "entity {e}: local {lv:?}, file {rv:?}, baseline {bv:?} merged to local {:?} / file {:?}, expected {want:?}",
                    lt[e], rt[e]
                ));
            }
            // Passwords.
            let (ps, prs) = (&pre_secs[e], &run.rsecs[e]);
            if !run.inc {
                if want.is_some()
                    && lv.is_some()
                    && (&ls[e] != ps || (rv.is_some() && &rsx[e] != prs))
                {
                    self.fail(&format!(
                        "entity {e}: a run without passwords changed a password: local {ps:?} -> {:?}, file {prs:?} -> {:?}",
                        ls[e], rsx[e]
                    ));
                }
            } else if want.is_some() {
                let asked = !run.plan.conflicts.is_empty()
                    && run.plan.conflicts.iter().any(|c| c.id == self.ids[e]);
                for v in [ps, prs].into_iter().flatten() {
                    let kept = ls[e].as_ref() == Some(v) || rsx[e].as_ref() == Some(v);
                    let known = self.devs[d].known[e].as_ref() == Some(v);
                    if !kept && !known {
                        if asked {
                            self.c.secret_asks += 1;
                        } else {
                            self.c.secret_silent += 1;
                            if self.secrets_hold {
                                self.fail(&format!(
                                    "entity {e}: password {v:?} dropped with no question (local {ps:?}, file {prs:?}, known {:?}, now local {:?} / file {:?})",
                                    self.devs[d].known[e], ls[e], rsx[e]
                                ));
                            }
                        }
                    }
                }
            }
        }
        let dev = &mut self.devs[d];
        dev.base = lt;
        if run.inc {
            dev.known = ls;
        }
    }

    fn step(&mut self, rng: &mut Rng, secrets: bool) {
        let d = rng.below(2);
        let e = rng.below(ENTS);
        match rng.below(10) {
            0..=2 if self.title(d, e).is_some() => {
                let t = self.fresh();
                let mut b = match self.devs[d].store.get_bookmark(&self.ids[e]) {
                    Ok(b) => b,
                    Err(_) => return,
                };
                b.title = t.clone();
                self.devs[d].store.update_bookmark(&b).ok();
                self.log.push(format!("edit d{d} e{e} = {t}"));
            }
            3 if self.title(d, e).is_some() && rng.below(2) == 0 => {
                self.devs[d].store.delete_bookmark(&self.ids[e]).ok();
                self.log.push(format!("delete d{d} e{e}"));
            }
            4 if secrets => {
                if let Ok(b) = self.devs[d].store.get_bookmark(&self.ids[e]) {
                    let t = self.fresh();
                    let dev = &self.devs[d];
                    if dev
                        .store
                        .save_secret(
                            &dev.vault,
                            &SecretKey::password(&b.id),
                            &t.as_str().into(),
                            None,
                        )
                        .is_ok()
                    {
                        self.log.push(format!("secret d{d} e{e} = {t}"));
                    }
                }
            }
            5 if secrets => {
                self.devs[d].inc = !self.devs[d].inc;
                self.log
                    .push(format!("include d{d} = {}", self.devs[d].inc));
            }
            6 | 7 if self.devs[d].slots[0].is_none() => {
                let inc = self.devs[d].inc;
                let run = self.make_run(d, inc, rng, None);
                self.log.push(format!(
                    "plan manual d{d} inc={inc} conflicts={}",
                    run.plan.conflicts.len()
                ));
                self.devs[d].slots[0] = Some(run);
            }
            8 if self.devs[d].slots[1].is_none() => {
                let run = self.make_run(d, false, rng, Some(true));
                if !run.plan.conflicts.is_empty() {
                    self.c.auto_conflicts += 1;
                    self.log
                        .push(format!("auto d{d}: conflict, nothing applied"));
                } else if run.plan.has_changes() {
                    self.log.push(format!("auto d{d} planned"));
                    self.devs[d].slots[1] = Some(run);
                }
            }
            _ => {
                let k = rng.below(2);
                if let Some(run) = self.devs[d].slots[k].take() {
                    self.log.push(format!(
                        "apply {} d{d}",
                        if k == 0 { "manual" } else { "auto" }
                    ));
                    self.apply(d, run);
                }
            }
        }
    }

    /// No edits left: d0 keeps its side, d1 takes the file's, then each syncs again (a password a pulled bookmark left behind is pushed by the next run).
    fn settle(&mut self, inc: bool) {
        let mut rng = Rng::new(self.seq);
        for (d, keep_local) in [(0, true), (1, false), (0, true), (1, false), (0, true)] {
            self.devs[d].slots = [None, None];
            let run = self.make_run(d, inc, &mut rng, Some(keep_local));
            self.log.push(format!("settle d{d}"));
            self.apply(d, run);
        }
        let Some((rt, rsx, _, _)) = self.remote() else {
            self.fail("no file after settling")
        };
        for d in 0..2 {
            if self.titles(d) != rt {
                self.fail(&format!(
                    "titles of d{d} {:?} differ from the file {rt:?}",
                    self.titles(d)
                ));
            }
        }
        if inc {
            for d in 0..2 {
                if self.secs(d) != rsx {
                    let who = self.secs(d);
                    self.fail(&format!(
                        "passwords of d{d} {who:?} differ from the file {rsx:?}"
                    ));
                }
            }
        }
    }
}

fn run_case(seq: u64, secrets: bool, secrets_hold: bool) -> Counts {
    let mut m = run_setup();
    m.seq = seq;
    m.secrets_hold = secrets_hold;
    m.c = Counts::default();
    if m.titles(1).iter().any(Option::is_none) {
        m.fail("the second device did not pull both bookmarks");
    }
    let mut rng = Rng::new(seq);
    for _ in 0..STEPS {
        m.step(&mut rng, secrets);
    }
    m.settle(secrets);
    m.c
}

fn cases() -> (Option<u64>, u64) {
    let only = std::env::var("NEKOTERM_SYNC_MODEL_SEED")
        .ok()
        .and_then(|s| s.parse().ok());
    let n = std::env::var("NEKOTERM_SYNC_MODEL_CASES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(24);
    (only, n)
}

fn run_all(secrets: bool, secrets_hold: bool) -> Counts {
    let (only, n) = cases();
    let mut total = Counts::default();
    let seqs: Vec<u64> = match only {
        Some(s) => vec![s],
        None => (1..=n).collect(),
    };
    for s in seqs {
        let c = run_case(s, secrets, secrets_hold);
        total.applied += c.applied;
        total.stale_remote += c.stale_remote;
        total.stale_local += c.stale_local;
        total.conflicts += c.conflicts;
        total.auto_conflicts += c.auto_conflicts;
        total.deletes += c.deletes;
        total.inc_applied += c.inc_applied;
        total.secret_asks += c.secret_asks;
        total.secret_silent += c.secret_silent;
    }
    total
}

#[test]
fn model_of_entities_follows_the_three_way_rule() {
    let t = run_all(false, false);
    if cases().0.is_none() {
        assert!(t.applied > 20, "applied {}", t.applied);
        assert!(t.stale_remote > 0, "no plan went stale on the file");
        assert!(t.stale_local > 0, "no plan went stale on the store");
        assert!(t.conflicts > 0, "no conflict was applied");
        assert!(t.auto_conflicts > 0, "no automatic run met a conflict");
        assert!(t.deletes > 0, "no delete was applied");
    }
}

#[test]
fn model_of_passwords_keeps_the_rest_of_the_rules() {
    // Everything but the silent drop (below): a run without passwords leaves them alone, an
    // include run converges.
    let t = run_all(true, false);
    if cases().0.is_none() {
        assert!(t.inc_applied > 10, "include runs applied {}", t.inc_applied);
    }
}

#[test]
fn model_of_passwords_never_drops_one_silently() {
    run_all(true, true);
}

fn file_password(m: &Model, id: &str) -> Option<String> {
    let (bytes, _) = read_sync_file_bounded(&m.file).ok()?;
    let doc = open_envelope(&parse_envelope(&bytes).ok()?, PASS).ok()?;
    let items = decrypt_secrets(doc.secrets.as_ref()?, PASS).ok()?;
    items
        .iter()
        .find(|(k, _, _)| k.owner == id)
        .map(|(_, v, _)| v.expose().to_string())
}

/// Two devices that both hold `pw-1` for one bookmark, synced with passwords.
fn synced_pair() -> Model {
    let mut m = run_setup();
    let id = m.ids[0].clone();
    for d in 0..2 {
        let dev = &m.devs[d];
        dev.store
            .save_secret(&dev.vault, &SecretKey::password(&id), &"pw-1".into(), None)
            .expect("save");
    }
    let mut rng = Rng::new(1);
    for d in [0, 1, 0] {
        let run = m.make_run(d, true, &mut rng, Some(true));
        m.apply(d, run);
    }
    assert_eq!(file_password(&m, &id).as_deref(), Some("pw-1"));
    m
}

fn run_setup() -> Model {
    let tmp = tempfile::tempdir().expect("temp dir");
    let file = tmp.path().join("folder/model.nekosync");
    let mut devs = Vec::new();
    for i in 0..2 {
        let store = open_test_store();
        let vault = init_vault(&store);
        devs.push(Dev {
            store,
            vault,
            dir: tmp.path().join(format!("state-{i}")),
            inc: false,
            base: vec![None; ENTS],
            known: vec![None; ENTS],
            slots: [None, None],
        });
    }
    let mut ids = Vec::new();
    for e in 0..ENTS {
        let b = devs[0]
            .store
            .create_bookmark(Bookmark::ssh(format!("t{}", e + 1), "h.example", "u"))
            .expect("create bookmark");
        ids.push(b.id);
    }
    let mut m = Model {
        seq: 0,
        file,
        ids,
        devs,
        tok: ENTS as u64,
        log: Vec::new(),
        secrets_hold: false,
        c: Counts::default(),
        _tmp: tmp,
    };
    let mut rng = Rng::new(0);
    for d in 0..2 {
        let run = m.make_run(d, false, &mut rng, Some(true));
        m.apply(d, run);
    }
    m
}

#[test]
fn a_pulled_title_does_not_replace_a_password_rotated_here() {
    let mut m = synced_pair();
    let id = m.ids[0].clone();
    let mut rng = Rng::new(2);
    // Device 0 renames the bookmark; device 1 rotates the password.
    let mut b = m.devs[0].store.get_bookmark(&id).expect("get");
    b.title = "renamed".into();
    m.devs[0].store.update_bookmark(&b).expect("update");
    let run = m.make_run(0, true, &mut rng, Some(true));
    m.apply(0, run);
    let dev = &m.devs[1];
    dev.store
        .save_secret(&dev.vault, &SecretKey::password(&id), &"pw-b".into(), None)
        .expect("save");
    let run = m.make_run(1, true, &mut rng, Some(true));
    let asked = !run.plan.conflicts.is_empty();
    m.apply(1, run);
    assert!(
        asked || m.secret(1, 0).as_deref() == Some("pw-b"),
        "the rotated password was replaced by {:?} and the plan asked nothing",
        m.secret(1, 0)
    );
}

#[test]
fn a_first_include_sync_does_not_overwrite_the_files_password() {
    let mut m = synced_pair();
    let id = m.ids[0].clone();
    let mut rng = Rng::new(3);
    // Device 0 rotates and pushes. Device 1 syncs without passwords (baseline = file's
    // revision), types its own, then turns passwords on.
    let dev = &m.devs[0];
    dev.store
        .save_secret(&dev.vault, &SecretKey::password(&id), &"pw-a".into(), None)
        .expect("save");
    let run = m.make_run(0, true, &mut rng, Some(true));
    m.apply(0, run);
    let run = m.make_run(1, false, &mut rng, Some(true));
    m.apply(1, run);
    let dev = &m.devs[1];
    dev.store
        .save_secret(&dev.vault, &SecretKey::password(&id), &"pw-b".into(), None)
        .expect("save");
    let run = m.make_run(1, true, &mut rng, Some(true));
    let asked = !run.plan.conflicts.is_empty();
    m.apply(1, run);
    assert!(
        asked || file_password(&m, &id).as_deref() == Some("pw-a"),
        "the file's password became {:?} and the plan asked nothing",
        file_password(&m, &id)
    );
}

fn rotate(m: &Model, d: usize, id: &str, pw: &str) {
    let dev = &m.devs[d];
    dev.store
        .save_secret(&dev.vault, &SecretKey::password(id), &pw.into(), None)
        .expect("save");
}

#[test]
fn a_slot_is_judged_against_the_last_synced_value() {
    use SlotDecision::*;
    assert_eq!(decide_slot(Some("a"), "x", "x"), Same);
    assert_eq!(decide_slot(None, "x", "x"), Same);
    // No baseline and a difference: ask.
    assert_eq!(decide_slot(None, "x", "y"), Conflict);
    // Only the file changed / only this computer changed.
    assert_eq!(decide_slot(Some("x"), "x", "y"), Pull);
    assert_eq!(decide_slot(Some("y"), "x", "y"), Push);
    // Both changed.
    assert_eq!(decide_slot(Some("a"), "x", "y"), Conflict);
}

#[test]
fn only_the_file_changing_a_password_pulls_it() {
    let mut m = synced_pair();
    let id = m.ids[0].clone();
    let mut rng = Rng::new(4);
    rotate(&m, 0, &id, "pw-a");
    let run = m.make_run(0, true, &mut rng, Some(true));
    m.apply(0, run);
    let run = m.make_run(1, true, &mut rng, Some(true));
    assert!(run.plan.conflicts.is_empty());
    assert_eq!(run.plan.secrets_pull_count(), 1);
    m.apply(1, run);
    assert_eq!(m.secret(1, 0).as_deref(), Some("pw-a"));
    assert_eq!(file_password(&m, &id).as_deref(), Some("pw-a"));
}

#[test]
fn only_this_computer_changing_a_password_pushes_it() {
    let mut m = synced_pair();
    let id = m.ids[0].clone();
    let mut rng = Rng::new(5);
    rotate(&m, 1, &id, "pw-b");
    let run = m.make_run(1, true, &mut rng, Some(true));
    assert!(run.plan.conflicts.is_empty());
    assert_eq!(run.plan.secrets_push_count(), 1);
    m.apply(1, run);
    assert_eq!(file_password(&m, &id).as_deref(), Some("pw-b"));
}

#[test]
fn a_password_changed_on_both_sides_is_asked_and_the_answer_decides() {
    for keep_local in [true, false] {
        let mut m = synced_pair();
        let id = m.ids[0].clone();
        let mut rng = Rng::new(6);
        rotate(&m, 0, &id, "pw-a");
        let run = m.make_run(0, true, &mut rng, Some(true));
        m.apply(0, run);
        rotate(&m, 1, &id, "pw-b");
        let run = m.make_run(1, true, &mut rng, Some(keep_local));
        assert_eq!(run.plan.conflicts.len(), 1);
        m.apply(1, run);
        let want = if keep_local { "pw-b" } else { "pw-a" };
        assert_eq!(file_password(&m, &id).as_deref(), Some(want));
        assert_eq!(m.secret(1, 0).as_deref(), Some(want));
    }
}

#[test]
fn a_password_conflict_beside_a_title_change_keeps_the_title_merge() {
    // Device 0 renames and rotates; device 1 rotates too. The question is about the password
    // only: the rename is pulled whatever the answer, and "keep both" is not offered.
    for keep_local in [true, false] {
        let mut m = synced_pair();
        let id = m.ids[0].clone();
        let mut rng = Rng::new(7);
        let mut b = m.devs[0].store.get_bookmark(&id).expect("get");
        b.title = "renamed".into();
        m.devs[0].store.update_bookmark(&b).expect("update");
        rotate(&m, 0, &id, "pw-a");
        let run = m.make_run(0, true, &mut rng, Some(true));
        m.apply(0, run);
        rotate(&m, 1, &id, "pw-b");
        let run = m.make_run(1, true, &mut rng, Some(keep_local));
        assert_eq!(run.plan.conflicts.len(), 1);
        assert!(run.plan.conflicts[0].secret_only);
        assert!(!run.plan.conflicts[0].supports_keep_both());
        m.apply(1, run);
        assert_eq!(m.title(1, 0).as_deref(), Some("renamed"));
        let want = if keep_local { "pw-b" } else { "pw-a" };
        assert_eq!(m.secret(1, 0).as_deref(), Some(want));
        assert_eq!(file_password(&m, &id).as_deref(), Some(want));
    }
}

#[test]
fn a_run_without_passwords_leaves_the_password_baselines() {
    let mut m = synced_pair();
    let id = m.ids[0].clone();
    let mut rng = Rng::new(8);
    let before = load_sync_state(&m.devs[1].dir)
        .expect("load")
        .expect("state")
        .password_baseline;
    assert!(before.get(&SecretKey::password(&id)).is_some());
    rotate(&m, 0, &id, "pw-a");
    let run = m.make_run(0, true, &mut rng, Some(true));
    m.apply(0, run);
    rotate(&m, 1, &id, "pw-b");
    let run = m.make_run(1, false, &mut rng, Some(true));
    m.apply(1, run);
    let after = load_sync_state(&m.devs[1].dir)
        .expect("load")
        .expect("state")
        .password_baseline;
    assert_eq!(before, after);
}

#[test]
fn a_state_file_from_before_the_field_loads_and_holds_no_password() {
    let m = synced_pair();
    let dir = &m.devs[1].dir;
    let text = std::fs::read_to_string(dir.join(SYNC_STATE_FILE)).expect("read");
    assert!(!text.contains("pw-1"), "a password is in the state file");
    let mut v: Value = serde_json::from_str(&text).expect("json");
    assert!(v
        .as_object_mut()
        .expect("object")
        .remove("password_baseline")
        .is_some());
    std::fs::write(dir.join(SYNC_STATE_FILE), v.to_string()).expect("write");
    let st = load_sync_state(dir).expect("load").expect("state");
    assert_eq!(st.password_baseline, PasswordBaseline::default());
    assert!(!format!("{st:?}").contains("pw-1"));
}

fn file_slot(m: &Model, key: &SecretKey) -> Option<String> {
    let (bytes, _) = read_sync_file_bounded(&m.file).ok()?;
    let doc = open_envelope(&parse_envelope(&bytes).ok()?, PASS).ok()?;
    let items = decrypt_secrets(doc.secrets.as_ref()?, PASS).ok()?;
    items
        .iter()
        .find(|(k, _, _)| k == key)
        .map(|(_, v, _)| v.expose().to_string())
}

fn set_slot(m: &Model, d: usize, key: &SecretKey, pw: &str) {
    let dev = &m.devs[d];
    dev.store
        .save_secret(&dev.vault, key, &pw.into(), None)
        .expect("save");
}

fn local_slot(m: &Model, d: usize, id: &str, key: &SecretKey) -> Option<String> {
    let dev = &m.devs[d];
    let b = dev.store.get_bookmark(id).ok()?;
    match dev.store.read_secret(&dev.vault, key, Some(&b)) {
        Ok(SecretRead::Value(v)) => Some(v.expose().to_string()),
        _ => None,
    }
}

#[test]
fn the_state_file_holds_no_key_and_the_hashes_follow_the_binding_key() {
    let m = synced_pair();
    let id = m.ids[0].clone();
    let slot = SecretKey::password(&id);
    let mut macs = Vec::new();
    for d in 0..2 {
        let dev = &m.devs[d];
        let text = std::fs::read_to_string(dev.dir.join(SYNC_STATE_FILE)).expect("read");
        let v: Value = serde_json::from_str(&text).expect("json");
        let pb = v["password_baseline"].as_object().expect("object");
        assert_eq!(pb.keys().collect::<Vec<_>>(), ["hashes"]);
        let key = crate::binding::binding_key(&dev.store, &dev.vault, false)
            .expect("key")
            .expect("some");
        let hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
        assert!(!text.contains(&hex), "the binding key is in the state file");
        let st = load_sync_state(&dev.dir).expect("load").expect("state");
        macs.push(st.password_baseline.get(&slot).expect("mac").to_string());
    }
    // The same password, another binding key: another hash.
    assert_ne!(macs[0], macs[1]);
}

#[test]
fn a_lost_or_replaced_key_asks_and_never_overwrites() {
    let mut m = synced_pair();
    let id = m.ids[0].clone();
    let mut rng = Rng::new(9);
    rotate(&m, 0, &id, "pw-a");
    let run = m.make_run(0, true, &mut rng, Some(true));
    m.apply(0, run);
    // The recorded hashes no longer match what the key makes now.
    let dir = m.devs[1].dir.clone();
    let mut st = load_sync_state(&dir).expect("load").expect("state");
    for v in st.password_baseline.hashes.values_mut() {
        *v = "0".repeat(64);
    }
    save_sync_state(&dir, &st).expect("save");
    let run = m.make_run(1, true, &mut rng, Some(true));
    assert_eq!(run.plan.conflicts.len(), 1);
    m.apply(1, run);
    assert_eq!(file_password(&m, &id).as_deref(), Some("pw-1"));
}

#[test]
fn a_state_file_with_an_old_key_field_loads_and_drops_it_at_the_next_save() {
    let mut m = synced_pair();
    let dir = m.devs[1].dir.clone();
    let text = std::fs::read_to_string(dir.join(SYNC_STATE_FILE)).expect("read");
    let mut v: Value = serde_json::from_str(&text).expect("json");
    v["password_baseline"]["key"] = Value::String("ab".repeat(32));
    std::fs::write(dir.join(SYNC_STATE_FILE), v.to_string()).expect("write");
    assert!(load_sync_state(&dir).expect("load").is_some());
    let mut rng = Rng::new(10);
    let run = m.make_run(1, true, &mut rng, Some(true));
    m.apply(1, run);
    let text = std::fs::read_to_string(dir.join(SYNC_STATE_FILE)).expect("read");
    assert!(!text.contains(&"ab".repeat(32)));
    let v: Value = serde_json::from_str(&text).expect("json");
    assert!(v["password_baseline"].get("key").is_none());
}

#[test]
fn a_pulled_destination_change_asks_when_a_password_was_changed_here() {
    let mut m = synced_pair();
    let id = m.ids[0].clone();
    let mut rng = Rng::new(11);
    let mut b = m.devs[0].store.get_bookmark(&id).expect("get");
    if let Session::Ssh(s) = &mut b.session {
        s.host = "h2.example".into();
    }
    m.devs[0].store.update_bookmark(&b).expect("update");
    let run = m.make_run(0, true, &mut rng, Some(true));
    m.apply(0, run);
    rotate(&m, 1, &id, "pw-b");
    let run = m.make_run(1, true, &mut rng, Some(true));
    // One question for the whole bookmark; keeping this side keeps the password.
    assert_eq!(run.plan.conflicts.len(), 1);
    assert!(!run.plan.conflicts[0].secret_only);
    m.apply(1, run);
    assert_eq!(m.secret(1, 0).as_deref(), Some("pw-b"));
}

#[test]
fn a_bookmark_with_a_pushed_slot_and_a_conflicting_slot_keeps_both_answers() {
    let mut m = synced_pair();
    let id = m.ids[0].clone();
    let pass = SecretKey::passphrase(&id);
    let pw = SecretKey::password(&id);
    let mut rng = Rng::new(12);
    for d in 0..2 {
        set_slot(&m, d, &pass, "pp-1");
    }
    for d in [0, 1, 0] {
        let run = m.make_run(d, true, &mut rng, Some(true));
        m.apply(d, run);
    }
    assert_eq!(file_slot(&m, &pass).as_deref(), Some("pp-1"));
    // The file's passphrase changes; here the password changes (a push) and the passphrase
    // changes too (a conflict).
    set_slot(&m, 0, &pass, "pp-a");
    let run = m.make_run(0, true, &mut rng, Some(true));
    m.apply(0, run);
    set_slot(&m, 1, &pw, "pw-b");
    set_slot(&m, 1, &pass, "pp-b");
    let run = m.make_run(1, true, &mut rng, Some(false));
    assert_eq!(run.plan.conflicts.len(), 1);
    assert_eq!(run.plan.secrets_push_count(), 1);
    m.apply(1, run);
    assert_eq!(local_slot(&m, 1, &id, &pw).as_deref(), Some("pw-b"));
    assert_eq!(local_slot(&m, 1, &id, &pass).as_deref(), Some("pp-a"));
    assert_eq!(file_slot(&m, &pw).as_deref(), Some("pw-b"));
    assert_eq!(file_slot(&m, &pass).as_deref(), Some("pp-a"));
}

#[test]
fn a_slot_the_file_holds_for_another_destination_is_replaced_with_a_warning() {
    {
        let mut m = synced_pair();
        let id = m.ids[0].clone();
        let mut rng = Rng::new(13);
        // The destination changes through runs without passwords: the file keeps the password
        // it holds, bound to the old destination.
        let mut b = m.devs[0].store.get_bookmark(&id).expect("get");
        if let Session::Ssh(s) = &mut b.session {
            s.host = "h3.example".into();
        }
        m.devs[0].store.update_bookmark(&b).expect("update");
        for d in [0, 1] {
            let plan = prepare_sync(&m.devs[d].store, &m.opts(d, false)).expect("prepare");
            apply_sync(&m.devs[d].store, &plan, PASS, None, None).expect("apply");
        }
        rotate(&m, 1, &id, "pw-n");
        // Taking the file's password could never work (it is bound to the old destination), so
        // there is no question: this computer's replaces it, with a warning, and it stays.
        let run = m.make_run(1, true, &mut rng, Some(true));
        assert!(run.plan.conflicts.is_empty());
        assert!(run
            .plan
            .risk_warnings
            .iter()
            .any(|w| w.contains("another destination")));
        m.apply(1, run);
        let run = m.make_run(1, true, &mut rng, Some(true));
        assert!(run.plan.conflicts.is_empty());
        assert!(run.plan.risk_warnings.is_empty());
        m.apply(1, run);
        assert_eq!(file_password(&m, &id).as_deref(), Some("pw-n"));
        assert_eq!(m.secret(1, 0).as_deref(), Some("pw-n"));
    }
}

#[test]
fn a_pulled_destination_change_is_silent_when_the_password_here_is_unchanged() {
    let mut m = synced_pair();
    let id = m.ids[0].clone();
    let mut rng = Rng::new(14);
    let mut b = m.devs[0].store.get_bookmark(&id).expect("get");
    if let Session::Ssh(s) = &mut b.session {
        s.host = "h2.example".into();
    }
    m.devs[0].store.update_bookmark(&b).expect("update");
    let run = m.make_run(0, true, &mut rng, Some(true));
    m.apply(0, run);
    // Device 1 still holds the password of the last sync: the pull is not a question.
    let run = m.make_run(1, true, &mut rng, Some(true));
    assert!(run.plan.conflicts.is_empty());
    m.apply(1, run);
    assert!(matches!(
        m.devs[1].store.get_bookmark(&id).map(|b| b.session),
        Ok(Session::Ssh(s)) if s.host == "h2.example"
    ));
}

#[test]
fn a_legacy_key_in_the_state_file_is_removed_when_it_loads() {
    let m = synced_pair();
    let dir = m.devs[1].dir.clone();
    let text = std::fs::read_to_string(dir.join(SYNC_STATE_FILE)).expect("read");
    let mut v: Value = serde_json::from_str(&text).expect("json");
    v["password_baseline"]["key"] = Value::String("ab".repeat(32));
    std::fs::write(dir.join(SYNC_STATE_FILE), v.to_string()).expect("write");
    let st = load_sync_state(&dir).expect("load").expect("state");
    assert_eq!(st.password_baseline, PasswordBaseline::default());
    let text = std::fs::read_to_string(dir.join(SYNC_STATE_FILE)).expect("read");
    assert!(
        !text.contains(&"ab".repeat(32)),
        "the old key is still on disk"
    );
    assert!(load_sync_state(&dir).expect("load").is_some());
}
