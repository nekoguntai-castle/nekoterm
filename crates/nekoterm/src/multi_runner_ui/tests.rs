//! The dialog in a test window: what it asks, what stops a run, and what ends one.

use std::cell::RefCell;
use std::net::TcpListener;
use std::path::PathBuf;

use gpui::{TestAppContext, VisualTestContext};
use nekoterm_core::ssh::{HostExecStatus, HostStage};
use nekoterm_store::env_label;
use nekoterm_store::secrets::{SecretKey, SecretString};
use nekoterm_store::{Bookmark, Session, Store};

use super::*;
use crate::app::Services;
use crate::connect::PlanDefaults;
use crate::root::Root;

struct Fixture {
    store: Store,
    known_hosts: PathBuf,
    /// Accepts connections into its backlog and never says anything: a run against it stays
    /// connecting until it is cancelled.
    silent: TcpListener,
    _dir: tempfile::TempDir,
}

impl Fixture {
    fn new(cx: &mut TestAppContext) -> Fixture {
        cx.executor().allow_parking();
        let store = Store::open_in_memory().expect("store");
        store
            .update_settings(|s| {
                s.secret_backend = nekoterm_store::settings::SecretBackendChoice::Vault
            })
            .expect("settings");
        cx.update(|cx| cx.set_global(Services::new(store.clone())));
        let dir = tempfile::tempdir().expect("dir");
        Fixture {
            store,
            known_hosts: dir.path().join("known_hosts"),
            silent: TcpListener::bind("127.0.0.1:0").expect("bind"),
            _dir: dir,
        }
    }

    fn bookmark(&self, title: &str, prod: bool) -> Bookmark {
        let mut b = Bookmark::ssh(title, "127.0.0.1", "tester");
        if let Session::Ssh(s) = &mut b.session {
            s.port = self.silent.local_addr().expect("addr").port();
            s.use_agent = false;
        }
        if prod {
            b.set_env_label(Some(env_label::PRODUCTION));
        }
        self.store.create_bookmark(b).expect("bookmark")
    }
}

type Asked = Rc<RefCell<Vec<DialogKind>>>;

struct Open<'a> {
    root: Entity<Root>,
    dialog: Entity<MultiRunnerDialog>,
    asked: Asked,
    cx: &'a mut VisualTestContext,
}

fn open<'a>(f: &Fixture, cx: &'a mut TestAppContext) -> Open<'a> {
    let (root, cx) = cx.add_window_view(Root::new_for_test);
    cx.run_until_parked();
    let dialog = cx
        .update(|window, cx| root.update(cx, |r, cx| r.open_multi_runner_for_test(window, cx)))
        .expect("the action opens the runner");
    let asked: Asked = Rc::default();
    let path = f.known_hosts.clone();
    cx.update(|_, cx| {
        let log = asked.clone();
        cx.subscribe(&dialog, move |_, ev: &AppRequest, _| {
            if let AppRequest::Open(kind) = ev {
                log.borrow_mut().push(kind.clone());
            }
        })
        .detach();
        dialog.update(cx, |d, _| {
            d.defaults = Arc::new(move |_| PlanDefaults {
                known_hosts: Some(path.clone()),
                ..PlanDefaults::default()
            });
        });
    });
    cx.run_until_parked();
    Open {
        root,
        dialog,
        asked,
        cx,
    }
}

impl Open<'_> {
    /// Let background and runtime work go on until `done`.
    fn wait(&mut self, done: impl Fn(&MultiRunnerDialog) -> bool) {
        for _ in 0..500 {
            self.cx.run_until_parked();
            if self.dialog.read_with(self.cx, |d, _| done(d)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let notice = self.dialog.read_with(self.cx, |d, _| d.notice.clone());
        panic!("did not happen; notice: {notice:?}");
    }

    fn choose(&mut self, command: &str, ids: &[&str]) {
        self.cx.update(|_, cx| {
            self.dialog.update(cx, |d, cx| {
                d.selection.clear();
                for id in ids {
                    d.selection.add(id);
                }
                d.command.update(cx, |f, cx| f.set_text(command, cx));
            })
        });
        self.cx.run_until_parked();
    }

    fn run(&mut self) {
        self.cx
            .update(|_, cx| self.dialog.update(cx, |d, cx| d.run_clicked(cx)));
        self.cx.run_until_parked();
        self.wait(|d| !d.preparing);
    }

    fn question(&self) -> ConfirmSpec {
        match self.asked.borrow().last() {
            Some(DialogKind::Confirm(spec)) => spec.clone(),
            _ => panic!("no question was asked"),
        }
    }

    fn yes(&mut self, spec: &ConfirmSpec) {
        let then = spec.then.clone();
        self.cx.update(|window, cx| then(window, cx));
        self.cx.run_until_parked();
        self.wait(|d| !d.preparing);
    }

    fn started(&self) -> bool {
        self.dialog.read_with(self.cx, |d, _| d.run.is_some())
    }

    fn notice(&self) -> String {
        self.dialog
            .read_with(self.cx, |d, _| d.notice.clone().unwrap_or_default())
    }

    fn cancel_handle(&self) -> MultiExecCancel {
        self.dialog
            .read_with(self.cx, |d, _| d.run.as_ref().expect("run").cancel.clone())
    }
}

#[gpui::test]
fn the_action_opens_the_runner_with_the_bookmarks(cx: &mut TestAppContext) {
    let f = Fixture::new(cx);
    f.bookmark("web", false);
    f.bookmark("db", true);
    let mut o = open(&f, cx);
    o.wait(|d| d.rows.len() == 2);
    o.dialog.read_with(o.cx, |d, _| {
        assert_eq!(d.rows.iter().filter(|r| r.is_prod()).count(), 1);
    });
}

#[gpui::test]
fn prod_hosts_get_the_danger_question_with_a_way_to_leave_them_out(cx: &mut TestAppContext) {
    let f = Fixture::new(cx);
    let web = f.bookmark("web", false);
    let db = f.bookmark("db", true);
    let mut o = open(&f, cx);

    o.choose("uptime", &[&web.id]);
    o.run();
    let plain = o.question();
    assert!(!plain.danger && plain.alt.is_none() && plain.require_phrase.is_none());
    assert!(!o.started(), "nothing runs before the answer");

    o.choose("rm -rf /", &[&web.id, &db.id]);
    o.run();
    let spec = o.question();
    assert!(spec.danger && spec.quiet_period && !spec.starts_on_confirm);
    assert!(
        spec.require_phrase.is_some(),
        "the command firewall applies"
    );
    let alt = spec.alt.clone().expect("mixed targets");
    assert_eq!(alt.label, "Exclude PROD hosts");
    assert!(!o.started());

    let then = alt.then.clone();
    o.cx.update(|window, cx| then(window, cx));
    o.wait(|d| d.run.is_some());
    o.dialog.read_with(o.cx, |d, _| {
        let run = d.run.as_ref().expect("run");
        let ids: Vec<&str> = run.rows.iter().map(|r| r.host.id.as_str()).collect();
        assert_eq!(ids, [web.id.as_str()], "no PROD host");
    });
    o.cx.update(|_, cx| o.dialog.update(cx, |d, _| d.cancel_run()));
}

#[gpui::test]
fn a_change_after_the_question_starts_nothing(cx: &mut TestAppContext) {
    let f = Fixture::new(cx);
    let web = f.bookmark("web", false);
    let other = f.bookmark("other", false);
    let mut o = open(&f, cx);

    // The command.
    o.choose("uptime", &[&web.id]);
    o.run();
    let spec = o.question();
    o.choose("reboot", &[&web.id]);
    o.yes(&spec);
    assert!(!o.started());
    assert!(o.notice().contains("changed"), "{}", o.notice());

    // The target set.
    o.choose("uptime", &[&web.id]);
    o.run();
    let spec = o.question();
    o.choose("uptime", &[&web.id, &other.id]);
    o.yes(&spec);
    assert!(!o.started());

    // The environment: the bookmark becomes PROD while the question is up.
    o.choose("uptime", &[&web.id]);
    o.run();
    let spec = o.question();
    let mut marked = f.store.get_bookmark(&web.id).expect("bookmark");
    marked.set_env_label(Some(env_label::PRODUCTION));
    f.store.update_bookmark(&marked).expect("update");
    o.yes(&spec);
    assert!(!o.started());
    assert!(o.notice().contains("Production"), "{}", o.notice());
}

#[gpui::test]
fn a_watch_only_pane_in_another_window_leaves_the_host_out(cx: &mut TestAppContext) {
    let f = Fixture::new(cx);
    let web = f.bookmark("web", false);
    let db = f.bookmark("db", false);
    let (second, second_cx) = cx.add_window_view(Root::new_for_test);
    second_cx.run_until_parked();
    let second_window = second_cx.update(|window, _| window.window_handle());
    let watch = |cx: &mut TestAppContext, id: &str| {
        let (id, second) = (id.to_string(), second.clone());
        cx.update_window(second_window, |_, window, cx| {
            second.update(cx, |r, cx| r.watch_only_tab_for_test(&id, window, cx))
        })
        .expect("second window");
        cx.run_until_parked();
    };
    let mut other = cx.clone();
    let mut o = open(&f, cx);

    watch(&mut other, &db.id);
    o.choose("uptime", &[&web.id, &db.id]);
    o.run();
    let spec = o.question();
    assert!(spec.message.contains("db (Watch only)"), "{}", spec.message);
    assert_eq!(spec.details.iter().filter(|d| d.label == "Host").count(), 1);

    // Watch only after the question: the answer starts nothing.
    watch(&mut other, &web.id);
    o.yes(&spec);
    assert!(!o.started());
    assert!(o.notice().contains("Watch only"), "{}", o.notice());
}

#[gpui::test]
fn a_report_from_an_older_run_changes_nothing(cx: &mut TestAppContext) {
    let f = Fixture::new(cx);
    let web = f.bookmark("web", false);
    let mut o = open(&f, cx);
    o.choose("uptime", &[&web.id]);
    o.run();
    let spec = o.question();
    o.yes(&spec);
    o.wait(|d| {
        d.run
            .as_ref()
            .is_some_and(|r| r.rows[0].status == HostExecStatus::Connecting)
    });
    let id = web.id.clone();
    o.cx.update(|_, cx| {
        o.dialog.update(cx, |d, cx| {
            let late = HostExecProgress::Started {
                index: 0,
                host_id: id,
                stage: HostStage::Executing,
            };
            d.progressed(d.generation - 1, late, cx);
            let run = d.run.as_ref().expect("run");
            assert_eq!(run.rows[0].status, HostExecStatus::Connecting);
            // Nor may a connector of another run go on.
            assert_eq!(
                d.answer(d.generation - 1, &run.rows[0].host.id, None, cx),
                Err(crate::multi_runner_connect::CLOSED_REFUSAL)
            );
            d.cancel_run();
        })
    });
}

#[gpui::test]
fn closing_the_dialog_cancels_the_run(cx: &mut TestAppContext) {
    let f = Fixture::new(cx);
    let web = f.bookmark("web", false);
    let mut o = open(&f, cx);
    o.choose("uptime", &[&web.id]);
    o.run();
    let spec = o.question();
    o.yes(&spec);
    let cancel = o.cancel_handle();
    assert!(!cancel.is_all_cancelled());
    let generation = o.dialog.read_with(o.cx, |d, _| d.generation);
    // The question first, then the runner.
    o.cx.update(|window, cx| {
        o.root.update(cx, |r, cx| {
            r.close_top_modal_for_test(window, cx);
            r.close_top_modal_for_test(window, cx);
        })
    });
    o.cx.run_until_parked();
    assert!(cancel.is_all_cancelled());
    o.dialog.read_with(o.cx, |d, _| {
        assert!(d.generation > generation && d.tasks.is_empty())
    });
}

#[gpui::test]
fn closing_the_window_cancels_the_run(cx: &mut TestAppContext) {
    let f = Fixture::new(cx);
    let web = f.bookmark("web", false);
    let mut o = open(&f, cx);
    o.choose("uptime", &[&web.id]);
    o.run();
    let spec = o.question();
    o.yes(&spec);
    let cancel = o.cancel_handle();
    o.cx.update(|_, cx| {
        o.root.update(cx, |r, cx| {
            r.shut_down_for_test(cx);
        })
    });
    assert!(cancel.is_all_cancelled());
}

#[gpui::test]
fn a_locked_vault_goes_to_unlock_and_asks_no_run_question(cx: &mut TestAppContext) {
    let f = Fixture::new(cx);
    let web = f.bookmark("web", false);
    let vault = f
        .store
        .vault()
        .with_params(nekoterm_store::crypto::KdfParams::weak_for_tests());
    vault.init("correct horse battery").expect("init");
    f.store
        .save_secret(
            &vault,
            &SecretKey::password(&web.id),
            &SecretString::new("hunter2-secret"),
            None,
        )
        .expect("save");
    vault.lock();
    f.store.vault().lock();
    let mut o = open(&f, cx);
    o.choose("uptime", &[&web.id]);
    o.run();
    assert!(
        matches!(o.asked.borrow().as_slice(), [DialogKind::Unlock { .. }]),
        "only the unlock dialog"
    );
    assert!(!o.started());
}

#[gpui::test]
fn a_watch_only_pane_opened_mid_run_stops_the_next_step(cx: &mut TestAppContext) {
    let f = Fixture::new(cx);
    let web = f.bookmark("web", false);
    let mut other = cx.clone();
    let mut o = open(&f, cx);
    o.choose("uptime", &[&web.id]);
    o.run();
    let spec = o.question();
    o.yes(&spec);

    let (second, second_cx) = other.add_window_view(Root::new_for_test);
    second_cx.run_until_parked();
    second_cx.update(|window, cx| {
        second.update(cx, |r, cx| r.watch_only_tab_for_test(&web.id, window, cx))
    });
    second_cx.run_until_parked();

    o.cx.update(|_, cx| {
        o.dialog.update(cx, |d, cx| {
            assert_eq!(
                d.answer(d.generation, &web.id, None, cx),
                Err(crate::multi_runner::WATCH_ONLY_REFUSAL)
            );
            d.cancel_run();
        })
    });
}

#[gpui::test]
fn a_finished_run_can_be_retried_and_shown_in_fleet_diff(cx: &mut TestAppContext) {
    let f = Fixture::new(cx);
    let web = f.bookmark("web", false);
    // Nothing listens there any more: the host fails at once.
    let mut gone = f.store.get_bookmark(&web.id).expect("bookmark");
    if let Session::Ssh(s) = &mut gone.session {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        s.port = listener.local_addr().expect("addr").port();
    }
    f.store.update_bookmark(&gone).expect("update");
    let mut o = open(&f, cx);
    o.choose("uptime", &[&web.id]);
    o.run();
    let spec = o.question();
    o.yes(&spec);
    o.wait(|d| d.run.as_ref().is_some_and(|r| r.finished));
    o.dialog.read_with(o.cx, |d, _| {
        let row = &d.run.as_ref().expect("run").rows[0];
        assert!(row.status.is_failed(), "{:?}", row.status);
    });

    o.cx.update(|_, cx| o.dialog.update(cx, |d, cx| d.open_in_fleet_diff(cx)));
    o.cx.run_until_parked();
    assert!(o.root.read_with(o.cx, |r, _| r.fleet_diff_shown_for_test()));

    let before = o.asked.borrow().len();
    o.cx.update(|_, cx| o.dialog.update(cx, |d, cx| d.retry_failed(cx)));
    o.wait(|d| !d.preparing);
    assert_eq!(o.asked.borrow().len(), before + 1, "a retry asks again");
    assert!(o.question().message.contains('1'));
}
