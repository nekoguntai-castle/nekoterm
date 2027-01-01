//! Randomized model-based test of the quit and update-restart sequence.
//!
//! No TLA+ spec: the sequence is short and the interesting part is what it reads, so the model is
//! plain Rust (see `specs/README.md`, "Quit and restore order"). It drives the real
//! `crate::quit::start` (the glue `window_hub::quit_now_all` runs), the real snapshot builders
//! (`session_restore::{capture_window, plan_save, parse_counted}`, `update::restore::{record_for,
//! Snapshot, parse, decide}`) and the real question (`window_hub::quit_question`) against a small
//! world of windows, tabs, panes and tmux gateways. A recording `Effects` stands in for the
//! windows: its teardown detaches the gateways, so a snapshot taken after it would show their
//! tmux panes as plain shells (audit 3 T1).
//!
//! Random events around the sequence: a tab closes, a tmux gateway detaches, an SSH link drops, a
//! window closes (the last one is a quit request), a second quit request, an update install
//! request, the user cancels the question, the install refused at the commit.
//!
//! Invariants, checked after every event and at the end:
//! * order: the log is a prefix of commit, snapshot, teardown, each at most once, teardown never
//!   before the snapshot;
//! * a cancelled or refused quit changes nothing: no file written, no window touched, step Running;
//! * a second quit or install request after the start runs nothing;
//! * the session file holds exactly the tabs the reference says, as the snapshot step saw them;
//! * every tab is restored, or counted as left out when the file is read, or kept out by design
//!   (Private, Files, What's new and attached tmux panes); never dropped without a word.
//!
//! Not covered: the gpui side (`AppQuit` in `window_hub.rs`, which only calls the functions
//! above), files on disk, the installer, the waits for SFTP shutdown.
//!
//! Replay one sequence with `NEKOTERM_QUIT_MODEL_SEED=<n>`; change the number of sequences with
//! `NEKOTERM_QUIT_MODEL_CASES=<n>` (default 400).

use crate::quit::{Effects, Quit, QuitStep, SnapshotTaken, Start, start};
use crate::session_restore::{
    self as sr, LiveTab, MAX_TABS, MAX_WINDOWS, RestoredNode, RestoredPaneKind, SaveAction,
    SessionLeafSource, SessionWindow,
};
use crate::ui::panes::{Axis, Layout, PaneId};
use crate::update::restore::{self, LivePane, TabRecord, record_for};
use crate::window_hub::quit_question;

const OPS_PER_SEQUENCE: usize = 60;
const RUNNING: &str = "9.9.9";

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

    fn chance(&mut self, one_in: usize) -> bool {
        self.below(one_in) == 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Local,
    Bookmark(u8),
    /// An SSH session; its link may drop. It is restored as a bookmark either way.
    Ssh(u8),
    Quick(u8),
    Private,
    Files,
    WhatsNew,
    /// A pane of a tmux window of gateway `gw`: left to tmux while the gateway is attached, a
    /// plain shell once it is gone.
    Tmux(usize),
}

#[derive(Clone, Debug)]
struct Pane {
    id: PaneId,
    kind: Kind,
    link_up: bool,
}

#[derive(Clone, Debug)]
struct Tab {
    panes: Vec<Pane>,
}

#[derive(Clone, Debug)]
struct Win {
    tabs: Vec<Tab>,
    closing: bool,
}

#[derive(Clone, Debug)]
struct World {
    wins: Vec<Win>,
    /// Gateway `i` is attached.
    gateways: Vec<bool>,
}

impl World {
    fn random(rng: &mut Rng) -> World {
        let big = rng.chance(6);
        let nwins = if big && rng.chance(2) {
            MAX_WINDOWS + 1 + rng.below(2)
        } else {
            1 + rng.below(3)
        };
        let mut wins = Vec::new();
        for _ in 0..nwins {
            let ntabs = if big && rng.chance(2) {
                MAX_TABS - 2 + rng.below(6)
            } else {
                rng.below(6)
            };
            let tabs = (0..ntabs)
                .map(|_| Tab {
                    panes: (0..1 + rng.below(3))
                        .map(|_| Pane {
                            id: PaneId::alloc(),
                            kind: match rng.below(10) {
                                0 | 1 => Kind::Local,
                                2 => Kind::Bookmark(rng.below(4) as u8),
                                3 | 4 => Kind::Ssh(rng.below(4) as u8),
                                5 => Kind::Quick(rng.below(4) as u8),
                                6 => Kind::Private,
                                7 => Kind::Files,
                                8 => Kind::WhatsNew,
                                _ => Kind::Tmux(rng.below(2)),
                            },
                            link_up: true,
                        })
                        .collect(),
                })
                .collect();
            wins.push(Win {
                tabs,
                closing: false,
            });
        }
        World {
            wins,
            gateways: vec![true; 2],
        }
    }

    fn attached(&self) -> usize {
        self.gateways.iter().filter(|g| **g).count()
    }

    fn live_sessions(&self) -> Vec<String> {
        self.wins
            .iter()
            .filter(|w| !w.closing)
            .flat_map(|w| &w.tabs)
            .flat_map(|t| &t.panes)
            .filter(|p| !matches!(p.kind, Kind::Private | Kind::Files | Kind::WhatsNew))
            .map(|p| format!("session {}", p.id.raw()))
            .collect()
    }

    fn layout(tab: &Tab) -> Layout {
        if tab.panes.len() == 1 {
            return Layout::Leaf(tab.panes[0].id);
        }
        let ratio = 1.0 / tab.panes.len() as f32;
        Layout::Split {
            axis: Axis::Horizontal,
            children: tab
                .panes
                .iter()
                .map(|p| (Layout::Leaf(p.id), ratio))
                .collect(),
        }
    }

    fn source(&self, id: PaneId) -> SessionLeafSource {
        let Some(p) = self
            .wins
            .iter()
            .flat_map(|w| &w.tabs)
            .flat_map(|t| &t.panes)
            .find(|p| p.id == id)
        else {
            return SessionLeafSource::WhatsNew;
        };
        match p.kind {
            Kind::Local => SessionLeafSource::Local { cwd: None },
            Kind::Bookmark(n) | Kind::Ssh(n) => SessionLeafSource::Bookmark {
                id: format!("bm{n}"),
                label: format!("host {n}"),
            },
            Kind::Quick(n) => SessionLeafSource::Quick {
                text: format!("quick{n}.example.test"),
                label: format!("quick {n}"),
            },
            Kind::Private => SessionLeafSource::Private,
            Kind::Files => SessionLeafSource::Files,
            Kind::WhatsNew => SessionLeafSource::WhatsNew,
            // The real window asks `is_tmux_pane` (a gateway is attached) first. With the
            // gateway gone the pane is an ordinary shell.
            Kind::Tmux(gw) if self.gateways[gw] => SessionLeafSource::WhatsNew,
            Kind::Tmux(_) => SessionLeafSource::Local { cwd: None },
        }
    }

    /// What `Root::session_window` makes of each open window, in window order.
    fn session_windows(&self) -> Vec<SessionWindow> {
        self.wins
            .iter()
            .filter(|w| !w.closing)
            .map(|w| {
                sr::capture_window(
                    w.tabs.iter().enumerate().map(|(i, t)| LiveTab {
                        layout: Some(Self::layout(t)),
                        title: "tab",
                        name: None,
                        docked_names: Vec::new(),
                        pinned: false,
                        group: None,
                        shown: i == 0,
                    }),
                    &|id| self.source(id),
                )
            })
            .collect()
    }

    /// What `Root::restore_records` makes of every window (the update restart's tabs).
    fn restart_records(&self) -> Vec<TabRecord> {
        let mut out = Vec::new();
        for p in self
            .wins
            .iter()
            .filter(|w| !w.closing)
            .flat_map(|w| &w.tabs)
            .flat_map(|t| &t.panes)
        {
            let mut lp = LivePane {
                label: "x",
                ..LivePane::default()
            };
            let bm = format!("bm{}", n_of(p.kind));
            let quick = format!("quick{}.example.test", n_of(p.kind));
            match p.kind {
                Kind::Tmux(gw) if self.gateways[gw] => continue,
                Kind::Local | Kind::Tmux(_) => lp.plain_local = true,
                Kind::Bookmark(_) | Kind::Ssh(_) => lp.bookmark_id = Some(&bm),
                Kind::Quick(_) => lp.quick_text = Some(&quick),
                Kind::Private => lp.private = true,
                Kind::Files => lp.files = true,
                Kind::WhatsNew => continue,
            }
            out.extend(record_for(&lp));
        }
        out
    }

    /// The reference: the restorable leaves of each tab of the open windows, and how many tabs
    /// hold none (kept out by design: nothing in them is ever written).
    fn expected_session(&self) -> (Vec<Vec<Vec<String>>>, usize) {
        let mut windows = Vec::new();
        let mut by_design = 0;
        for w in self.wins.iter().filter(|w| !w.closing) {
            let mut tabs = Vec::new();
            for t in &w.tabs {
                let leaves: Vec<String> = t
                    .panes
                    .iter()
                    .filter_map(|p| match p.kind {
                        Kind::Local => Some("local".to_string()),
                        Kind::Bookmark(n) | Kind::Ssh(n) => Some(format!("bm{n}")),
                        Kind::Quick(n) => Some(format!("quick{n}")),
                        Kind::Tmux(gw) if !self.gateways[gw] => Some("local".to_string()),
                        _ => None,
                    })
                    .collect();
                if leaves.is_empty() {
                    by_design += 1;
                } else {
                    tabs.push(leaves);
                }
            }
            windows.push(tabs);
        }
        (windows, by_design)
    }
}

fn n_of(k: Kind) -> u8 {
    match k {
        Kind::Bookmark(n) | Kind::Ssh(n) | Kind::Quick(n) => n,
        _ => 0,
    }
}

fn leaves_of(node: &RestoredNode, out: &mut Vec<String>) {
    match node {
        RestoredNode::Leaf(RestoredPaneKind::Local { .. }) => out.push("local".into()),
        RestoredNode::Leaf(RestoredPaneKind::Bookmark { id, .. }) => out.push(id.clone()),
        RestoredNode::Leaf(RestoredPaneKind::Quick { text, .. }) => {
            let n = text
                .trim_start_matches("quick")
                .chars()
                .next()
                .unwrap_or('?');
            out.push(format!("quick{n}"));
        }
        RestoredNode::Leaf(other) => out.push(format!("{other:?}")),
        RestoredNode::Split { children, .. } => {
            for c in children {
                leaves_of(&c.node, out);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Commit,
    Snapshot,
    Teardown,
}

/// The recording stand-in for the windows.
struct Sim {
    world: World,
    mode_last: bool,
    refuse_install: bool,
    /// The quit being run is an update install.
    installing: bool,
    log: Vec<Step>,
    /// The saved session file: None when absent.
    session_file: Option<Vec<u8>>,
    session_writes: usize,
    /// The world as the snapshot step saw it.
    seen_at_snapshot: Option<World>,
}

impl Effects for Sim {
    type Snap = Option<Vec<TabRecord>>;
    type Waits = ();

    fn commit_install(&mut self) -> Result<(), String> {
        self.log.push(Step::Commit);
        if self.refuse_install {
            Err("The update file is gone.".into())
        } else {
            Ok(())
        }
    }

    fn snapshot(&mut self) -> Self::Snap {
        self.log.push(Step::Snapshot);
        self.seen_at_snapshot = Some(self.world.clone());
        match sr::plan_save(self.mode_last, Some(self.world.session_windows()), true) {
            SaveAction::Write(snap) => {
                self.session_file = Some(snap.to_bytes());
                self.session_writes += 1;
            }
            SaveAction::Remove => {
                self.session_file = None;
                self.session_writes += 1;
            }
            SaveAction::Skip => {}
        }
        self.installing.then(|| self.world.restart_records())
    }

    fn teardown(&mut self, _proof: &SnapshotTaken<Self::Snap>) -> Self::Waits {
        self.log.push(Step::Teardown);
        self.world.gateways.fill(false);
        for w in &mut self.world.wins {
            w.closing = true;
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Ev {
    CloseTab,
    GatewayDetach,
    LinkDrop,
    CloseWindow,
    QuitRequest,
    InstallRequest,
    Cancel,
    Confirm,
}

struct Run {
    sim: Sim,
    quit: Quit,
    confirm_on_close: bool,
    /// The quit question is open (and whether it is for an install).
    dialog: Option<bool>,
    began: Option<(SnapshotTaken<Option<Vec<TabRecord>>>, bool)>,
    trace: Vec<String>,
}

impl Run {
    /// A quit request (the menu, the last window closing, an install request).
    fn request(&mut self, install: bool) -> Result<(), String> {
        if self.began.is_some() {
            // A request during a quit under way: nothing runs.
            let before = self.sim.log.clone();
            if !matches!(start(&self.quit, install, &mut self.sim), Start::Already) {
                return Err("a second request began a quit again".into());
            }
            if self.sim.log != before {
                return Err("a second request ran steps".into());
            }
            return Ok(());
        }
        if self.dialog.is_some() {
            return Ok(());
        }
        let world = &self.sim.world;
        let q = quit_question(
            install,
            self.confirm_on_close,
            &world.live_sessions(),
            world.attached(),
            &crate::root::UnfinishedTransfers::default(),
        );
        if q.is_some() {
            self.dialog = Some(install);
            self.trace.push("(question open)".into());
            Ok(())
        } else {
            self.confirm(install)
        }
    }

    fn confirm(&mut self, install: bool) -> Result<(), String> {
        let sim = &mut self.sim;
        sim.installing = install;
        let file_before = sim.session_file.clone();
        match start(&self.quit, install, sim) {
            Start::Already => Err("a first confirm found a quit under way".into()),
            Start::Refused(_) => {
                self.trace.push("(refused)".into());
                if !install || !sim.refuse_install {
                    return Err("refused without an install refusal".into());
                }
                if self.quit.step() != QuitStep::Running
                    || sim.log != [Step::Commit]
                    || sim.session_file != file_before
                    || sim.session_writes != 0
                    || sim.world.wins.iter().any(|w| w.closing)
                {
                    return Err(format!(
                        "a refused install changed something: {:?}",
                        sim.log
                    ));
                }
                Ok(())
            }
            Start::Began { taken, .. } => {
                self.trace.push("(began)".into());
                self.began = Some((taken, install));
                Ok(())
            }
        }
    }

    fn apply(&mut self, ev: Ev, rng: &mut Rng) -> Result<(), String> {
        let started = self.began.is_some();
        let world = &mut self.sim.world;
        match ev {
            Ev::CloseTab if !started => {
                let w = rng.below(world.wins.len().max(1));
                if let Some(win) = world.wins.get_mut(w)
                    && !win.tabs.is_empty()
                {
                    let t = rng.below(win.tabs.len());
                    win.tabs.remove(t);
                }
            }
            Ev::GatewayDetach if !started => {
                let g = rng.below(2);
                if world.gateways[g] {
                    world.gateways[g] = false;
                    // The real window closes the tmux tabs of a gateway that ends.
                    for w in &mut world.wins {
                        for t in &mut w.tabs {
                            t.panes.retain(|p| p.kind != Kind::Tmux(g));
                        }
                        w.tabs.retain(|t| !t.panes.is_empty());
                    }
                }
            }
            Ev::LinkDrop if !started => {
                for p in world
                    .wins
                    .iter_mut()
                    .flat_map(|w| &mut w.tabs)
                    .flat_map(|t| &mut t.panes)
                {
                    if matches!(p.kind, Kind::Ssh(_)) && rng.chance(3) {
                        p.link_up = false;
                    }
                }
            }
            Ev::CloseWindow if !started => {
                if world.wins.len() > 1 {
                    let w = rng.below(world.wins.len());
                    world.wins.remove(w);
                } else {
                    // The last window: a quit request.
                    return self.request(false);
                }
            }
            Ev::QuitRequest => return self.request(false),
            Ev::InstallRequest => {
                self.sim.refuse_install = rng.chance(4);
                return self.request(true);
            }
            Ev::Cancel if self.dialog.is_some() && !started => {
                self.dialog = None;
                if self.sim.log.iter().any(|s| *s != Step::Commit)
                    || self.quit.step() != QuitStep::Running
                {
                    return Err(format!(
                        "a cancelled question ran steps: {:?}",
                        self.sim.log
                    ));
                }
            }
            Ev::Confirm if self.dialog.is_some() && !started => {
                let install = self.dialog.take().unwrap_or(false);
                return self.confirm(install);
            }
            _ => {}
        }
        Ok(())
    }

    fn check_order(&self) -> Result<(), String> {
        let log = &self.sim.log;
        let at = |s: Step| log.iter().position(|x| *x == s);
        let last_commit = log.iter().rposition(|x| *x == Step::Commit);
        let count = |s: Step| log.iter().filter(|x| **x == s).count();
        // A refused commit may be asked again, so commits are not counted.
        if count(Step::Snapshot) > 1 || count(Step::Teardown) > 1 {
            return Err(format!("a step ran twice: {log:?}"));
        }
        match (at(Step::Snapshot), at(Step::Teardown)) {
            (None, Some(_)) => return Err(format!("teardown before the snapshot: {log:?}")),
            (Some(s), Some(t)) if t < s => {
                return Err(format!("teardown before the snapshot: {log:?}"));
            }
            _ => {}
        }
        if let (Some(c), Some(s)) = (last_commit, at(Step::Snapshot))
            && s < c
        {
            return Err(format!("commit after the snapshot: {log:?}"));
        }
        if self.began.is_some() != (self.quit.step() >= QuitStep::Teardown) {
            return Err(format!("quit step {:?}", self.quit.step()));
        }
        Ok(())
    }
}

/// One sequence; the error carries the trace.
fn run_sequence(index: u64) -> Result<(), String> {
    let mut rng = Rng::for_sequence(index);
    let world = World::random(&mut rng);
    let old_file = rng.chance(2).then(|| b"old".to_vec());
    let mut run = Run {
        sim: Sim {
            world,
            mode_last: !rng.chance(5),
            refuse_install: false,
            installing: false,
            log: Vec::new(),
            session_file: old_file.clone(),
            session_writes: 0,
            seen_at_snapshot: None,
        },
        quit: Quit::default(),
        confirm_on_close: rng.chance(2),
        dialog: None,
        began: None,
        trace: Vec::new(),
    };
    let result = drive(&mut run, &mut rng, &old_file);
    result.map_err(|e| format!("{e}\ntrace: {}", run.trace.join(" | ")))
}

fn drive(run: &mut Run, rng: &mut Rng, old_file: &Option<Vec<u8>>) -> Result<(), String> {
    for _ in 0..OPS_PER_SEQUENCE {
        let ev = match rng.below(14) {
            0 | 1 => Ev::CloseTab,
            2 => Ev::GatewayDetach,
            3 | 4 => Ev::LinkDrop,
            5 => Ev::CloseWindow,
            6..=8 => Ev::QuitRequest,
            9 => Ev::InstallRequest,
            10 | 11 => Ev::Cancel,
            _ => Ev::Confirm,
        };
        run.trace.push(format!("{ev:?}"));
        let log_before = run.sim.log.clone();
        let started = run.began.is_some();
        run.apply(ev, rng)?;
        run.check_order()?;
        if started && run.sim.log != log_before {
            return Err(format!(
                "a quit already under way ran more steps: {log_before:?} -> {:?}",
                run.sim.log
            ));
        }
        if run.began.is_none()
            && (run.sim.session_file != *old_file
                || run.sim.session_writes != 0
                || run.sim.world.wins.iter().any(|w| w.closing))
        {
            return Err("something was written or torn down with no quit begun".into());
        }
    }
    let Some((taken, install)) = run.began.take() else {
        // Never begun: nothing but a refused commit may have happened.
        if !run.sim.log.iter().all(|s| *s == Step::Commit) || run.quit.is_quitting() {
            return Err(format!("an unconfirmed quit ran steps: {:?}", run.sim.log));
        }
        return Ok(());
    };
    let restart = taken.exit(&run.quit);
    if run.quit.step() != QuitStep::Exit {
        return Err("exit did not reach the Exit step".into());
    }
    if restart.is_some() != install {
        return Err(format!(
            "restart tabs present = {} for install = {install}",
            restart.is_some()
        ));
    }
    check_files(&run.sim, restart)
}

fn check_files(sim: &Sim, restart: Option<Vec<TabRecord>>) -> Result<(), String> {
    let seen = sim
        .seen_at_snapshot
        .as_ref()
        .ok_or("no snapshot was taken")?;
    if sim.session_writes > 1 {
        return Err(format!(
            "the session file was handled {} times",
            sim.session_writes
        ));
    }
    let (expect, by_design) = seen.expected_session();
    let has_tabs = expect.iter().any(|w| !w.is_empty());
    if !sim.mode_last || !has_tabs {
        if sim.session_file.is_some() {
            return Err("a session file remains where none is wanted".into());
        }
    } else {
        let bytes = sim.session_file.as_ref().ok_or("no session file written")?;
        let (parsed, left) = sr::parse_counted(bytes);
        let parsed = parsed.ok_or("the session file does not parse")?;
        let got: Vec<Vec<Vec<String>>> = parsed
            .into_windows()
            .iter()
            .map(|w| {
                w.tabs
                    .iter()
                    .map(|t| {
                        let mut l = Vec::new();
                        leaves_of(&t.tree, &mut l);
                        l
                    })
                    .collect()
            })
            .collect();
        // The expected windows: those with tabs, each cut at the limit, at most MAX_WINDOWS.
        let want: Vec<Vec<Vec<String>>> = expect
            .iter()
            .filter(|w| !w.is_empty())
            .take(MAX_WINDOWS)
            .map(|w| w.iter().take(MAX_TABS).cloned().collect())
            .collect();
        if got != want {
            return Err(format!("the session file holds {got:?}, expected {want:?}"));
        }
        let restorable: usize = expect.iter().map(Vec::len).sum();
        let restored: usize = got.iter().map(Vec::len).sum();
        if restored + left.total() != restorable {
            return Err(format!(
                "tabs dropped without a word: {restorable} restorable ({by_design} more kept out \
                 by design), {restored} in the file, {} said to be left out when it is read",
                left.total()
            ));
        }
    }
    if let Some(tabs) = restart {
        let want = seen.restart_records();
        if tabs != want {
            return Err("the restart tabs were not the ones the snapshot step saw".into());
        }
        let snap = restore::Snapshot::build(RUNNING, tabs, 1_000);
        let back = restore::parse(&snap.to_bytes(), 1_000, RUNNING)
            .map_err(|e| format!("the restart file does not parse: {e:?}"))?;
        let (kept, said) = (back.tab_count(), back.left_out());
        if restore::decide(Ok(back), true).len() != kept {
            return Err("decide changed the tab count".into());
        }
        if kept + said != want.len() {
            return Err(format!(
                "restart tabs dropped without a word: {} recorded, {kept} in the file, {said} \
                 said to be left out when it is read",
                want.len()
            ));
        }
    }
    Ok(())
}

fn cases() -> u64 {
    std::env::var("NEKOTERM_QUIT_MODEL_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(400)
}

#[test]
fn quit_sequences_hold_the_invariants() {
    if let Some(seed) = std::env::var("NEKOTERM_QUIT_MODEL_SEED")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        if let Err(e) = run_sequence(seed) {
            panic!("sequence {seed}: {e}");
        }
        return;
    }
    let failures: Vec<String> = (0..cases())
        .filter_map(|i| run_sequence(i).err().map(|e| format!("sequence {i}: {e}")))
        .collect();
    assert!(
        failures.is_empty(),
        "{} of {} sequences failed; first: {}",
        failures.len(),
        cases(),
        failures.first().map(String::as_str).unwrap_or("")
    );
}

/// The checker is not vacuous: read after the teardown, tmux panes show as plain shells.
#[test]
fn a_snapshot_after_teardown_would_show_tmux_panes_as_shells() {
    let pane = |gw| Pane {
        id: PaneId::alloc(),
        kind: Kind::Tmux(gw),
        link_up: true,
    };
    let mut world = World {
        wins: vec![Win {
            tabs: vec![Tab {
                panes: vec![pane(0), pane(1)],
            }],
            closing: false,
        }],
        gateways: vec![true, true],
    };
    assert!(
        world.restart_records().is_empty(),
        "tmux panes are left to tmux"
    );
    assert!(world.session_windows()[0].tabs.is_empty());
    world.gateways = vec![false, false];
    assert_eq!(world.restart_records().len(), 2);
    assert_eq!(world.session_windows()[0].tabs.len(), 1);
}

/// The step types: a quit never goes back, and only `start` makes the proof.
#[test]
fn the_quit_step_only_moves_forward() {
    struct Nop;
    impl Effects for Nop {
        type Snap = u8;
        type Waits = ();
        fn commit_install(&mut self) -> Result<(), String> {
            Ok(())
        }
        fn snapshot(&mut self) -> u8 {
            7
        }
        fn teardown(&mut self, proof: &SnapshotTaken<u8>) {
            assert_eq!(*proof.value(), 7);
        }
    }
    let quit = Quit::default();
    assert!(!quit.is_quitting());
    let Start::Began { taken, .. } = start(&quit, false, &mut Nop) else {
        panic!("a first start must begin");
    };
    assert_eq!(quit.step(), QuitStep::Teardown);
    assert!(matches!(start(&quit, true, &mut Nop), Start::Already));
    assert_eq!(taken.exit(&quit), 7);
    assert_eq!(quit.step(), QuitStep::Exit);
}
