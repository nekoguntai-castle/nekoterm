//! Subsystem root tests (port forwards, in-band transfers, fleet diff, start notices, close questions).

#[cfg(not(windows))]
mod port_forwards_modal_tests {
    use crate::root::*;
    use crate::ssh_view::{LiveSshConn, TestLiveConn};
    use gpui::{TestAppContext, VisualTestContext};

    #[gpui::test]
    fn open_port_forwards_for_does_not_stack_duplicates_and_reopens_after_close(
        cx: &mut TestAppContext,
    ) {
        let (root, cx) = cx.add_window_view(Root::new_for_test);
        let ssh_view = root.update_in(cx, |_r, window, cx| {
            let live: Arc<dyn LiveSshConn> = TestLiveConn::new(Vec::new());
            cx.new(|cx| SshView::new_running_for_test(live, window, cx))
        });

        root.update_in(cx, |r, window, cx| {
            r.open_port_forwards_for(&ssh_view, window, cx);
            r.open_port_forwards_for(&ssh_view, window, cx);
        });

        let modal_id = root.read_with(cx, |r, _| {
            assert_eq!(r.modals.len(), 1, "second open must not stack a duplicate");
            assert!(r.has_port_forwards_modal());
            r.modals[0].id
        });

        root.update_in(cx, |r, window, cx| {
            r.remove_modal(modal_id, window, cx);
        });
        root.read_with(cx, |r, _| {
            assert!(r.modals.is_empty());
            assert!(!r.has_port_forwards_modal());
        });

        // Reopening after close works cleanly.
        root.update_in(cx, |r, window, cx| {
            r.open_port_forwards_for(&ssh_view, window, cx);
        });
        let reopened_id = root.read_with(cx, |r, _| {
            assert_eq!(r.modals.len(), 1);
            assert!(r.has_port_forwards_modal());
            r.modals[0].id
        });
        assert_ne!(reopened_id, modal_id);

        // Close and open another modal: blocks_content() prevents opening PortForwards on top.
        root.update_in(cx, |r, window, cx| {
            r.remove_modal(reopened_id, window, cx);
            r.open_dialog(DialogKind::About, window, cx);
            r.open_port_forwards_for(&ssh_view, window, cx);
        });
        root.read_with(cx, |r, _| {
            assert_eq!(
                r.modals.len(),
                1,
                "PortForwards must not stack over another modal"
            );
            assert!(!r.has_port_forwards_modal());
        });
    }

    /// What the start does with a stored `session.write_failed` record, read through the window.
    fn start_with_record(
        record: serde_json::Value,
        cx: &mut TestAppContext,
    ) -> (Entity<Root>, &mut VisualTestContext, bool) {
        let (root, cx) = crate::root::gpui_tests::open_test_root(cx);
        // The store holds the record the settings carry (as a real start finds it).
        cx.update(|_window, app| {
            let svc = app::services(app).expect("services");
            svc.store()
                .update_settings(|st| {
                    st.extra.insert(
                        crate::session_restore::WRITE_FAILED_KEY.to_string(),
                        record.clone(),
                    );
                })
                .unwrap();
        });
        let blocks = cx.update(|_window, app| {
            root.update(app, |r, cx| {
                let mut s = (*r.settings).clone();
                s.extra
                    .insert(crate::session_restore::WRITE_FAILED_KEY.to_string(), record);
                r.set_settings(Arc::new(s));
                r.report_session_write_failure(cx)
            })
        });
        (root, cx, blocks)
    }

    #[gpui::test]
    fn a_layout_only_failure_does_not_block_the_session_restore(cx: &mut TestAppContext) {
        let mut extra = serde_json::Map::new();
        crate::session_restore::record_write_result(
            &mut extra,
            crate::session_restore::SessionStep::Layout,
            Err("locked"),
        );
        let record = crate::session_restore::write_failed_record(&extra).unwrap();
        let (_root, cx, blocks) = start_with_record(record, cx);
        assert!(!blocks, "the file was written: it is restored");
        // Still told, as a lasting entry.
        cx.update(|_window, app| {
            let due = crate::lasting_status::with_entries(app, |e| {
                e.due(&HashMap::new())
                    .into_iter()
                    .map(|x| x.kind)
                    .collect::<Vec<_>>()
            });
            assert_eq!(due, vec![crate::lasting_status::Kind::QuitFailure]);
        });
    }

    #[gpui::test]
    fn a_session_file_failure_blocks_the_restore_and_stays_until_it_is_closed(
        cx: &mut TestAppContext,
    ) {
        let mut extra = serde_json::Map::new();
        crate::session_restore::record_write_result(
            &mut extra,
            crate::session_restore::SessionStep::Write,
            Err("disk full"),
        );
        let record = crate::session_restore::write_failed_record(&extra).unwrap();
        let (root, cx, blocks) = start_with_record(record.clone(), cx);
        assert!(blocks);
        // Reporting did not clear the stored record.
        cx.update(|_window, app| {
            let svc = app::services(app).expect("services");
            let settings = svc.store().settings().unwrap();
            assert!(
                settings
                    .extra
                    .contains_key(crate::session_restore::WRITE_FAILED_KEY),
                "reporting does not clear the record"
            );
            // The window shows it and the person closes it.
            root.update(app, |r, cx| {
                let seq = crate::lasting_status::with_entries(cx, |e| {
                    e.get(crate::lasting_status::Kind::QuitFailure)
                        .expect("entry")
                        .seq()
                });
                r.lasting_shown
                    .insert(crate::lasting_status::Kind::QuitFailure, (seq, 7));
                r.lasting_closed(7, cx);
            });
        });
        cx.run_until_parked();
        cx.update(|_window, app| {
            assert!(
                crate::lasting_status::with_entries(app, |e| e.due(&HashMap::new()).is_empty()),
                "closed for every window"
            );
            let svc = app::services(app).expect("services");
            let settings = svc.store().settings().unwrap();
            assert!(
                !settings
                    .extra
                    .contains_key(crate::session_restore::WRITE_FAILED_KEY),
                "the record is cleared once it is closed"
            );
        });
    }
}

#[cfg(not(windows))]
mod inband_root_tests {
    use crate::inband_ui::InbandPaneState;
    use crate::root::*;
    use crate::session::InbandMsg;
    use crate::view::TermSettings;
    use bytes::Bytes;
    use gpui::TestAppContext;
    use nekoterm_core::inband::{
        DEFAULT_ASK_TIMEOUT, DirSink, Direction, FileMeta, FileSink, Offer, OfferSource, Protocol,
        Role, SinkOpen, TransferEvent,
    };
    use nekoterm_core::stream::{
        BoxFuture, ByteSession, SessionEvent as CoreEvent, SessionKind, SessionState,
    };
    use std::any::Any;
    use std::sync::{Arc, Mutex};

    struct MockByte {
        written: Mutex<Vec<u8>>,
        state: Mutex<SessionState>,
    }

    impl MockByte {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                written: Mutex::new(Vec::new()),
                state: Mutex::new(SessionState::Running),
            })
        }
        fn written_snapshot(&self) -> Vec<u8> {
            self.written
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
    }

    struct WrapByte(Arc<MockByte>);

    impl ByteSession for WrapByte {
        fn kind(&self) -> SessionKind {
            SessionKind::Pty
        }
        fn state(&self) -> SessionState {
            self.0
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
        fn try_write(&self, data: Bytes) -> bool {
            self.0
                .written
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend_from_slice(&data);
            true
        }
        fn write<'a>(&'a self, data: Bytes) -> BoxFuture<'a, bool> {
            self.try_write(data);
            Box::pin(async { true })
        }
        fn write_blocking(&self, data: Bytes) -> bool {
            self.try_write(data)
        }
        fn resize(&self, _c: u16, _r: u16) -> std::io::Result<()> {
            Ok(())
        }
        fn close(&self) {
            *self
                .0
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                SessionState::Ended(nekoterm_core::stream::SessionEnd::ClosedLocally);
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    fn make_pane(
        app: &mut gpui::App,
    ) -> (
        Entity<TerminalView>,
        Arc<MockByte>,
        tokio::sync::mpsc::Sender<CoreEvent>,
    ) {
        let byte = MockByte::new();
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let connected = crate::streams::adapter::connected(
            Box::new(WrapByte(byte.clone())),
            rx,
            crate::streams::adapter::Flavour::Local,
        )
        .expect("connected");
        let tv = app.new(|cx| {
            TerminalView::from_connected_with(
                TermSettings::default(),
                Arc::new(Theme::default()),
                "root-inband".into(),
                connected,
                None,
                80,
                24,
                cx,
            )
        });
        (tv, byte, tx)
    }

    #[gpui::test]
    fn transfers_note_singular_plural_at_terminal_and_quit_cancels_inband(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("dup.txt"), b"old").expect("write");
        let (ask_tx, ask_rx) = std::sync::mpsc::channel();
        let mut sink = DirSink::new(dir.path(), nekoterm_core::inband::Collision::Ask).on_ask(
            move |req| {
                let _ = ask_tx.send(req);
            },
            DEFAULT_ASK_TIMEOUT,
        );
        let jh = std::thread::spawn(move || {
            let meta = FileMeta::file("dup.txt", Some(4));
            sink.open(&meta).expect("open")
        });
        let req = ask_rx.recv().expect("ask request");

        let (p1, p2) = (PaneId::alloc(), PaneId::alloc());
        let (tv1, b1, _tx1, tv2, b2, _tx2) = cx.update(|app| {
            let (tv1, b1, tx1) = make_pane(app);
            let (tv2, b2, tx2) = make_pane(app);
            (tv1, b1, tx1, tv2, b2, tx2)
        });

        // Use add_window_view to obtain real Subscription values for PaneState.
        let (sub1, sub2) = {
            let t1 = tv1.clone();
            let t2 = tv2.clone();
            let (_, vcx) = cx.add_window_view(|_w, _cx| gpui::Empty);
            vcx.update(|_w, app| (app.observe(&t1, |_, _| {}), app.observe(&t2, |_, _| {})))
        };

        cx.update(|app| {
            let pane_state = |tv: Entity<TerminalView>, sub: gpui::Subscription| PaneState {
                view: Pane::Local(tv),
                title: "t".into(),
                osc: String::new(),
                opened_from: OpenedFrom::new(None),
                fingerprint: None,
                layers: Layers::default(),
                log: LogMeta::default(),
                private: false,
                quick_text: None,
                open_label: "t".into(),
                activity: Default::default(),
                history_target: None,
                broadcast_opt_out: false,
                origin: LocalOrigin::DefaultShell,
                _sub: Some(sub),
                flight: Default::default(),
            };
            let mut ws: Workspace<PaneState> = Workspace::default();
            ws.push_tab(1, "t1".into(), p1, pane_state(tv1.clone(), sub1));
            ws.push_tab(2, "t2".into(), p2, pane_state(tv2.clone(), sub2));
            let ids = [p1, p2];

            // Idle: at_terminal is true, count is 0.
            assert!(ws.pane(p1).expect("p1").view.at_terminal(app));
            assert_eq!(count_active_inband_transfers(&ws, &ids, app), 0);
            assert_eq!(InbandPaneState::close_warning_for_count(0), None);

            // Active tmux control mode excludes gateway pane from at_terminal / broadcast.
            tv1.read(app)
                .tmux_control()
                .expect("tmux ctl")
                .set_active(true);
            assert!(
                !ws.pane(p1).expect("p1").view.at_terminal(app),
                "active tmux gateway must be excluded from at_terminal / broadcast"
            );
            tv1.read(app)
                .tmux_control()
                .expect("tmux ctl")
                .set_active(false);
            assert!(ws.pane(p1).expect("p1").view.at_terminal(app));

            // Offered excludes pane from broadcast/quick commands.
            tv1.update(app, |tv, cx| {
                tv.handle_inband_msg(
                    InbandMsg::Transfer {
                        id: 1,
                        event: TransferEvent::Offered(Offer {
                            direction: Direction::Download,
                            protocol: Protocol::Zmodem,
                            files: vec![],
                            source: OfferSource::Detected,
                        }),
                    },
                    cx,
                );
            });
            assert!(!ws.pane(p1).expect("p1").view.at_terminal(app));
            assert_eq!(count_active_inband_transfers(&ws, &ids, app), 0);

            // ManualPicker also excludes pane from broadcast/quick commands.
            tv1.update(app, |tv, cx| tv.decline_inband(cx));
            tv1.update(app, |tv, cx| {
                tv.open_inband_picker(Direction::Download, cx)
                    .expect("picker");
            });
            assert!(!ws.pane(p1).expect("p1").view.at_terminal(app));

            // Start active transfers on both panes -> singular then plural wording.
            tv1.update(app, |tv, cx| {
                let ctl = tv.inband_control().expect("ctl1");
                let id = ctl
                    .start(
                        Protocol::Ymodem { g: false },
                        Role::Receive(Box::new(nekoterm_core::inband::MemSink::new())),
                    )
                    .expect("start1");
                tv.inband.state.start_manual(
                    id,
                    Direction::Download,
                    Protocol::Ymodem { g: false },
                    Some(dir.path().to_path_buf()),
                );
                tv.terminal().expect("term1").shared.push_inband_ask(req);
                cx.notify();
            });
            assert_eq!(count_active_inband_transfers(&ws, &ids, app), 1);
            assert_eq!(
                InbandPaneState::close_warning_for_count(1).as_deref(),
                Some("An in-band file transfer is still running. Closing cancels it.")
            );

            tv2.update(app, |tv, cx| {
                let ctl = tv.inband_control().expect("ctl2");
                let id = ctl
                    .start(
                        Protocol::Ymodem { g: false },
                        Role::Receive(Box::new(nekoterm_core::inband::MemSink::new())),
                    )
                    .expect("start2");
                tv.inband.state.start_manual(
                    id,
                    Direction::Download,
                    Protocol::Ymodem { g: false },
                    Some(dir.path().to_path_buf()),
                );
                cx.notify();
            });
            assert_eq!(count_active_inband_transfers(&ws, &ids, app), 2);
            assert_eq!(
                InbandPaneState::close_warning_for_count(2).as_deref(),
                Some("2 in-band file transfers are still running. Closing cancels them.")
            );

            // Quit cancellation cancels both transfers and drains queued Ask with Skip.
            let _ = cancel_panes_inband(&ws, &ids, app);
        });

        assert_eq!(jh.join().expect("sink thread"), SinkOpen::Skip);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !(b1.written_snapshot().contains(&0x18) && b2.written_snapshot().contains(&0x18)) {
            assert!(
                std::time::Instant::now() < deadline,
                "expected CAN abort bytes on both panes"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// Audit 3 N2: quitting names an in-band transfer and asks for it even with "confirm on close"
    /// off. The quit question reads `Root::unfinished_transfers`, summed over the windows.
    #[gpui::test]
    fn an_active_inband_transfer_forces_the_quit_question_with_confirm_off(
        cx: &mut TestAppContext,
    ) {
        let (root, vcx) = crate::root::gpui_tests::open_test_root(cx);
        let pid = PaneId::alloc();
        let (tv, _byte, _tx) = vcx.update(|_w, app| make_pane(app));
        let sub = vcx.update(|_w, app| app.observe(&tv, |_, _| {}));
        vcx.update(|_w, app| {
            root.update(app, |r, cx| {
                let mut s = (*r.settings).clone();
                s.confirm_on_close = false;
                r.set_settings(Arc::new(s));
                r.ws.push_tab(
                    1,
                    "t".into(),
                    pid,
                    PaneState {
                        view: Pane::Local(tv.clone()),
                        title: "t".into(),
                        osc: String::new(),
                        opened_from: OpenedFrom::new(None),
                        fingerprint: None,
                        layers: Layers::default(),
                        log: LogMeta::default(),
                        private: false,
                        quick_text: None,
                        open_label: "t".into(),
                        activity: Default::default(),
                        history_target: None,
                        broadcast_opt_out: false,
                        origin: LocalOrigin::DefaultShell,
                        _sub: Some(sub),
                        flight: Default::default(),
                    },
                );
                assert!(r.unfinished_transfers(cx).note().is_none());
            });
            tv.update(app, |tv, cx| {
                let ctl = tv.inband_control().expect("ctl");
                let id = ctl
                    .start(
                        Protocol::Ymodem { g: false },
                        Role::Receive(Box::new(nekoterm_core::inband::MemSink::new())),
                    )
                    .expect("start");
                tv.inband.state.start_manual(
                    id,
                    Direction::Download,
                    Protocol::Ymodem { g: false },
                    None,
                );
                cx.notify();
            });
            let mut all = UnfinishedTransfers::default();
            all.add(root.read(app).unfinished_transfers(app));
            let note = all.note().expect("an in-band transfer forces the question");
            assert!(note.contains("in-band"), "{note}");
        });
    }

    #[test]
    fn tiled_pane_header_height_matches_for_observe_opt_out_casting_and_zoom() {
        let h = crate::ui::mark_bar::PANE_HEADER_HEIGHT;
        // Single plain tiled pane has no header.
        assert_eq!(
            tiled_pane_header_height(1, false, false, false, false, false),
            0.0
        );
        // Single pane with Observe, Broadcast opt-out, Casting, or Outlier reserves and paints header.
        assert_eq!(
            tiled_pane_header_height(1, false, false, true, false, false),
            h
        );
        assert_eq!(
            tiled_pane_header_height(1, false, false, false, true, false),
            h
        );
        assert_eq!(
            tiled_pane_header_height(1, false, true, false, false, false),
            h
        );
        assert_eq!(
            tiled_pane_header_height(1, false, false, false, false, true),
            h
        );
        // Zoomed plain multi-pane has no header, but zoomed Observe/opt-out/Casting/Outlier keeps header.
        assert_eq!(
            tiled_pane_header_height(2, true, false, false, false, false),
            0.0
        );
        assert_eq!(
            tiled_pane_header_height(2, true, false, true, false, false),
            h
        );
        assert_eq!(
            tiled_pane_header_height(2, true, false, false, true, false),
            h
        );
        assert_eq!(
            tiled_pane_header_height(2, true, true, false, false, false),
            h
        );
        assert_eq!(
            tiled_pane_header_height(2, true, false, false, false, true),
            h
        );
        // Multi-pane unzoomed always has header.
        assert_eq!(
            tiled_pane_header_height(2, false, false, false, false, false),
            h
        );
    }
}

mod fleet_diff_root_tests {
    use crate::root::*;

    #[test]
    fn tiled_pane_header_height_reserves_header_for_outlier_on_single_and_zoomed_panes() {
        let h = crate::ui::mark_bar::PANE_HEADER_HEIGHT;
        assert_eq!(
            tiled_pane_header_height(1, false, false, false, false, false),
            0.0
        );
        assert_eq!(
            tiled_pane_header_height(1, false, false, false, false, true),
            h
        );
        assert_eq!(
            tiled_pane_header_height(2, true, false, false, false, false),
            0.0
        );
        assert_eq!(
            tiled_pane_header_height(2, true, false, false, false, true),
            h
        );
    }

    #[test]
    fn ssh_password_prompt_redacts_broadcast_submit_even_when_echo_off_is_false() {
        let snap_hidden = crate::view::PreSubmitSnapshot {
            session_token: 1,
            command_started_seq: 3,
            orphan_end_seq: 0,
            integration_seen: true,
            command_seen: true,
            hidden: true,
            command_hint: Some("super-secret-password".into()),
        };
        // On SSH sessions `typed.hidden()` (`input_echo_off()`) is false, while
        // `pre_submit.hidden` detects the `Password:` / `[sudo] password:` prompt.
        assert!(should_redact_broadcast_submit(false, Some(&snap_hidden)));
        assert!(should_redact_broadcast_submit(true, None));

        let snap_visible = crate::view::PreSubmitSnapshot {
            hidden: false,
            ..snap_hidden
        };
        assert!(!should_redact_broadcast_submit(false, Some(&snap_visible)));
    }

    #[test]
    fn extract_host_token_rejects_shell_names_and_extracts_remote_hosts() {
        for shell in ["bash", "zsh", "fish", "cmd", "pwsh", "PowerShell", "sh"] {
            assert_eq!(
                extract_host_token(shell),
                None,
                "shell label {shell:?} must not become a host token"
            );
        }
        assert_eq!(
            extract_host_token("deploy@web-01.prod:22").as_deref(),
            Some("web-01.prod")
        );
        assert_eq!(extract_host_token("[::1]:2222").as_deref(), Some("::1"));
        assert_eq!(
            extract_host_token("db-replica-02.internal").as_deref(),
            Some("db-replica-02.internal")
        );
    }
}

#[cfg(not(windows))]
mod start_notice_tests {
    use crate::root::*;
    use gpui::{TestAppContext, VisualTestContext};

    fn notice_titles(root: &Entity<Root>, cx: &mut VisualTestContext) -> Vec<String> {
        root.read_with(cx, |r, cx| {
            r.ws.panes()
                .filter(|(_, ps)| matches!(ps.view, Pane::Notice(_)))
                .map(|(_, ps)| ps.view.title(cx))
                .collect()
        })
    }

    /// Audit 2 G8: the first window opened while the store had failed (busy, locked, being
    /// retried) used up "the first start-up window" and the Welcome decision with it, so a
    /// store that opened later never showed Welcome (or What's new). The decision waits for the
    /// store: pending while it is not open, decided once when it is.
    #[gpui::test]
    fn welcome_waits_for_a_store_that_opens_late(cx: &mut TestAppContext) {
        cx.update(|app| {
            crate::window_hub::ensure_runtime(app);
            crate::window_hub::on_store_opened(
                Err(OpenFailure {
                    path: std::path::PathBuf::from("/nonexistent/nekoterm.db"),
                    message: "the database is busy".into(),
                    newer_version: false,
                }),
                app,
            );
        });
        let (root, vcx): (_, &mut VisualTestContext) =
            cx.add_window_view(|w, cx| Root::new(w, cx, Vec::new(), true));
        vcx.run_until_parked();
        assert!(
            notice_titles(&root, vcx).is_empty(),
            "no Welcome while the store is not open"
        );
        // The window got its default shell meanwhile: the user may be typing in it.
        let front = root.read_with(vcx, |r, _| r.ws.tabs.get(r.ws.active).map(|t| t.id));
        assert!(front.is_some(), "the window has its default tab");

        // The store opens (a fresh profile): the window hears it as the hub tells every window.
        let store = Store::open_in_memory().expect("store");
        let settings = store.settings().unwrap_or_default();
        let themes = store
            .list_themes()
            .unwrap_or_else(|_| nekoterm_store::theme::builtin_themes());
        vcx.update(|window, app| {
            crate::window_hub::on_store_opened(
                Ok(Opened {
                    store,
                    settings,
                    themes,
                    profiles: Vec::new(),
                    layouts: Vec::new(),
                    trust_key: Arc::new(binding_trust::TrustKey::ephemeral()),
                    sftp_resume_key: None,
                    profile_existed: false,
                    restore: (None, crate::update::restore::Taken::NoFile),
                }),
                app,
            );
            if !root.read(app).services_ready() {
                root.update(app, |r, cx| r.on_runtime_store_ready(window, cx));
            }
        });
        vcx.run_until_parked();
        assert_eq!(notice_titles(&root, vcx), ["Welcome"]);
        // Added behind: the tab in front and the keyboard stay with the shell (audit 2 G8 review).
        root.read_with(vcx, |r, _| {
            assert_eq!(
                r.ws.tabs.get(r.ws.active).map(|t| t.id),
                front,
                "the late Welcome tab does not take the front"
            );
            assert_eq!(r.ws.tabs.len(), 2);
        });

        // Decided once: the store saying it is ready again opens nothing more.
        vcx.update(|window, app| {
            root.update(app, |r, cx| r.on_runtime_store_ready(window, cx));
        });
        vcx.run_until_parked();
        assert_eq!(notice_titles(&root, vcx), ["Welcome"]);
    }

    #[gpui::test]
    fn close_tab_and_detach_tab_for_transfer_clear_reconnect_waiting(cx: &mut TestAppContext) {
        let (root, cx) = crate::root::gpui_tests::open_test_root(cx);
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                let p1 = r
                    .open_notice_tab(NoticeKind::Welcome, window, cx)
                    .expect("tab 1 pane");
                let p2 = r
                    .open_notice_tab(NoticeKind::Welcome, window, cx)
                    .expect("tab 2 pane");
                let p3 = r
                    .open_notice_tab(NoticeKind::Welcome, window, cx)
                    .expect("tab 3 pane");
                let tab1_idx = r.ws.tab_index_of(p1).expect("tab 1 idx");

                // Stage p1 as leader for p2, then close p1's tab: group must be cleaned up.
                r.reconnect_waiting.stage(
                    crate::reconnect_group::Trigger::Pane(p1),
                    vec![p2],
                    std::time::Instant::now(),
                );
                r.close_tab(tab1_idx, window, cx);
                assert!(
                    r.reconnect_waiting.leader_failed(p1, None).is_empty(),
                    "close_tab must clear reconnect_waiting entries led by closed panes"
                );
                assert!(
                    r.reconnect_waiting.forget_pane(p2).is_empty(),
                    "close_tab must release followers waiting on closed panes"
                );

                // Stage p2 as leader for p3, then detach p2's tab for transfer: group must clear.
                let tab2_id = r.ws.tabs[r.ws.tab_index_of(p2).expect("tab 2 idx")].id;
                r.reconnect_waiting.stage(
                    crate::reconnect_group::Trigger::Pane(p2),
                    vec![p3],
                    std::time::Instant::now(),
                );
                assert!(r.detach_tab_for_transfer(tab2_id, window, cx).is_some());
                assert!(
                    r.reconnect_waiting.leader_failed(p2, None).is_empty(),
                    "detach_tab_for_transfer must clear reconnect_waiting entries for moved panes"
                );
                assert!(
                    r.reconnect_waiting.forget_pane(p3).is_empty(),
                    "detach_tab_for_transfer must release followers left behind in source window"
                );
            });
        });
    }
}

mod close_question_tests {
    use crate::root::question_already_open;

    #[test]
    fn a_second_close_click_asks_nothing_while_the_first_question_is_up() {
        // Nothing asked yet: ask.
        assert!(!question_already_open(None, [1, 2]));
        // Asked, and still open: a second click does not stack another.
        assert!(question_already_open(Some(7), [3, 7]));
        // Asked, then answered or dismissed (its modal is gone): a new click asks again.
        assert!(!question_already_open(Some(7), [3, 8]));
        assert!(!question_already_open(Some(7), []));
    }
}
