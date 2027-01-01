use super::*;
use crate::route_identity::RouteIdentity;

fn run(log: &mut SessionFlightLog, seq: u64, command: &str, exit: i32, output: &str) -> u64 {
    log.apply_mark(
        1,
        FlightMark::Started {
            seq,
            command: Some(command.into()),
            hidden: false,
        },
        10,
    );
    log.apply_mark(
        1,
        FlightMark::Finished {
            seq,
            exit: Some(exit),
            duration_ms: Some(5),
            output: Some(output.into()),
            truncated: false,
            hidden: false,
        },
        11,
    );
    log.events().next_back().unwrap().id
}

fn command(log: &SessionFlightLog, id: u64) -> &CommandEvent {
    match &log.event(id).unwrap().kind {
        EventKind::Command(c) => c,
        other => panic!("not a command: {other:?}"),
    }
}

fn stamp(connection: &str) -> ConnectionStamp {
    ConnectionStamp {
        route: RouteIdentity::for_test(Some("SHA256:key")),
        connection: connection.into(),
    }
}

fn edit_record(len: usize) -> FileRecord {
    let mut r = FileRecord::new(FileOp::InlineEdit, "/etc/app.conf");
    r.undo = Some(UndoRecord {
        stamp: stamp("a@h:22"),
        hook: UndoHook::Edit {
            path: RemotePath::from("/etc/app.conf"),
            prior: UndoBytes(Arc::new(Zeroizing::new(vec![b'q'; len]))),
            post_sha256: [0; 32],
            post_size: 1,
        },
    });
    r
}

#[test]
fn events_and_texts_stay_within_the_bounds() {
    let mut log = SessionFlightLog::default();
    for i in 0..(MAX_EVENTS + 20) {
        assert!(log.record_note(&format!("note {i}"), 1));
    }
    assert_eq!(log.len(), MAX_EVENTS);
    assert!(log.events().next().unwrap().summary().ends_with("20"));

    let long = "x ".repeat(MAX_COMMAND_CHARS);
    let output = "line\n".repeat(MAX_EXCERPT_LINES * 2);
    let id = run(&mut log, 1, &long, 0, &output);
    let c = command(&log, id);
    assert_eq!(c.command.chars().count(), MAX_COMMAND_CHARS);
    assert!(!c.exact, "a cut command is not exact");
    assert!(c.truncated);
    assert_eq!(
        c.output.as_ref().unwrap().lines().count(),
        MAX_EXCERPT_LINES
    );

    let id = run(&mut log, 2, "cat", 0, &"é".repeat(MAX_EXCERPT_BYTES));
    let c = command(&log, id);
    assert!(c.truncated);
    assert!(c.output.as_ref().unwrap().len() <= MAX_EXCERPT_BYTES);

    log.record_note(&"n".repeat(MAX_NOTE_CHARS * 3), 1);
    let last = log.events().next_back().unwrap().summary();
    assert_eq!(last.chars().count(), MAX_NOTE_CHARS);
}

#[test]
fn text_is_scrubbed_and_sanitized_when_it_is_stored() {
    let mut log = SessionFlightLog::default();
    let id = run(
        &mut log,
        1,
        "export PASSWORD=hunter2secret",
        0,
        "\x1b[31mtoken=abcdef123456\u{202e}\x1b[0m",
    );
    let c = command(&log, id);
    assert!(!c.command.contains("hunter2secret"), "{}", c.command);
    assert!(!c.exact);
    let out = c.output.clone().unwrap_or_default();
    assert!(!out.contains("abcdef123456"), "{out}");
    assert!(
        !out.contains('\x1b') && !out.contains('\u{202e}'),
        "{out:?}"
    );

    log.record_note("password=topsecretvalue", 1);
    log.record_session(SessionEventKind::AiCommand, "run: api_key=zzzzzzzz9999", 1);
    let mut file = FileRecord::new(FileOp::Rename, "secret=qqqqqqqq1111");
    file.error = Some("token=eeeeeeee2222".into());
    log.record_file(file, 1);
    let all: String = log.events().map(Event::detail).collect();
    for secret in [
        "topsecretvalue",
        "zzzzzzzz9999",
        "qqqqqqqq1111",
        "eeeeeeee2222",
    ] {
        assert!(!all.contains(secret), "{secret} in {all}");
    }
}

#[test]
fn hidden_input_is_never_stored_or_exported() {
    let mut log = SessionFlightLog::default();
    // Hidden from the start.
    log.apply_mark(
        1,
        FlightMark::Started {
            seq: 1,
            command: Some("sesame".into()),
            hidden: true,
        },
        1,
    );
    log.apply_mark(
        1,
        FlightMark::Finished {
            seq: 1,
            exit: Some(0),
            duration_ms: None,
            output: Some("sesame-output".into()),
            truncated: false,
            hidden: false,
        },
        2,
    );
    // Hidden only when it ended: what was captured at the start goes too.
    log.apply_mark(
        1,
        FlightMark::Started {
            seq: 2,
            command: Some("sesame".into()),
            hidden: false,
        },
        3,
    );
    log.apply_mark(
        1,
        FlightMark::Finished {
            seq: 2,
            exit: Some(0),
            duration_ms: None,
            output: Some("sesame-output".into()),
            truncated: false,
            hidden: true,
        },
        4,
    );
    let ids: Vec<u64> = log.events().map(|e| e.id).collect();
    for id in &ids {
        assert!(!log.event(*id).unwrap().runbook_eligible());
        assert!(log.runbook(&[*id], false).is_err());
        assert!(!log.event(*id).unwrap().detail().contains("sesame"));
    }
    let text = log.markdown(&ExportContext::default(), 5);
    assert!(!text.contains("sesame"), "{text}");
    assert!(text.contains(HIDDEN_COMMAND));
}

#[test]
fn filters_pick_by_kind_failure_and_text() {
    let mut log = SessionFlightLog::default();
    run(&mut log, 1, "ls", 0, "Alpha");
    run(&mut log, 2, "false", 1, "");
    log.record_file(FileRecord::new(FileOp::Upload, "/srv/a"), 1);
    log.record_session(SessionEventKind::Disconnected, "", 1);
    log.record_note("check alpha", 1);
    let count = |f: &Filter| log.events().filter(|e| f.matches(e)).count();
    assert_eq!(count(&Filter::default()), 5);
    for (kind, n) in [
        (KindFilter::Commands, 2),
        (KindFilter::Files, 1),
        (KindFilter::Events, 1),
        (KindFilter::Notes, 1),
    ] {
        let f = Filter {
            kind,
            ..Default::default()
        };
        assert_eq!(count(&f), n, "{kind:?}");
    }
    let failed = Filter {
        failed_only: true,
        ..Default::default()
    };
    assert_eq!(count(&failed), 2);
    let query = Filter {
        query: " ALPHA ".into(),
        ..Default::default()
    };
    assert_eq!(count(&query), 2);
}

#[test]
fn connect_events_are_recorded_once_per_change() {
    let mut log = SessionFlightLog::default();
    log.connected(1);
    log.connected(2);
    log.apply_mark(
        1,
        FlightMark::Started {
            seq: 1,
            command: Some("sleep 9".into()),
            hidden: false,
        },
        3,
    );
    log.disconnected(4);
    log.disconnected(5);
    log.connected(6);
    let lines: Vec<String> = log.events().map(Event::summary).collect();
    assert_eq!(
        lines,
        ["Connected", "sleep 9", "Disconnected", "Reconnected"]
    );
    assert!(log.events().all(|e| !e.detail().contains("Running")));
}

#[test]
fn undo_works_once_cannot_start_twice_and_a_failure_keeps_it() {
    let mut log = SessionFlightLog::default();
    let id = log.record_file(edit_record(10), 1);
    assert!(log.begin_undo(id).is_some());
    assert!(log.begin_undo(id).is_none(), "running");
    assert!(log.undo_record(id).is_none());
    log.finish_undo(id, Err("no".into()), 2);
    assert_eq!(log.event(id).unwrap().undo_status(), UndoStatus::Ready);
    assert_eq!(log.undo_bytes(), 10);
    assert!(log.events().next_back().unwrap().failed());

    assert!(log.begin_undo(id).is_some());
    log.finish_undo(id, Ok(()), 3);
    assert_eq!(log.event(id).unwrap().undo_status(), UndoStatus::Done);
    assert!(log.begin_undo(id).is_none());
    assert_eq!(log.undo_bytes(), 0);
    // A second finish changes nothing.
    let len = log.len();
    log.finish_undo(id, Ok(()), 4);
    assert_eq!(log.len(), len);
}

#[test]
fn undo_snapshots_stay_within_count_and_byte_budgets() {
    let mut log = SessionFlightLog::default();
    let first = log.record_file(edit_record(MAX_UNDO_FILE_BYTES), 1);
    for _ in 0..8 {
        log.record_file(edit_record(MAX_UNDO_FILE_BYTES), 1);
    }
    assert!(log.undo_bytes() <= MAX_UNDO_TOTAL_BYTES);
    assert_eq!(log.event(first).unwrap().undo_status(), UndoStatus::Dropped);

    let big = log.record_file(edit_record(MAX_UNDO_FILE_BYTES + 1), 1);
    assert_eq!(log.event(big).unwrap().undo_status(), UndoStatus::Dropped);

    let mut log = SessionFlightLog::default();
    for _ in 0..(MAX_UNDO_SNAPSHOTS + 4) {
        log.record_file(edit_record(1), 1);
    }
    let ready = log
        .events()
        .filter(|e| e.undo_status() == UndoStatus::Ready)
        .count();
    assert_eq!(ready, MAX_UNDO_SNAPSHOTS);
    assert_eq!(log.undo_bytes(), MAX_UNDO_SNAPSHOTS);
}

#[test]
fn evicted_and_cleared_events_free_their_undo_bytes() {
    let mut log = SessionFlightLog::default();
    log.record_file(edit_record(1000), 1);
    assert_eq!(log.undo_bytes(), 1000);
    for _ in 0..MAX_EVENTS {
        log.record_note("later", 2);
    }
    assert_eq!(log.undo_bytes(), 0);
    log.record_file(edit_record(1000), 1);
    log.clear();
    assert_eq!(log.undo_bytes(), 0);
    assert!(log.is_empty());
}

#[test]
fn debug_output_holds_no_file_contents_or_text() {
    let mut log = SessionFlightLog::default();
    log.record_note("private words", 1);
    let record = edit_record(8).undo.unwrap();
    let shown = format!("{record:?} {log:?} {:?}", edit_record(8));
    assert!(!shown.contains("private words"), "{shown}");
    assert!(
        !shown.contains("113, 113") && !shown.contains("qqqq"),
        "{shown}"
    );
}

#[test]
fn an_undo_belongs_to_one_connection() {
    let a = stamp("a@h:22");
    assert!(a.same_as(&stamp("a@h:22")));
    assert!(!a.same_as(&stamp("b@h:22")), "another user");
    let mut other_key = stamp("a@h:22");
    other_key.route = RouteIdentity::for_test(Some("SHA256:other"));
    assert!(!a.same_as(&other_key), "another server");
    let mut unknown = stamp("a@h:22");
    unknown.route = RouteIdentity::for_test(None);
    assert!(!unknown.same_as(&unknown.clone()), "no key, no proof");
}

#[test]
fn a_private_export_leaves_out_the_host_and_offers_no_quick_command() {
    let mut log = SessionFlightLog::default();
    let id = run(&mut log, 1, "ping DB.example.org", 0, "db.example.org ok");
    log.record_note("on db.example.org", 1);
    let ctx = ExportContext {
        label: "db.example.org".into(),
        private: true,
        hosts: vec!["db.example.org".into()],
    };
    let text = log.markdown(&ctx, 1);
    assert!(
        !text.to_ascii_lowercase().contains("db.example.org"),
        "{text}"
    );
    assert!(text.contains("Private tab") && text.contains("[host]"));
    assert!(log.runbook(&[id], true).is_err());
}

#[test]
fn a_fence_cannot_be_closed_by_the_output() {
    let mut log = SessionFlightLog::default();
    run(&mut log, 1, "cat readme", 0, "```\n# not a heading\n````");
    let text = log.markdown(&ExportContext::default(), 1);
    assert!(text.contains("`````text\n```"), "{text}");
}

#[test]
fn a_runbook_is_the_successful_commands_and_saves_as_a_quick_command() {
    let mut log = SessionFlightLog::default();
    let a = run(&mut log, 1, "cd /srv", 0, "");
    let bad = run(&mut log, 2, "false", 1, "");
    let b = run(&mut log, 3, "make", 0, "");
    assert!(log.runbook(&[a, bad], false).is_err());
    assert!(log.runbook(&[], false).is_err());
    let text = log.runbook(&[b, a], false).unwrap();
    assert_eq!(text, "cd /srv\nmake");
    let store = nekoterm_store::Store::open_in_memory().unwrap();
    let saved = store
        .create_quick_command(&nekoterm_store::quick_commands::QuickCommandInput {
            name: "Runbook".into(),
            text: text.clone(),
            enter: true,
            description: String::new(),
            folder: String::new(),
            bookmark_id: None,
        })
        .unwrap();
    assert_eq!(saved.text, text);
}

/// Memory only: the recorder's code has nothing that serializes or logs, and its one write to
/// disk is the export the user asked for.
#[test]
fn the_recorder_has_no_way_to_storage_or_logs() {
    let sources = [
        include_str!("flight_recorder.rs"),
        include_str!("flight_recorder_panel.rs"),
        include_str!("root/flight.rs"),
        include_str!("files/flight_undo.rs")
            .split("#[cfg(all(test")
            .next()
            .unwrap_or_default(),
    ];
    for source in sources {
        for banned in [
            "Serialize",
            "serde",
            "log::",
            "tracing::",
            "println!",
            "eprintln!",
            "dbg!",
        ] {
            let used = source
                .lines()
                .any(|l| !l.trim_start().starts_with("//") && l.contains(banned));
            assert!(!used, "{banned}");
        }
    }
    let writes: usize = sources.iter().map(|s| s.matches("fs::write").count()).sum();
    assert_eq!(writes, 1, "the export");
}

#[test]
fn file_work_never_pushes_out_commands_notes_or_waiting_undos() {
    let mut log = SessionFlightLog::default();
    let command = run(&mut log, 1, "make", 0, "done");
    log.record_note("keep me", 1);
    let undo = log.record_file(edit_record(8), 1);
    for i in 0..(MAX_EVENTS * 2) {
        log.record_file(FileRecord::new(FileOp::Upload, format!("/srv/{i}")), 2);
    }
    assert_eq!(log.len(), MAX_FILE_EVENTS + 2);
    assert!(log.event(command).is_some() && log.undo_record(undo).is_some());
    // A full timeline makes room for a file among the files.
    while log.len() < MAX_EVENTS {
        log.record_note("n", 3);
    }
    log.record_file(FileRecord::new(FileOp::Upload, "/last"), 4);
    assert!(log.event(command).is_some() && log.undo_record(undo).is_some());
}

#[test]
fn an_undo_is_recorded_even_when_its_event_is_cleared_while_it_runs() {
    let mut log = SessionFlightLog::default();
    let id = log.record_file(edit_record(8), 1);
    assert!(log.begin_undo(id).is_some());
    log.clear();
    log.finish_undo(id, Err("Denied.".into()), 2);
    let e = log.events().next_back().unwrap();
    assert!(e.failed());
    assert!(e.summary().contains("/etc/app.conf"), "{}", e.summary());
    // Once.
    log.finish_undo(id, Ok(()), 3);
    assert_eq!(log.len(), 1);
}

#[test]
fn the_link_state_does_not_depend_on_the_events_kept() {
    let mut log = SessionFlightLog::default();
    log.connected(1);
    log.clear();
    log.connected(2);
    assert_eq!(log.len(), 0, "still connected");
    log.disconnected(3);
    log.clear();
    log.connected(4);
    assert_eq!(log.events().next().unwrap().summary(), "Reconnected");
}

#[test]
fn a_private_export_also_leaves_out_the_short_name_and_the_address() {
    let context = ExportContext {
        label: "Private tab".into(),
        private: true,
        hosts: vec!["db7.corp.example".into(), "10.1.2.3".into()],
    };
    assert_eq!(
        context.redact("ssh DB7 && ping 10.1.2.3; cat db7.log; echo db70 xdb7 db7-old 10"),
        "ssh [host] && ping [host]; cat [host].log; echo db70 xdb7 db7-old 10"
    );
}

#[test]
fn a_command_with_a_password_argument_is_not_offered_as_a_quick_command() {
    let mut log = SessionFlightLog::default();
    let id = run(&mut log, 1, "mysql -psecret db", 0, "");
    let c = command(&log, id);
    assert_eq!(c.command, "mysql -p[REDACTED] db");
    assert!(!log.event(id).unwrap().runbook_eligible());
}
