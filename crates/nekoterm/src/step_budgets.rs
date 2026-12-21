//! Step budgets (scrub 3, stream 10): for the ten most common tasks of the UI workflow review
//! (`findings-B1`, task table), how many steps the app asks of a person, and a test that fails
//! when that number goes up.
//!
//! Counting rule (the review's): one click, one key press or chord, one typed string, or one
//! answer to a question is one step. A walk is a list of steps. Where the code has a pure seam
//! (the default key map, a menu's row list, quick connect's Enter decision, the host-key answer
//! keys, the Files toggle, the reconnect group, the kept password, the theme pick, the Prod Shield
//! check, the SSH config import candidates), the walk is built *from the seam's answer*: a step
//! is added when the seam says one more is needed (a missing key binding, a menu without the row,
//! a decision that waits, a question that asks again). A step that only a screen can show (a
//! typed field, a dialog's Save button) is a `declared` step: it is counted, but no code proves
//! it, and the row says so.
//!
//! The budget of a row is the number of steps after scrub 3 (the review's "after" column where
//! the fix landed, the "now" column where it did not, and the number the code really needs where
//! the review's estimate was one click short). When a change makes a task longer, the test names
//! the task, the budget and the steps it counted; raise the budget only on purpose, and say why in
//! the tracker.
//!
//! Not counted here (needs a window): [`SKIPPED`].

use crate::actions::{Action, Chord, Keymap};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Key,
    Click,
    Type,
    Question,
}

/// One step. `proved`: a seam of the code says this step is (or is not) needed; `false` for a step
/// only a screen can show.
#[derive(Clone, Debug)]
struct Step {
    kind: Kind,
    what: String,
    proved: bool,
}

#[derive(Default, Debug)]
struct Walk(Vec<Step>);

impl Walk {
    fn add(&mut self, kind: Kind, what: &str, proved: bool) -> &mut Self {
        self.0.push(Step {
            kind,
            what: what.to_string(),
            proved,
        });
        self
    }
    fn key(&mut self, what: &str) -> &mut Self {
        self.add(Kind::Key, what, true)
    }
    fn declared(&mut self, kind: Kind, what: &str) -> &mut Self {
        self.add(kind, what, false)
    }
    fn count(&self) -> usize {
        self.0.len()
    }
    fn proved(&self) -> usize {
        self.0.iter().filter(|s| s.proved).count()
    }
    fn list(&self) -> String {
        self.0
            .iter()
            .enumerate()
            .map(|(i, s)| {
                format!(
                    "  {}. {:?} {}{}",
                    i + 1,
                    s.kind,
                    s.what,
                    if s.proved { "" } else { " (declared)" }
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Fail when `walk` is longer than `budget` (or two shorter: the budget is stale), with the steps
/// listed.
fn within(task: &str, budget: usize, walk: &Walk) {
    assert!(
        walk.count() <= budget,
        "{task}: {} steps, the budget after scrub 3 is {budget}. The steps:\n{}\n\
         Fix the change that made the task longer. Only if it is meant, raise the budget in \
         crates/nekoterm/src/step_budgets.rs and in docs/tracker/test-scrub3-guards.md, and say why.",
        walk.count(),
        walk.list()
    );
    // A budget that is far above the count would let a regression through unseen.
    assert!(
        walk.count() + 1 >= budget,
        "{task}: only {} steps counted for a budget of {budget}. The task got shorter: lower the \
         budget in crates/nekoterm/src/step_budgets.rs and in docs/tracker/test-scrub3-guards.md.",
        walk.count()
    );
}

fn keymap() -> Keymap {
    Keymap::from_overrides(&BTreeMap::new())
}

/// The first default chord of `a` as a key step: it is a step only when the action has one (and
/// the chord runs exactly that action); without one the person needs a menu and a click (more).
fn chord_step(walk: &mut Walk, what: &str, a: &Action) {
    let km = keymap();
    match km.chords(a).first() {
        Some(c) if km.lookup(c).as_ref() == Some(a) => {
            walk.key(what);
        }
        // No default chord: the way in is the menu (two clicks), not one key.
        _ => {
            walk.declared(Kind::Click, &format!("{what}: open the menu"));
            walk.declared(Kind::Click, &format!("{what}: choose the row"));
        }
    }
}

// --------------------------------------------------------------------------------------- walks

/// T1 / T5: quick connect to a host that is not saved, password login: Ctrl+Shift+G, type the
/// address, Enter, answer the host-key question, type the password, Enter. `typed` is what is
/// typed, `state` where the saved-bookmark list stands, `books` the saved bookmarks. A bare word
/// is held back while the list loads (one more Enter); a word that is a bookmark's title opens
/// the bookmark (or asks which), which is not a new host and costs a pick.
fn quick_connect_new_host(
    typed: &str,
    state: crate::quick_connect::BookmarksState,
    books: &[nekoterm_store::model::BookmarkSummary],
) -> Walk {
    use crate::host_question::{
        AnswerStyle, DEFAULT_ANSWER, Verdict, YesNoKeys, host_key_question,
    };
    use crate::quick_connect::{EnterGate, ExactBookmark, enter_gate, exact_bookmark};
    let mut w = Walk::default();
    chord_step(&mut w, "open quick connect", &Action::QuickConnect);
    w.declared(Kind::Type, "type the address");
    let mut enter_steps = 1;
    if enter_gate(state, typed, false) != EnterGate::Proceed {
        enter_steps += 1; // wait for the list, press Enter again
    }
    if exact_bookmark(books, typed) == ExactBookmark::Many {
        enter_steps += 1; // "which bookmark?" is asked
    }
    for _ in 0..enter_steps {
        w.key("Enter");
    }
    // The host-key question: Enter and Esc cancel, so trusting takes one deliberate answer, the Y
    // key after the quiet period or a click.
    assert_eq!(DEFAULT_ANSWER, Verdict::No);
    let q = host_key_question(false, false);
    assert_eq!(q.style, AnswerStyle::KeyOrClick);
    let t0 = Instant::now();
    let mut keys = YesNoKeys::new(t0, q.style);
    let answered = keys.key("y", true, t0 + Duration::from_secs(2));
    assert_eq!(
        answered,
        Verdict::Yes,
        "one Y after a pause trusts a new host"
    );
    w.add(Kind::Question, "host key: Y", true);
    w.declared(Kind::Type, "type the password");
    w.declared(Kind::Key, "Enter after the password");
    w
}

fn first_connect() -> Walk {
    quick_connect_new_host(
        "tester@keyed",
        crate::quick_connect::BookmarksState::Ready,
        &[],
    )
}

/// T2: bring in the hosts of an existing `~/.ssh/config` from the first-run screen.
fn import_ssh_config_hosts() -> Walk {
    use crate::sidebar::{welcome_ssh_import_label, welcome_ssh_note};
    let mut w = Walk::default();
    // The first-run sidebar names the hosts it found and has a button that imports them.
    assert_eq!(
        welcome_ssh_note(3).as_deref(),
        Some("Found 3 hosts in your SSH config.")
    );
    assert_eq!(welcome_ssh_import_label(3), "Import 3 hosts...");
    w.add(Kind::Click, "Import 3 hosts... (first-run sidebar)", true);
    // The dialog starts with every new host ticked: one click imports them.
    let hosts: Vec<_> = ["a", "b", "c"].map(host).into();
    let all = crate::ssh_import::build_candidates_from_bookmarks(&hosts, &[], None);
    assert_eq!(all.len(), 3);
    if all.iter().any(|c| !c.selected) {
        w.declared(Kind::Click, "tick the hosts");
    }
    w.declared(Kind::Click, "Import 3 hosts");
    w
}

fn host(alias: &str) -> nekoterm_core::ssh::HostSummary {
    nekoterm_core::ssh::HostSummary {
        alias: alias.into(),
        hostname: format!("{alias}.example.com"),
        user: Some("tester".into()),
        port: 22,
        identity_files: Vec::new(),
        proxy_jump: None,
        proxy_command: None,
        jumps: Vec::new(),
        forward_x11: false,
        forward_x11_trusted: false,
        source: std::path::PathBuf::from("config"),
        line: 1,
    }
}

fn bookmark(id: &str, title: &str) -> nekoterm_store::model::BookmarkSummary {
    nekoterm_store::model::BookmarkSummary {
        id: id.into(),
        title: title.into(),
        group_id: None,
        kind: "ssh".into(),
        host: format!("{title}.example.com"),
        username: "ops".into(),
        tags: vec![],
        color: None,
        env_label: None,
        profile_id: None,
        sort_order: 0,
        last_used_at: None,
        use_count: 0,
    }
}

/// T4, by quick connect: Ctrl+Shift+G, type the bookmark's title, Enter (scrub 3 B1-3: the title
/// is a bookmark, not a host name sent to the network).
fn open_saved_host_by_quick_connect() -> Walk {
    use crate::quick_connect::{ExactBookmark, Suggestion, merge_suggestions};
    let books = vec![bookmark("1", "prod-db"), bookmark("2", "web")];
    let mut w = Walk::default();
    chord_step(&mut w, "open quick connect", &Action::QuickConnect);
    w.declared(Kind::Type, "type the title");
    let listed = merge_suggestions(&[], &books, &[], "prod-db", 6);
    assert!(
        matches!(listed.first(), Some(Suggestion::Bookmark { id, .. }) if id == "1"),
        "{listed:?}"
    );
    match crate::quick_connect::exact_bookmark(&books, "prod-db") {
        ExactBookmark::One(id) => assert_eq!(id, "1"),
        // Enter would not open it: a pick from the list (Down, Enter) is two more steps.
        _ => {
            w.key("Down");
        }
    }
    w.key("Enter");
    w
}

/// T4, by the bookmark search: Ctrl+Shift+L, type, Down, Enter.
fn open_saved_host_by_search() -> Walk {
    let mut w = Walk::default();
    chord_step(&mut w, "open bookmark search", &Action::FocusSearch);
    w.declared(Kind::Type, "type part of the title");
    w.declared(Kind::Key, "Down");
    w.declared(Kind::Key, "Enter");
    w
}

/// T6: a second shell on the same host: one chord (the split opens a session to the same host).
fn second_shell_on_the_same_host() -> Walk {
    let mut w = Walk::default();
    let split = Action::SplitPane {
        direction: crate::ui::tiles::SplitDirection::Right,
    };
    chord_step(&mut w, "split right", &split);
    w
}

fn pane_down(id: u32, conn: u64) -> crate::reconnect_group::Down<u32> {
    crate::reconnect_group::Down {
        id,
        conn: Some(conn),
        place: None,
        eligible: true,
    }
}

/// T7: reconnect after a drop. `panes` panes of one tab were on the connection; `password`: the
/// login is a password one; `kept`: the tick "Keep for this tab until I close it" was on.
fn reconnect_after_a_drop(panes: u32, password: bool, kept: bool) -> Walk {
    use crate::disconnect::{KeyOutcome, Mods, key_outcome};
    let mut w = Walk::default();
    let alt = Mods {
        alt: true,
        ..Mods::default()
    };
    assert_eq!(
        key_outcome("r", alt, false),
        KeyOutcome::Run(crate::disconnect::Action::Reconnect)
    );
    w.key("Alt+R on the pane");
    // The other panes of the connection follow the first (B1-6); otherwise each needs its own
    // click and key.
    let down: Vec<_> = (1..=panes).map(|i| pane_down(i, 7)).collect();
    let followers = crate::reconnect_group::followers_of(1, &down);
    for _ in 0..(panes as usize - 1).saturating_sub(followers.len()) {
        w.add(Kind::Click, "click the other pane", true);
        w.key("Alt+R on the pane");
    }
    if password {
        let dest = nekoterm_store::binding::Destination::new("h", 22, "tester");
        let mut held = crate::kept_password::KeptPassword::default();
        if kept {
            held.keep(dest.clone(), nekoterm_core::ssh::Secret::new("pw"));
        }
        let mut saved = crate::connect::prompter::SavedSecrets::none();
        if !held.apply(&dest, 0, &mut saved) {
            w.declared(Kind::Type, "type the password again");
            w.declared(Kind::Key, "Enter after the password");
        }
    }
    w
}

/// T11: browse the server's files: one chord. That the keyboard lands in the panel on that first
/// press (B1-4) is a window fact (`Root::open_files_in_panel`), listed in [`SKIPPED`].
fn browse_the_servers_files() -> Walk {
    let mut w = Walk::default();
    chord_step(&mut w, "open files for this host", &Action::OpenFiles);
    w
}

/// T15: mark one host Production: right-click it, "Environment label...", open the list, choose
/// Production, Save. Without the menu row the way is Edit, scroll, Details, pick, Save.
fn mark_a_host_production() -> Walk {
    let mut w = Walk::default();
    w.declared(Kind::Click, "right-click the bookmark");
    let has_row = crate::sidebar::bookmark_menu_items("ssh", false, false)
        .iter()
        .any(|i| i.id == "env_label" && i.enabled);
    if has_row {
        w.add(Kind::Click, "Environment label...", true);
        w.declared(Kind::Click, "open the label list");
        w.declared(Kind::Click, "Production");
        w.declared(Kind::Click, "Save");
    } else {
        w.add(Kind::Click, "Edit...", true);
        w.declared(Kind::Click, "scroll to Details");
        w.declared(Kind::Click, "open Details");
        w.declared(Kind::Click, "Production");
        w.declared(Kind::Click, "Save");
    }
    w
}

/// T17: type a risky command on a Production tab: one decision (the question's default button
/// cancels; that default needs a window to check, see [`SKIPPED`]).
fn risky_command_on_production() -> Walk {
    let mut w = Walk::default();
    // The command is caught before Enter, and a harmless one is not.
    assert!(crate::prod_shield::inspect_command("rm -rf /", &[]).is_some());
    assert!(crate::prod_shield::inspect_command("ls -la", &[]).is_none());
    w.add(Kind::Question, "answer the Prod Shield question", true);
    w
}

/// T22: change the theme: Ctrl+, click the theme, Apply, Close (B5-1 is not fixed: Apply stays).
fn change_the_theme() -> Walk {
    let mut w = Walk::default();
    chord_step(&mut w, "open Settings", &Action::Settings);
    w.declared(Kind::Click, "click a theme");
    let mut pick = crate::settings_ui::theme_pick::ThemePick::new("dark");
    pick.choose("light", "dark");
    // Choosing only previews; Apply saves (until a click saves by itself, this is a step).
    if pick.pending("dark") {
        w.add(Kind::Click, "Apply theme", true);
    }
    w.declared(Kind::Click, "Close");
    w
}

// ------------------------------------------------------------------------------------- budgets

/// Quick connect to a new host, password login (6 before and after: the host key must be a
/// deliberate answer).
#[test]
fn t1_first_connect_with_quick_connect_stays_at_six_steps() {
    within("T1 first connect", 6, &first_connect());
}

/// T2: 3 before (Welcome card, tab, Import N hosts), 2 after B3-4.
#[test]
fn t2_import_the_ssh_config_hosts_stays_at_two_steps() {
    within("T2 import ssh_config hosts", 2, &import_ssh_config_hosts());
}

/// T4: a saved host by quick connect, 4 before (search, type, Down, Enter), 3 after B1-3.
#[test]
fn t4_open_a_saved_host_by_quick_connect_stays_at_three_steps() {
    within(
        "T4 saved host, quick connect",
        3,
        &open_saved_host_by_quick_connect(),
    );
}

/// T4: the bookmark search keeps its four keys.
#[test]
fn t4_open_a_saved_host_by_search_stays_at_four_steps() {
    within("T4 saved host, search", 4, &open_saved_host_by_search());
}

/// T5: a one-off server by quick connect, typed as a bare name or as user@host, with saved
/// bookmarks around: six steps. While the bookmark list is still loading, a bare name is held back
/// and costs one more Enter (so the gate is a real cost here); a typed user@host never waits.
#[test]
fn t5_quick_connect_a_new_host_stays_at_six_steps() {
    use crate::quick_connect::BookmarksState::{Loading, Ready};
    let books = vec![bookmark("1", "prod-db"), bookmark("2", "web")];
    within(
        "T5 bare name, list ready",
        6,
        &quick_connect_new_host("keyed", Ready, &books),
    );
    within(
        "T5 user@host, list ready",
        6,
        &quick_connect_new_host("tester@keyed", Ready, &books),
    );
    let waits = quick_connect_new_host("keyed", Loading, &books);
    assert_eq!(
        waits.count(),
        7,
        "a bare name waits for the list: one more Enter\n{}",
        waits.list()
    );
    let typed_host = quick_connect_new_host("tester@keyed", Loading, &books);
    assert_eq!(
        typed_host.count(),
        6,
        "a typed user@host must not wait for the list:\n{}",
        typed_host.list()
    );
    // Two bookmarks with the same title: Enter asks which one.
    let twins = vec![bookmark("1", "keyed"), bookmark("2", "keyed")];
    assert_eq!(quick_connect_new_host("keyed", Ready, &twins).count(), 7);
}

/// T6: one chord.
#[test]
fn t6_second_shell_on_the_same_host_stays_at_one_step() {
    within("T6 second shell", 1, &second_shell_on_the_same_host());
}

/// T7: 1 for a key login (one pane or two on one connection, B1-6), 3 for a password login
/// (key, type, Enter), 1 again when the password was kept (B1-5, D12).
#[test]
fn t7_reconnect_after_a_drop_stays_at_one_step_for_key_logins_and_kept_passwords() {
    within(
        "T7 key login, one pane",
        1,
        &reconnect_after_a_drop(1, false, false),
    );
    within(
        "T7 key login, two panes",
        1,
        &reconnect_after_a_drop(2, false, false),
    );
    within(
        "T7 password, kept",
        1,
        &reconnect_after_a_drop(2, true, true),
    );
    within(
        "T7 password, not kept",
        3,
        &reconnect_after_a_drop(1, true, false),
    );
}

/// T11: 2 before (the second press moved the keyboard), 1 after B1-4.
#[test]
fn t11_browse_the_files_stays_at_one_step() {
    within("T11 browse files", 1, &browse_the_servers_files());
}

/// T15: 6 before, 5 after B1-7 (the review counted 3 and took the label list for one click; the
/// dialog is a list and a Save button).
#[test]
fn t15_mark_a_host_production_stays_at_five_steps() {
    within("T15 mark Production", 5, &mark_a_host_production());
}

/// T17: one decision.
#[test]
fn t17_a_risky_command_on_production_is_one_decision() {
    within("T17 risky command", 1, &risky_command_on_production());
}

/// T22: 4 (not fixed: B5-1 proposes 2).
#[test]
fn t22_change_the_theme_stays_at_four_steps() {
    within("T22 theme", 4, &change_the_theme());
}

/// The ten tasks, so that one cannot be dropped from this file unseen: every id has a budget test
/// above and appears in [`WALKS`].
const TASKS: [&str; 10] = [
    "T1", "T2", "T4", "T5", "T6", "T7", "T11", "T15", "T17", "T22",
];

/// Everything that is not proved by code, and why: `(task, step, why)`. Every declared step of
/// every walk must be listed here under its task (a test checks both ways); a `-` step is a fact
/// about the task that no walk step covers. They are not tests: a fake test would pin a constant.
const SKIPPED: &[(&str, &str, &str)] = &[
    (
        "T1",
        "type the address",
        "a typed field: only a window shows it takes one string",
    ),
    (
        "T1",
        "type the password",
        "the password question is drawn by the tab: one typed string",
    ),
    (
        "T1",
        "Enter after the password",
        "the password field submits on Enter (a window fact)",
    ),
    (
        "T2",
        "Import 3 hosts",
        "the dialog's button is drawn inline; `build_candidates` proves the hosts start ticked",
    ),
    ("T4", "type the title", "a typed field"),
    ("T4", "type part of the title", "a typed field"),
    (
        "T4",
        "Down",
        "the search list's arrow key is handled in the sidebar view",
    ),
    (
        "T4",
        "Enter",
        "the search list's Enter is handled in the sidebar view",
    ),
    (
        "T4",
        "-",
        "double-click on a bookmark row: `Sidebar::row_clicked` is a gpui method; one double-click is 1 step by the e2e walk",
    ),
    ("T5", "type the address", "a typed field"),
    (
        "T5",
        "type the password",
        "the password question is drawn by the tab",
    ),
    (
        "T5",
        "Enter after the password",
        "the password field submits on Enter",
    ),
    (
        "T6",
        "-",
        "the key map binding is proved; that the split opens a second shell on the same connection with no new login is a session fact (e2e-panes.sh)",
    ),
    (
        "T7",
        "type the password again",
        "the password question of a reconnect is drawn by the tab",
    ),
    (
        "T7",
        "Enter after the password",
        "the password field submits on Enter",
    ),
    (
        "T11",
        "-",
        "that the keyboard lands in the Files panel on the first press (B1-4) is decided at run time in `Root::open_files_in_panel`; only a window shows it",
    ),
    (
        "T15",
        "right-click the bookmark",
        "a context menu opened by the pointer",
    ),
    (
        "T15",
        "open the label list",
        "the dialog's list is drawn inline",
    ),
    ("T15", "Production", "the dialog's list entry"),
    ("T15", "Save", "the dialog's button"),
    (
        "T17",
        "-",
        "that the question's default button is Cancel is set where the dialog is built (root.rs `starts_on_confirm: false`); gpui tests pin it",
    ),
    (
        "T22",
        "click a theme",
        "the theme list is drawn inline; `ThemePick` proves only that a click needs Apply",
    ),
    ("T22", "Close", "the Settings window's button"),
    (
        "T22",
        "-",
        "the count is the key binding plus `ThemePick`; Apply being a separate click is proved, the rest is declared",
    ),
];

/// Every walk: `(task, name, walk, proved steps, declared steps)`. The counts are exact: a change
/// that adds or removes a step the code proves, or turns a proved step into a declared one, fails
/// here until the numbers (and `SKIPPED`) say so.
fn walks() -> Vec<(&'static str, &'static str, Walk, usize, usize)> {
    use crate::quick_connect::BookmarksState::Ready;
    vec![
        ("T1", "first connect", first_connect(), 3, 3),
        ("T2", "import hosts", import_ssh_config_hosts(), 1, 1),
        (
            "T4",
            "quick connect",
            open_saved_host_by_quick_connect(),
            2,
            1,
        ),
        ("T4", "search", open_saved_host_by_search(), 1, 3),
        (
            "T5",
            "bare name",
            quick_connect_new_host("keyed", Ready, &[bookmark("1", "web")]),
            3,
            3,
        ),
        ("T6", "split", second_shell_on_the_same_host(), 1, 0),
        (
            "T7",
            "one pane",
            reconnect_after_a_drop(1, false, false),
            1,
            0,
        ),
        (
            "T7",
            "two panes",
            reconnect_after_a_drop(2, false, false),
            1,
            0,
        ),
        ("T7", "kept", reconnect_after_a_drop(2, true, true), 1, 0),
        (
            "T7",
            "not kept",
            reconnect_after_a_drop(1, true, false),
            1,
            2,
        ),
        ("T11", "files", browse_the_servers_files(), 1, 0),
        ("T15", "label", mark_a_host_production(), 1, 4),
        ("T17", "risky", risky_command_on_production(), 1, 0),
        ("T22", "theme", change_the_theme(), 2, 2),
    ]
}

#[test]
fn every_one_of_the_ten_tasks_is_counted() {
    let src = include_str!("step_budgets.rs");
    let walks = walks();
    for t in TASKS {
        assert!(
            src.contains(&format!("fn {}_", t.to_lowercase())),
            "{t} has no budget test in this file"
        );
        assert!(walks.iter().any(|(task, ..)| *task == t), "{t} has no walk");
    }
    for (task, step, why) in SKIPPED {
        assert!(
            TASKS.contains(task) && !step.is_empty() && why.len() > 10,
            "{task} {step}"
        );
    }
    let chord = Chord::parse("ctrl-shift-g").map(|c| keymap().lookup(&c));
    // The first-run key of the whole file: if the default for quick connect moves, T1/T5 say so.
    #[cfg(not(target_os = "macos"))]
    assert_eq!(chord, Some(Some(Action::QuickConnect)));
    let _ = chord;
}

/// Each walk has exactly the proved and declared steps listed, and every declared step is in
/// `SKIPPED` (and every `SKIPPED` step is declared by some walk).
#[test]
fn proved_and_declared_steps_are_counted_exactly_and_every_declared_step_is_listed() {
    let mut used = std::collections::BTreeSet::new();
    for (task, name, w, proved, declared) in walks() {
        let d = w.count() - w.proved();
        assert_eq!(
            (w.proved(), d),
            (proved, declared),
            "{task} {name}: proved/declared steps changed; update `walks()` and `SKIPPED`\n{}",
            w.list()
        );
        for st in w.0.iter().filter(|s| !s.proved) {
            assert!(
                SKIPPED.iter().any(|(t, s, _)| *t == task && *s == st.what),
                "{task} {name}: the declared step \"{}\" is not in SKIPPED",
                st.what
            );
            used.insert((task, st.what.clone()));
        }
    }
    for (task, step, _) in SKIPPED.iter().filter(|(_, s, _)| *s != "-") {
        assert!(
            used.contains(&(*task, step.to_string())),
            "SKIPPED lists {task} \"{step}\", which no walk declares any more; remove it"
        );
    }
}
