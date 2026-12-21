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

/// Fail when `walk` is longer than `budget`, with the steps listed.
fn within(task: &str, budget: usize, walk: &Walk) {
    assert!(
        walk.count() <= budget,
        "{task}: {} steps, the budget after scrub 3 is {budget}. The steps:\n{}\n\
         Fix the change that made the task longer, or raise the budget on purpose and say why in \
         the tracker.",
        walk.count(),
        walk.list()
    );
    // A budget that is far above the count would let a regression through unseen.
    assert!(
        walk.count() + 1 >= budget,
        "{task}: only {} steps counted for a budget of {budget}; lower the budget",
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

/// T1 / T5: quick connect to a host that is not saved, password login.
/// Ctrl+Shift+G, type the address, Enter, answer the host-key question, type the password, Enter.
fn quick_connect_new_host(bookmarks_ready: bool) -> Walk {
    use crate::host_question::{
        AnswerStyle, DEFAULT_ANSWER, Verdict, YesNoKeys, host_key_question,
    };
    use crate::quick_connect::{
        BookmarksState, EnterGate, ExactBookmark, enter_gate, exact_bookmark,
    };
    let mut w = Walk::default();
    chord_step(&mut w, "open quick connect", &Action::QuickConnect);
    w.declared(Kind::Type, "type the address");
    // Enter: a typed `user@host` is never held back; a bare alias waits for the bookmark list
    // only while it is loading (a second Enter would be one more step).
    let state = if bookmarks_ready {
        BookmarksState::Ready
    } else {
        BookmarksState::Loading
    };
    let mut enter_steps = 1;
    if enter_gate(state, "tester@keyed", false) != EnterGate::Proceed {
        enter_steps += 1;
    }
    if exact_bookmark(&[], "tester@keyed") != ExactBookmark::None {
        enter_steps += 1; // "which bookmark?" would be asked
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
    w.declared(Kind::Key, "Enter");
    w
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
            w.declared(Kind::Key, "Enter");
        }
    }
    w
}

/// T11: browse the server's files: one chord shows the Files panel and puts the keyboard in it
/// (scrub 3 B1-4).
fn browse_the_servers_files() -> Walk {
    use crate::left_panel::{FilesKey, dock_focus_pending, files_key};
    let mut w = Walk::default();
    chord_step(&mut w, "open files for this host", &Action::OpenFiles);
    // From the terminal of an SSH tab the key shows the panel and asks for the keyboard; a request
    // that has not landed yet stays pending, so no second press is needed.
    if files_key(false, true) != FilesKey::ShowDock || !dock_focus_pending(false, false) {
        w.key("the same chord again to move the keyboard into the panel");
    }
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
    within("T1 first connect", 6, &quick_connect_new_host(true));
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

/// T5: a one-off server by quick connect: the same six steps as T1, and the bookmark list being
/// still loaded must not add one.
#[test]
fn t5_quick_connect_a_new_host_stays_at_six_steps() {
    within("T5 quick connect", 6, &quick_connect_new_host(true));
    let still_loading = quick_connect_new_host(false);
    assert!(
        still_loading.count() <= 6,
        "a typed user@host must not wait for the bookmark list:\n{}",
        still_loading.list()
    );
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

/// The ten tasks, so that one cannot be dropped from this file unseen: every id is counted by a
/// test above or listed in [`SKIPPED`] with its reason.
const TASKS: [&str; 10] = [
    "T1", "T2", "T4", "T5", "T6", "T7", "T11", "T15", "T17", "T22",
];

/// Rows that cannot be counted without a window, and why. They are not tests: a fake test here
/// would only pin a constant.
const SKIPPED: &[(&str, &str)] = &[
    (
        "T4 double-click a bookmark row",
        "`Sidebar::row_clicked` is a gpui method; one double-click is 1 step by the e2e walk",
    ),
    (
        "T6 no second login, no question",
        "connection sharing is a session fact (e2e-panes.sh), not a decision a pure function makes",
    ),
    (
        "T17 the question's default is Cancel",
        "`starts_on_confirm: false` is set where the dialog is built (root.rs); gpui tests pin it",
    ),
    (
        "T15 the label list and Save",
        "the dialog's controls are drawn inline; their count is declared, not proved",
    ),
    (
        "T22 Apply and Close",
        "the Settings window's buttons are drawn inline; `ThemePick` proves only that Apply is needed",
    ),
];

#[test]
fn every_one_of_the_ten_tasks_is_counted_or_listed_as_skipped() {
    let src = include_str!("step_budgets.rs");
    for t in TASKS {
        assert!(
            src.contains(&format!("fn {}_", t.to_lowercase())),
            "{t} has no budget test in this file"
        );
    }
    for (what, why) in SKIPPED {
        assert!(!what.is_empty() && why.len() > 20, "{what}: give a reason");
    }
    let chord = Chord::parse("ctrl-shift-g").map(|c| keymap().lookup(&c));
    // The first-run key of the whole file: if the default for quick connect moves, T1/T5 say so.
    #[cfg(not(target_os = "macos"))]
    assert_eq!(chord, Some(Some(Action::QuickConnect)));
    let _ = chord;
}

/// The walks are built from seams: at least half of the steps of the walks that have seams are
/// proved by one (a walk made only of declared steps would pin nothing).
#[test]
fn the_walks_are_mostly_proved_by_seams() {
    for (name, w) in [
        ("T1", quick_connect_new_host(true)),
        ("T2", import_ssh_config_hosts()),
        ("T4", open_saved_host_by_quick_connect()),
        ("T6", second_shell_on_the_same_host()),
        ("T7", reconnect_after_a_drop(2, false, false)),
        ("T11", browse_the_servers_files()),
        ("T17", risky_command_on_production()),
    ] {
        assert!(
            w.proved() * 2 >= w.count() || w.proved() >= 2,
            "{name}: {} of {} steps proved\n{}",
            w.proved(),
            w.count(),
            w.list()
        );
    }
}
