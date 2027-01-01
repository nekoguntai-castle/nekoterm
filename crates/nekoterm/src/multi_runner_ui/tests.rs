//! The dialog in a test window: what it asks, what stops a run, and what ends one.

use std::cell::RefCell;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::Ordering;

use gpui::{TestAppContext, VisualTestContext};
use nekoterm_core::ssh::{HostExecStatus, HostStage};
use nekoterm_store::env_label;
use nekoterm_store::secrets::{SecretKey, SecretString};
use nekoterm_store::{Bookmark, Session, Store};

use super::*;
use crate::app::Services;
use crate::connect::PlanDefaults;
use crate::multi_runner_connect::tests::{Behaviour, Seen, host_key, serve};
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

#[gpui::test]
fn the_controls_do_not_overlap_at_small_window_sizes(cx: &mut TestAppContext) {
    let f = Fixture::new(cx);
    let o = open(&f, cx);
    let minimum = (
        crate::window_hub::MIN_WINDOW_WIDTH,
        crate::window_hub::MIN_WINDOW_HEIGHT,
    );
    for (w, h) in [minimum, (1000.0, 640.0)] {
        o.cx.simulate_resize(gpui::size(gpui::px(w), gpui::px(h)));
        o.cx.run_until_parked();
        let mut at = |name: &'static str| {
            o.cx.debug_bounds(name)
                .unwrap_or_else(|| panic!("{name} is not drawn at {w}x{h}"))
        };
        let boxes = [
            at("multi-run-control-quick"),
            at("multi-run-control-parallel"),
            at("multi-run-control-limit"),
            at("multi-run-control-go"),
        ];
        for (i, a) in boxes.iter().enumerate() {
            for b in &boxes[i + 1..] {
                assert!(!a.intersects(b), "{w}x{h}: {a:?} and {b:?}");
            }
        }
        // A field never draws outside the box made for it.
        for (field, around) in [
            ("field-multi-run-parallel", boxes[1]),
            ("field-multi-run-limit", boxes[2]),
        ] {
            let b = at(field);
            assert!(
                b.left() >= around.left() && b.right() <= around.right(),
                "{w}x{h}: {field} {b:?} leaves {around:?}"
            );
        }
    }
}

#[gpui::test]
fn list_rows_fill_the_left_column(cx: &mut TestAppContext) {
    let f = Fixture::new(cx);
    let web = f.bookmark("a", false);
    let mut o = open(&f, cx);
    o.cx.simulate_resize(gpui::size(gpui::px(1000.0), gpui::px(640.0)));
    o.cx.run_until_parked();
    let width = |o: &mut Open, name: &'static str| {
        let b =
            o.cx.debug_bounds(name)
                .unwrap_or_else(|| panic!("{name} is not drawn"));
        f32::from(b.size.width)
    };
    assert_eq!(width(&mut o, "multi-run-host-row-0"), LEFT_WIDTH);
    o.choose("uptime", &[&web.id]);
    o.run();
    let spec = o.question();
    o.yes(&spec);
    o.wait(|d| d.run.is_some());
    // The question still covers the dialog; close it.
    o.cx.update(|window, cx| {
        o.root
            .update(cx, |r, cx| r.close_top_modal_for_test(window, cx))
    });
    o.cx.run_until_parked();
    assert_eq!(width(&mut o, "multi-run-result-row-0"), LEFT_WIDTH);
    o.cx.update(|_, cx| o.dialog.update(cx, |d, _| d.cancel_run()));
}

/// An in-process SSH server for the dialog's runs, known to `f`.
fn mock(f: &Fixture, b: Behaviour) -> (u16, Arc<Seen>) {
    let (port, seen) = nekoterm_core::ssh::runtime::handle()
        .expect("runtime")
        .block_on(serve(b));
    nekoterm_core::ssh::known_hosts::append(
        &f.known_hosts,
        "127.0.0.1",
        port,
        host_key().public_key(),
        false,
    )
    .expect("known_hosts");
    (port, seen)
}

fn at_port(f: &Fixture, title: &str, port: u16) -> Bookmark {
    let mut b = f.bookmark(title, false);
    if let Session::Ssh(s) = &mut b.session {
        s.port = port;
    }
    f.store.update_bookmark(&b).expect("update")
}

fn held() -> (Arc<tokio::sync::Semaphore>, Behaviour) {
    let hold = Arc::new(tokio::sync::Semaphore::new(0));
    let b = Behaviour {
        accept_none: true,
        hold: Some(hold.clone()),
        ..Behaviour::default()
    };
    (hold, b)
}

fn statuses(d: &MultiRunnerDialog) -> HashMap<String, HostExecStatus> {
    d.run.as_ref().map_or_else(HashMap::new, |r| {
        r.rows
            .iter()
            .map(|r| (r.host.id.clone(), r.status.clone()))
            .collect()
    })
}

#[gpui::test]
fn hiding_the_window_stops_nothing(cx: &mut TestAppContext) {
    let f = Fixture::new(cx);
    let (hold, b) = held();
    let (port, seen) = mock(&f, b);
    let web = at_port(&f, "web", port);
    let mut o = open(&f, cx);
    o.choose("uptime", &[&web.id]);
    o.run();
    let spec = o.question();
    o.yes(&spec);
    o.wait(|d| d.run.is_some());
    let cancel = o.cancel_handle();

    o.cx.update(|window, cx| {
        o.root
            .update(cx, |r, cx| r.close_to_tray_for_test(window, cx))
    });
    o.cx.run_until_parked();
    assert!(!cancel.is_all_cancelled());
    assert!(o.dialog.read_with(o.cx, |d, _| d.running()));

    // The checks before the command are still answered, and the run finishes.
    hold.add_permits(100);
    o.wait(|d| d.run.as_ref().is_some_and(|r| r.finished));
    o.dialog.read_with(o.cx, |d, _| {
        assert_eq!(statuses(d)[&web.id], HostExecStatus::Succeeded);
    });
    assert_eq!(seen.execs.load(Ordering::SeqCst), 1);
}

#[gpui::test]
fn no_command_goes_out_after_the_dialog_closed(cx: &mut TestAppContext) {
    let f = Fixture::new(cx);
    let (hold, b) = held();
    let (port, seen) = mock(&f, b);
    let web = at_port(&f, "web", port);
    let mut o = open(&f, cx);
    o.choose("uptime", &[&web.id]);
    o.run();
    let spec = o.question();
    o.yes(&spec);
    o.wait(|_| seen.attempts.load(Ordering::SeqCst) > 0);
    // The question first, then the dialog under it.
    o.cx.update(|window, cx| {
        o.root.update(cx, |r, cx| {
            r.close_top_modal_for_test(window, cx);
            r.close_top_modal_for_test(window, cx);
        })
    });
    o.cx.run_until_parked();
    hold.add_permits(100);
    for _ in 0..30 {
        std::thread::sleep(Duration::from_millis(10));
        o.cx.run_until_parked();
    }
    assert_eq!(seen.execs.load(Ordering::SeqCst), 0);
    o.dialog.read_with(o.cx, |d, _| {
        assert!(!d.running(), "never left in running");
        assert!(d.run.as_ref().is_some_and(|r| r.finished));
    });
}

#[gpui::test]
fn reports_of_a_first_run_do_not_touch_the_second(cx: &mut TestAppContext) {
    let f = Fixture::new(cx);
    let (_hold, b) = held();
    let (port, _seen) = mock(&f, b);
    let web = at_port(&f, "web", port);
    let mut o = open(&f, cx);
    o.choose("uptime", &[&web.id]);
    o.run();
    let spec = o.question();
    o.yes(&spec);
    o.wait(|d| d.run.is_some());
    let first = o.dialog.read_with(o.cx, |d, _| d.generation);
    o.cx.update(|_, cx| o.dialog.update(cx, |d, _| d.cancel_run()));
    o.wait(|d| d.run.as_ref().is_some_and(|r| r.finished));

    o.run();
    let spec = o.question();
    o.yes(&spec);
    o.wait(|d| {
        d.run
            .as_ref()
            .is_some_and(|r| !r.finished && r.rows[0].status == HostExecStatus::Connecting)
    });
    let id = web.id.clone();
    o.cx.update(|_, cx| {
        o.dialog.update(cx, |d, cx| {
            let target = MultiExecTarget {
                host_id: id.clone(),
                label: "web".into(),
                destination: String::new(),
                env_badge: None,
            };
            let late = HostExecProgress::Finished {
                index: 0,
                host_id: id.clone(),
                outcome: Box::new(HostExecOutcome::error(&target, "late", 1)),
            };
            d.progressed(first, late, cx);
            d.touched(first, id.clone(), true, cx);
            d.finish(first, cx);
            let run = d.run.as_ref().expect("run");
            assert!(!run.finished && run.rows[0].outcome.is_none() && run.touching.is_empty());
            let now = d.generation;
            d.touched(now, id.clone(), true, cx);
            assert!(d.run.as_ref().expect("run").touching.contains(&id));
            d.cancel_run();
        })
    });
}

#[gpui::test]
fn a_retry_after_a_partial_failure_names_where_the_command_had_started(cx: &mut TestAppContext) {
    let f = Fixture::new(cx);
    let (ok_port, ok_seen) = mock(
        &f,
        Behaviour {
            accept_none: true,
            ..Behaviour::default()
        },
    );
    let (hang_port, _) = mock(
        &f,
        Behaviour {
            accept_none: true,
            hang: true,
            ..Behaviour::default()
        },
    );
    let gone_port = {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.local_addr().expect("addr").port()
    };
    let good = at_port(&f, "good", ok_port);
    let hang = at_port(&f, "hang", hang_port);
    let gone = at_port(&f, "gone", gone_port);
    let mut o = open(&f, cx);
    o.cx.update(|_, cx| {
        o.dialog.update(cx, |d, cx| {
            d.limit.update(cx, |f, cx| f.set_text("2", cx));
        })
    });
    o.choose("uptime", &[&good.id, &hang.id, &gone.id]);
    o.run();
    let spec = o.question();
    o.yes(&spec);
    o.wait(|d| d.run.as_ref().is_some_and(|r| r.finished));
    o.dialog.read_with(o.cx, |d, _| {
        let s = statuses(d);
        assert_eq!(s[&good.id], HostExecStatus::Succeeded);
        assert_eq!(s[&hang.id], HostExecStatus::TimedOut);
        assert!(s[&gone.id].is_failed());
        let run = d.run.as_ref().expect("run");
        let row = run.rows.iter().find(|r| r.host.id == hang.id).expect("row");
        assert_eq!(row.label(), "Timed out (may still be running)");
    });

    o.cx.update(|_, cx| o.dialog.update(cx, |d, cx| d.retry_failed(cx)));
    o.cx.run_until_parked();
    o.wait(|d| !d.preparing);
    let spec = o.question();
    assert!(
        spec.message.contains("already started on: hang."),
        "{}",
        spec.message
    );
    let mut expected = vec![hang.id.clone(), gone.id.clone()];
    expected.sort();
    o.dialog.read_with(o.cx, |d, _| {
        let mut ids = d.selection.in_order(&d.rows);
        ids.sort();
        assert_eq!(ids, expected);
    });
    assert_eq!(ok_seen.execs.load(Ordering::SeqCst), 1);
}

#[gpui::test]
fn prod_from_a_folder_counts_and_is_seen_when_it_is_marked_later(cx: &mut TestAppContext) {
    let f = Fixture::new(cx);
    let folder = f.store.create_group("work", None).expect("group");
    let mut web = f.bookmark("web", false);
    web.group_id = Some(folder.id.clone());
    let web = f.store.update_bookmark(&web).expect("update");
    let mut o = open(&f, cx);

    o.choose("uptime", &[&web.id]);
    o.run();
    let spec = o.question();
    assert!(!spec.danger);
    f.store
        .set_group_env_label(&folder.id, Some(env_label::PRODUCTION))
        .expect("label");
    o.yes(&spec);
    o.wait(|d| !d.preparing);
    assert!(!o.started());
    assert!(o.notice().contains("Production"), "{}", o.notice());

    o.run();
    assert!(o.question().danger, "inherited from the folder");
}

#[gpui::test]
fn a_vault_locked_during_a_run_fails_the_hosts_that_need_it(cx: &mut TestAppContext) {
    let f = Fixture::new(cx);
    let (hold_open, open_server) = held();
    let (open_port, _) = mock(&f, open_server);
    let (hold_saved, mut saved_server) = held();
    saved_server.accept_none = false;
    saved_server.password = Some("hunter2-secret");
    let (saved_port, saved_seen) = mock(&f, saved_server);
    let plain = at_port(&f, "plain", open_port);
    let saved = at_port(&f, "saved", saved_port);
    let vault = f
        .store
        .vault()
        .with_params(nekoterm_store::crypto::KdfParams::weak_for_tests());
    vault.init("correct horse battery").expect("init");
    f.store
        .save_secret(
            &vault,
            &SecretKey::password(&saved.id),
            &SecretString::new("hunter2-secret"),
            None,
        )
        .expect("save");
    let mut o = open(&f, cx);
    // One at a time: one of them is still queued when the vault locks.
    o.cx.update(|_, cx| {
        o.dialog.update(cx, |d, cx| {
            d.parallel.update(cx, |f, cx| f.set_text("1", cx));
        })
    });
    o.choose("uptime", &[&plain.id, &saved.id]);
    o.run();
    let spec = o.question();
    o.yes(&spec);
    o.wait(|d| {
        statuses(d)
            .values()
            .any(|s| *s == HostExecStatus::Connecting)
    });
    vault.lock();
    f.store.vault().lock();
    hold_open.add_permits(100);
    hold_saved.add_permits(100);
    o.wait(|d| d.run.as_ref().is_some_and(|r| r.finished));
    o.dialog.read_with(o.cx, |d, _| {
        let s = statuses(d);
        assert_eq!(s[&plain.id], HostExecStatus::Succeeded);
        assert_eq!(
            s[&saved.id],
            HostExecStatus::Error(crate::multi_runner_connect::LOCKED_REFUSAL.to_string())
        );
    });
    assert_eq!(saved_seen.execs.load(Ordering::SeqCst), 0);
}

#[gpui::test]
fn watch_only_turned_off_again_is_forgotten(cx: &mut TestAppContext) {
    let f = Fixture::new(cx);
    let web = f.bookmark("web", false);
    let db = f.bookmark("db", false);
    let (second, second_cx) = cx.add_window_view(Root::new_for_test);
    second_cx.run_until_parked();
    second_cx.update(|window, cx| {
        second.update(cx, |r, cx| r.watch_only_tab_for_test(&db.id, window, cx))
    });
    second_cx.run_until_parked();
    let second_window = second_cx.update(|window, _| window.window_handle());
    let mut other = cx.clone();
    let mut o = open(&f, cx);
    o.choose("uptime", &[&web.id, &db.id]);
    o.run();
    let spec = o.question();
    assert!(spec.message.contains("Watch only"), "{}", spec.message);
    o.dialog.read_with(o.cx, |d, _| {
        assert!(d.watched.contains(&db.id));
        assert!(d.selection.contains(&db.id), "drawn as it is selected");
    });
    o.cx.update(|window, cx| {
        o.root
            .update(cx, |r, cx| r.close_top_modal_for_test(window, cx))
    });
    o.cx.run_until_parked();

    other
        .update_window(second_window, |_, window, cx| {
            second.update(cx, |r, cx| r.toggle_watch_only_for_test(window, cx))
        })
        .expect("second window");
    o.run();
    let spec = o.question();
    assert!(!spec.message.contains("Watch only"), "{}", spec.message);
    o.dialog
        .read_with(o.cx, |d, _| assert!(d.watched.is_empty()));
}

#[gpui::test]
fn only_a_quick_commands_own_values_must_be_filled_in(cx: &mut TestAppContext) {
    let f = Fixture::new(cx);
    let web = f.bookmark("web", false);
    let mut o = open(&f, cx);
    o.cx.update(|_, cx| {
        o.dialog
            .update(cx, |d, _| d.quick_text = "restart {{service}}".into())
    });
    o.choose("restart {{service}}", &[&web.id]);
    o.run();
    assert!(o.notice().contains("Fill in"), "{}", o.notice());
    o.choose("docker ps --format '{{.Names}}'", &[&web.id]);
    o.run();
    assert!(o.question().message.contains("1 host"));
}

#[gpui::test]
fn a_comparison_made_for_another_host_is_never_shown(cx: &mut TestAppContext) {
    let f = Fixture::new(cx);
    let web = f.bookmark("web", false);
    let mut o = open(&f, cx);
    o.choose("uptime", &[&web.id]);
    o.run();
    let spec = o.question();
    o.yes(&spec);
    o.wait(|d| d.run.is_some());
    o.cx.update(|_, cx| o.dialog.update(cx, |d, _| d.cancel_run()));
    o.wait(|d| d.run.as_ref().is_some_and(|r| r.finished));
    // Everything the right-hand side shows along the way, not only what it ends with.
    let seen: Rc<RefCell<Vec<String>>> = Rc::default();
    let record = seen.clone();
    o.cx.update(|_, cx| {
        cx.observe(&o.dialog, move |d, cx| {
            if let Some(s) = &d.read(cx).shown {
                record.borrow_mut().extend(s.lines.iter().cloned());
            }
        })
        .detach();
    });
    o.cx.update(|_, cx| {
        o.dialog.update(cx, |d, cx| {
            let finished = crate::multi_runner::tests::finished;
            d.run.as_mut().expect("run").rows = vec![
                finished("a", "one\n", 0),
                finished("b", "two\n", 0),
                finished("c", "three\n", 0),
            ];
            d.view = View::Diff;
            d.baseline = Some(0);
            d.selected_result = 1;
            d.viewed(cx);
            assert!(d.shown.is_none(), "nothing is compared on the UI thread");
            d.selected_result = 2;
            d.viewed(cx);
        })
    });
    o.wait(|d| !d.comparing && d.shown.is_some());
    o.dialog.read_with(o.cx, |d, _| {
        let lines = &d.shown.as_ref().expect("shown").lines;
        assert!(lines.iter().any(|l| l == "+three"), "{lines:?}");
    });
    let seen = seen.borrow();
    assert!(seen.iter().any(|l| l == "+three"), "{seen:?}");
    assert!(!seen.iter().any(|l| l == "+two"), "{seen:?}");
}

fn close_question(o: &mut Open) {
    o.cx.update(|window, cx| {
        o.root
            .update(cx, |r, cx| r.close_top_modal_for_test(window, cx))
    });
    o.cx.run_until_parked();
}

#[gpui::test]
fn a_command_of_unknown_end_is_remembered_across_runs(cx: &mut TestAppContext) {
    let f = Fixture::new(cx);
    let (hang_port, _) = mock(
        &f,
        Behaviour {
            accept_none: true,
            hang: true,
            ..Behaviour::default()
        },
    );
    let hang = at_port(&f, "hang", hang_port);
    let mut o = open(&f, cx);
    o.cx.update(|_, cx| {
        o.dialog.update(cx, |d, cx| {
            d.limit.update(cx, |f, cx| f.set_text("1", cx));
        })
    });
    o.choose("uptime", &[&hang.id]);
    o.run();
    let spec = o.question();
    assert!(!spec.message.contains("already started"));
    o.yes(&spec);
    o.wait(|d| d.run.as_ref().is_some_and(|r| r.finished));
    close_question(&mut o);
    o.cx.update(|_, cx| o.dialog.update(cx, |d, cx| d.back_to_hosts(cx)));
    o.cx.run_until_parked();

    // Another command has not started anywhere.
    o.choose("df", &[&hang.id]);
    o.run();
    assert!(!o.question().message.contains("already started"));
    close_question(&mut o);
    o.choose("uptime", &[&hang.id]);
    o.run();
    let message = o.question().message;
    assert!(message.contains("already started on: hang."), "{message}");
    close_question(&mut o);

    // A later run's exit status says nothing about how the earlier one ended.
    o.cx.update(|_, cx| {
        o.dialog.update(cx, |d, _| {
            let row = crate::multi_runner::tests::finished(&hang.id, "", 100);
            d.unreported
                .note("uptime", &hang.id, row.outcome.as_deref().expect("outcome"));
        })
    });
    o.run();
    let message = o.question().message;
    assert!(message.contains("already started on: hang."), "{message}");
}

#[gpui::test]
fn run_waits_while_results_are_being_copied(cx: &mut TestAppContext) {
    let f = Fixture::new(cx);
    let (port, _) = mock(
        &f,
        Behaviour {
            accept_none: true,
            ..Behaviour::default()
        },
    );
    let web = at_port(&f, "web", port);
    let mut o = open(&f, cx);
    o.choose("uptime", &[&web.id]);
    o.run();
    let spec = o.question();
    o.yes(&spec);
    o.wait(|d| d.run.as_ref().is_some_and(|r| r.finished));
    close_question(&mut o);

    for copy in [true, false] {
        o.cx.update(|_, cx| {
            o.dialog.update(cx, |d, cx| {
                d.say("", cx);
                if copy {
                    d.copy(cx);
                } else {
                    d.open_in_fleet_diff(cx);
                }
                // Pressed before the copy is ready.
                d.retry_failed(cx);
                d.run_clicked(cx);
                assert!(d.busy() && !d.preparing, "Run waits");
            })
        });
        o.wait(|d| d.handing == 0);
        assert!(!o.dialog.read_with(o.cx, |d, _| d.busy()));
        if copy {
            assert_eq!(o.notice(), "Copied.");
        }
    }
    assert!(
        o.cx.update(|_, cx| cx.read_from_clipboard())
            .and_then(|c| c.text())
            .is_some_and(|t| t.contains("uptime"))
    );
}

#[gpui::test]
fn hosts_are_asked_run_and_listed_in_the_order_of_the_host_list(cx: &mut TestAppContext) {
    let f = Fixture::new(cx);
    let (port, _) = mock(
        &f,
        Behaviour {
            accept_none: true,
            ..Behaviour::default()
        },
    );
    // Ids are random: eight of them are all but certain not to sort like the list.
    let all: Vec<Bookmark> = (0..8)
        .map(|i| at_port(&f, &format!("h{i}"), port))
        .collect();
    // One that cannot run keeps its place among the others.
    let mut broken = all[3].clone();
    if let Session::Ssh(s) = &mut broken.session {
        s.jump_chain = vec![nekoterm_store::model::JumpHost::Bookmark {
            bookmark_id: "gone".into(),
        }];
    }
    f.store.update_bookmark(&broken).expect("update");
    let mut o = open(&f, cx);
    let listed: Vec<String> = o.dialog.read_with(o.cx, |d, _| {
        d.rows.iter().map(|r| r.title.clone()).collect()
    });
    let ids: Vec<&str> = all.iter().map(|b| b.id.as_str()).collect();
    o.choose("uptime", &ids);
    o.run();
    let spec = o.question();
    let asked: Vec<String> = spec
        .details
        .iter()
        .filter(|d| d.label == "Host")
        .map(|d| d.text.split(' ').next().unwrap_or_default().to_string())
        .collect();
    let mut runnable = listed.clone();
    runnable.retain(|t| t != "h3");
    assert_eq!(asked, runnable);
    o.yes(&spec);
    o.wait(|d| d.run.as_ref().is_some_and(|r| r.finished));
    o.dialog.read_with(o.cx, |d, _| {
        let run = d.run.as_ref().expect("run");
        let results: Vec<&str> = run.rows.iter().map(|r| r.host.label.as_str()).collect();
        assert_eq!(results, listed);
    });
}

#[gpui::test]
fn a_retry_names_a_host_that_closed_without_a_status(cx: &mut TestAppContext) {
    let f = Fixture::new(cx);
    let (port, _) = mock(
        &f,
        Behaviour {
            accept_none: true,
            no_status: true,
            ..Behaviour::default()
        },
    );
    let quiet = at_port(&f, "quiet", port);
    let mut o = open(&f, cx);
    o.choose("reboot", &[&quiet.id]);
    o.run();
    let spec = o.question();
    o.yes(&spec);
    o.wait(|d| d.run.as_ref().is_some_and(|r| r.finished));
    close_question(&mut o);
    o.cx.update(|_, cx| o.dialog.update(cx, |d, cx| d.retry_failed(cx)));
    o.cx.run_until_parked();
    o.wait(|d| !d.preparing);
    let message = o.question().message;
    assert!(message.contains("was sent before to: quiet."), "{message}");
    assert!(!message.contains("already started"), "{message}");
}

/// Which of the footer's buttons are drawn disabled.
fn disabled(o: &mut Open) -> Vec<&'static str> {
    o.cx.update(|_, cx| o.dialog.update(cx, |_, cx| cx.notify()));
    o.cx.run_until_parked();
    [
        "disabled-multi-run-back",
        "disabled-multi-run-copy",
        "disabled-multi-run-fleet",
    ]
    .into_iter()
    .filter(|name| o.cx.debug_bounds(name).is_some())
    .collect()
}

/// A finished run with no question over it.
fn finished_run<'a>(f: &Fixture, cx: &'a mut TestAppContext) -> Open<'a> {
    let (port, _) = mock(
        f,
        Behaviour {
            accept_none: true,
            ..Behaviour::default()
        },
    );
    let web = at_port(f, "web", port);
    let mut o = open(f, cx);
    o.choose("uptime", &[&web.id]);
    o.run();
    let spec = o.question();
    o.yes(&spec);
    o.wait(|d| d.run.as_ref().is_some_and(|r| r.finished));
    close_question(&mut o);
    o
}

#[gpui::test]
fn back_to_hosts_looks_disabled_while_it_would_do_nothing(cx: &mut TestAppContext) {
    let f = Fixture::new(cx);
    let mut o = finished_run(&f, cx);
    assert!(disabled(&mut o).is_empty());
    o.cx.update(|_, cx| o.dialog.update(cx, |d, _| d.handing = 1));
    assert_eq!(disabled(&mut o), ["disabled-multi-run-back"]);
}

#[gpui::test]
fn nothing_is_copied_or_handed_over_while_a_run_is_being_checked(cx: &mut TestAppContext) {
    let f = Fixture::new(cx);
    let mut o = finished_run(&f, cx);
    o.cx.update(|_, cx| {
        o.dialog.update(cx, |d, cx| {
            d.preparing = true;
            d.copy(cx);
            d.open_in_fleet_diff(cx);
            assert_eq!(d.handing, 0);
        })
    });
    assert_eq!(
        disabled(&mut o),
        [
            "disabled-multi-run-back",
            "disabled-multi-run-copy",
            "disabled-multi-run-fleet",
        ]
    );
}

#[gpui::test]
fn a_confirmed_run_that_cannot_start_says_so(cx: &mut TestAppContext) {
    let f = Fixture::new(cx);
    let web = f.bookmark("web", false);
    let mut o = open(&f, cx);
    o.choose("uptime", &[&web.id]);
    o.run();
    let spec = o.question();
    o.cx.update(|_, cx| o.dialog.update(cx, |d, _| d.handing = 1));
    let then = spec.then.clone();
    o.cx.update(|window, cx| then(window, cx));
    o.cx.run_until_parked();
    assert!(!o.started());
    assert!(o.notice().starts_with("Not started"), "{}", o.notice());
}
