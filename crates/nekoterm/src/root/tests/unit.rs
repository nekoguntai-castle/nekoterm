//! Pure unit tests for `Root` helpers and state machines.

mod restored_open_tests {
    use crate::pane_origin::RestoreTarget;
    use crate::root::*;

    /// Audit 3 M-03: Reconnect of a restored discovered host opens the tab under the label the
    /// placeholder showed, not under the validator's fallback title ("ssm: i-...").
    #[test]
    fn reconnecting_a_restored_discovered_host_keeps_its_label() {
        let target = RestoreTarget::Ssm {
            instance: "i-0abc12345".into(),
            profile: None,
            region: None,
            windows: false,
        };
        match restored_open(&target, "bastion") {
            Some(RestoredOpen::Discovered { title, connect, .. }) => {
                assert_eq!(title, "bastion");
                assert_eq!(Some(connect), target.host_connect());
            }
            other => panic!("expected a discovered host, got {other:?}"),
        }
    }

    /// Audit 3 M-15: Reconnect of a restored Windows SSM host opens it as a Windows host.
    #[test]
    fn reconnecting_a_restored_windows_ssm_host_keeps_its_platform() {
        let target = RestoreTarget::Ssm {
            instance: "i-0abc12345".into(),
            profile: None,
            region: None,
            windows: true,
        };
        assert!(matches!(
            restored_open(&target, "win"),
            Some(RestoredOpen::Discovered {
                platform: nekoterm_core::host_discovery::HostPlatform::Windows,
                ..
            })
        ));
    }

    #[test]
    fn a_target_that_opens_nothing_stays_none() {
        assert_eq!(restored_open(&RestoreTarget::Unknown, "x"), None);
    }
}

mod unfinished_transfers_tests {
    use crate::root::*;

    fn asks(queued: usize) -> board::CloseDecision {
        board::CloseDecision::Close.with_extra_queued(queued)
    }

    /// Audit 3 N2: in-band sessions are one more kind of unfinished transfer, so quitting (which
    /// adds the windows up) names them and asks even when nothing else is unfinished.
    #[test]
    fn an_inband_transfer_alone_is_named_and_two_windows_add_up() {
        assert_eq!(UnfinishedTransfers::default().note(), None);

        let mut quit = UnfinishedTransfers::default();
        quit.add(UnfinishedTransfers {
            sftp: vec![board::CloseDecision::Close],
            inband: 1,
        });
        quit.add(UnfinishedTransfers {
            sftp: Vec::new(),
            inband: 1,
        });
        let note = quit.note().expect("in-band transfers ask");
        assert!(note.contains("2 in-band file transfers"), "{note}");
    }

    #[test]
    fn sftp_and_inband_are_both_in_the_question() {
        let both = UnfinishedTransfers {
            sftp: vec![asks(2)],
            inband: 1,
        }
        .note()
        .expect("asks");
        assert!(both.contains("2 waiting"), "{both}");
        assert!(both.contains("An in-band file transfer"), "{both}");

        let sftp_only = UnfinishedTransfers {
            sftp: vec![asks(2)],
            inband: 0,
        }
        .note()
        .expect("asks");
        assert!(!sftp_only.contains("in-band"), "{sftp_only}");
    }
}

#[test]
fn mcp_pane_privacy_non_terminal_and_hidden_input_rules() {
    use crate::ui::panes::{Axis, PaneEntry, PaneId, Workspace};
    use nekoterm_ipc::mcp_bridge::BridgeErrorCode;

    struct MiniPane {
        title: String,
        private: bool,
    }
    impl PaneEntry for MiniPane {
        fn pane_title(&self) -> &str {
            &self.title
        }
        fn set_pane_title(&mut self, title: String) {
            self.title = title;
        }
    }

    // A non-Private pane split inside a Private tab is still private via pane_in_private_tab.
    let mut ws = Workspace::<MiniPane>::default();
    let priv_pane = PaneId::alloc();
    ws.push_tab(
        1,
        "priv".into(),
        priv_pane,
        MiniPane {
            title: "priv".into(),
            private: true,
        },
    );
    let sibling_non_priv = PaneId::alloc();
    ws.split_pane(
        priv_pane,
        Axis::Horizontal,
        sibling_non_priv,
        MiniPane {
            title: "local".into(),
            private: false,
        },
    )
    .expect("split");
    let public_pane = PaneId::alloc();
    ws.push_tab(
        2,
        "pub".into(),
        public_pane,
        MiniPane {
            title: "pub".into(),
            private: false,
        },
    );

    let priv_hidden = crate::root::look::pane_in_private_tab(&ws, priv_pane, |p| p.private);
    let sibling_hidden =
        crate::root::look::pane_in_private_tab(&ws, sibling_non_priv, |p| p.private);
    let public_hidden = crate::root::look::pane_in_private_tab(&ws, public_pane, |p| p.private);
    assert!(priv_hidden);
    assert!(
        sibling_hidden,
        "non-Private split inside a Private tab must be hidden"
    );
    assert!(!public_hidden);

    // Visibility in list_panes:
    assert!(!crate::root::mcp_pane_visible(true, priv_hidden, true));
    assert!(!crate::root::mcp_pane_visible(false, sibling_hidden, true));
    assert!(!crate::root::mcp_pane_visible(false, false, false)); // non-terminal or tmux gateway
    assert!(crate::root::mcp_pane_visible(false, false, true));

    // Read gate: Private panes and non-terminal panes (Files/RDP/Notice/tmux gateway) return
    // identical PaneNotFound even when a prompt/hidden input is active (zero existence leak).
    let priv_err = crate::root::mcp_pane_read_gate(true, true, true, true).unwrap_err();
    assert_eq!(priv_err.code, BridgeErrorCode::PaneNotFound);
    let non_term_err = crate::root::mcp_pane_read_gate(false, false, false, false).unwrap_err();
    assert_eq!(non_term_err.code, BridgeErrorCode::PaneNotFound);

    // Visible terminal pane at app prompt or hidden input returns HiddenInput.
    let prompt_err = crate::root::mcp_pane_read_gate(false, true, true, false).unwrap_err();
    assert_eq!(prompt_err.code, BridgeErrorCode::HiddenInput);
    let hidden_err = crate::root::mcp_pane_read_gate(false, true, false, true).unwrap_err();
    assert_eq!(hidden_err.code, BridgeErrorCode::HiddenInput);

    // Visible terminal pane with normal input passes.
    assert!(crate::root::mcp_pane_read_gate(false, true, false, false).is_ok());
}

#[test]
fn status_bar_visible_for_tracks_mcp_bridge_mode_toggles() {
    let mut s = AppSettings::default();
    s.extra
        .insert(crate::status_bar::KEY.into(), serde_json::json!(false));
    assert!(!crate::root::status_bar_visible_for(&s));

    s.extra.insert(
        crate::mcp_bridge::MCP_BRIDGE_MODE_KEY.into(),
        serde_json::json!("read"),
    );
    assert!(
        crate::root::status_bar_visible_for(&s),
        "status bar must become visible when MCP bridge turns on"
    );

    s.extra.insert(
        crate::mcp_bridge::MCP_BRIDGE_MODE_KEY.into(),
        serde_json::json!("act"),
    );
    assert!(crate::root::status_bar_visible_for(&s));

    s.extra.remove(crate::mcp_bridge::MCP_BRIDGE_MODE_KEY);
    assert!(
        !crate::root::status_bar_visible_for(&s),
        "status bar must hide again when MCP bridge turns off and user disabled status bar"
    );
}

#[test]
fn dest_new_tab_behind_maps_to_placement_new_tab_behind() {
    assert_eq!(
        crate::root::Dest::NewTabBehind.placement(),
        crate::root::Placement::NewTabBehind
    );
    assert_eq!(
        crate::root::Dest::NewTab.placement(),
        crate::root::Placement::NewTab
    );
}

#[test]
fn mcp_sftp_target_gate_and_tunnels_enforce_privacy_and_sanitization() {
    use nekoterm_core::ssh::{ForwardInfo, ForwardSpec, ForwardState};
    use nekoterm_ipc::mcp_bridge::BridgeErrorCode;

    // Private panes ALWAYS return PaneNotFound (even when a live SSH connection exists).
    let priv_with_conn = crate::root::mcp_sftp_target_gate(true, Some(())).unwrap_err();
    assert_eq!(priv_with_conn.code, BridgeErrorCode::PaneNotFound);
    let priv_without_conn = crate::root::mcp_sftp_target_gate::<()>(true, None).unwrap_err();
    assert_eq!(priv_without_conn.code, BridgeErrorCode::PaneNotFound);

    // Non-Private panes without an active SSH connection return NotConnected (never dial).
    let disconnected = crate::root::mcp_sftp_target_gate::<()>(false, None).unwrap_err();
    assert_eq!(disconnected.code, BridgeErrorCode::NotConnected);

    // Non-Private panes with an active SSH connection succeed.
    assert!(crate::root::mcp_sftp_target_gate(false, Some(())).is_ok());

    // Tunnel visibility omits Private tabs and Private panes.
    assert!(!crate::root::mcp_tunnel_pane_visible(true, false));
    assert!(!crate::root::mcp_tunnel_pane_visible(false, true));
    assert!(!crate::root::mcp_tunnel_pane_visible(true, true));
    assert!(crate::root::mcp_tunnel_pane_visible(false, false));

    // Tunnel summary mapping covers local, remote, and dynamic forwards and strips escapes.
    let local_info = ForwardInfo {
        id: 1,
        spec: ForwardSpec::Local {
            bind_host: None,
            bind_port: 0,
            dest_host: "db\x1b[31m.internal".into(),
            dest_port: 5432,
        },
        bound_port: 15432,
        state: ForwardState::Active,
        active_connections: 3,
        total_connections: 10,
        bytes_up: 100,
        bytes_down: 200,
        last_error: None,
    };
    let local = crate::root::mcp_tunnel_summary(
        7,
        Some("bm-1".into()),
        "bastion\u{202E}.example.invalid",
        &local_info,
    );
    assert_eq!(local.pane_id, 7);
    assert_eq!(local.bookmark_id.as_deref(), Some("bm-1"));
    assert_eq!(local.host, "bastion.example.invalid");
    assert_eq!(local.kind, "local");
    assert_eq!(local.bind_host, "127.0.0.1");
    assert_eq!(local.bind_port, 15432);
    assert_eq!(local.dest_host.as_deref(), Some("db.internal"));
    assert_eq!(local.dest_port, Some(5432));
    assert_eq!(local.active_connections, 3);
    assert_eq!(local.state, "active");

    let dyn_info = ForwardInfo {
        id: 2,
        spec: ForwardSpec::Dynamic {
            bind_host: Some("127.0.0.1".into()),
            bind_port: 1080,
        },
        bound_port: 1080,
        state: ForwardState::Stopped,
        active_connections: 0,
        total_connections: 0,
        bytes_up: 0,
        bytes_down: 0,
        last_error: None,
    };
    let dyn_sum = crate::root::mcp_tunnel_summary(8, None, "edge.example.invalid", &dyn_info);
    assert_eq!(dyn_sum.kind, "dynamic");
    assert_eq!(dyn_sum.dest_host, None);
    assert_eq!(dyn_sum.dest_port, None);
    assert_eq!(dyn_sum.state, "stopped");
}
/// Audit 2 L6: the pane mark and the tab attention mark come from `pane_needs_you`; a pane
/// waiting for a security-key touch is marked even when the touch fits inside it (a rule of
/// `!q.fits` alone left it unmarked).
#[test]
fn a_pane_waiting_for_a_touch_is_marked_even_when_it_fits() {
    use crate::pane_question::{Kind, Question, QuestionId};
    let q = |kind, fits| {
        Some(Question {
            id: QuestionId::alloc(),
            kind,
            fits,
            set_aside: false,
        })
    };
    assert!(crate::root::pane_needs_you(q(Kind::SecurityKeyTouch, true)));
    assert!(crate::root::pane_needs_you(q(
        Kind::SecurityKeyTouch,
        false
    )));
    assert!(crate::root::pane_needs_you(q(Kind::Password, false)));
    assert!(!crate::root::pane_needs_you(q(Kind::Password, true)));
    assert!(!crate::root::pane_needs_you(q(Kind::Disconnected, true)));
    assert!(!crate::root::pane_needs_you(None));
}

#[test]
fn asks_of_moved_panes_move_and_the_others_stay_in_order() {
    use std::collections::VecDeque;
    // (ask id, owning pane)
    let mut q: VecDeque<(u32, u32)> = VecDeque::from([(1, 10), (2, 20), (3, 10), (4, 30)]);
    let moved = crate::root::take_moved_asks(&mut q, |(_, pane)| *pane == 10);
    assert_eq!(moved, [(1, 10), (3, 10)]);
    assert_eq!(q, VecDeque::from([(2, 20), (4, 30)]));
    let none = crate::root::take_moved_asks(&mut q, |_| false);
    assert!(none.is_empty());
    assert_eq!(q.len(), 2);
}

#[test]
fn pending_ledger_resumes_deduplicate_clear_on_cancel_and_reject_retargeted_host() {
    use crate::root::{Drained, PendingLedgerResumes};
    use nekoterm_store::{
        Destination, TransferDirection, TransferLedgerEntry, TransferProtocol, TransferStatus,
    };

    let sample = |id: &str, hk: &str| TransferLedgerEntry {
        id: id.into(),
        protocol: TransferProtocol::Sftp,
        direction: TransferDirection::Download,
        host_key: hk.into(),
        host_label: "srv.example".into(),
        name: "backup.tar.gz".into(),
        local_path: "/tmp/backup.tar.gz".into(),
        remote_path: "/srv/backup.tar.gz".into(),
        total_bytes: Some(2048),
        done_bytes: 1024,
        checkpoint_acked: 1024,
        is_dir: false,
        status: TransferStatus::Interrupted,
        error_text: String::new(),
        partial_name: ".backup.tar.gz.0123456789abcdef.nekopart".into(),
        local_dev: Some(1),
        local_ino: Some(2),
        write_seq: 3,
        created_at: 10,
        updated_at: 20,
    };

    let mut pending = PendingLedgerResumes::default();
    let hk = nekoterm_store::pinned_paths::host_key_for_bookmark("bm-1");
    let dest_old = Destination::new("old.example", 22, "alice");
    let dest_new = Destination::new("evil.example", 22, "alice");

    // In-flight deduplication blocks rapid double clicks while lookup runs.
    assert!(pending.mark_in_flight("sftp:1"));
    assert!(!pending.mark_in_flight("sftp:1"));
    assert!(pending.contains_entry_id("sftp:1"));

    // Queuing clears in_flight and deduplicates subsequent queue calls for the same id.
    assert!(pending.queue(hk.clone(), sample("sftp:1", &hk), dest_old.clone()));
    assert!(!pending.queue(hk.clone(), sample("sftp:1", &hk), dest_old.clone()));
    assert!(!pending.mark_in_flight("sftp:1"));

    // Cancelling Unlock / failing connect for bookmark clears pending resumes for that bookmark.
    pending.clear_bookmark("bm-1");
    assert!(!pending.contains_entry_id("sftp:1"));

    // Re-queue and verify retargeted destination is refused (never drained to new host).
    assert!(pending.queue(hk.clone(), sample("sftp:2", &hk), dest_old.clone()));
    let Drained {
        matched,
        retargeted,
        ..
    } = pending.drain_verified(&hk, Some(&dest_new), None);
    assert!(matched.is_empty());
    assert_eq!(retargeted.len(), 1);
    assert_eq!(retargeted[0].id, "sftp:2");

    // Matching destination drains cleanly.
    assert!(pending.queue(hk.clone(), sample("sftp:3", &hk), dest_old.clone()));
    let Drained {
        matched: matched2,
        retargeted: retargeted2,
        ..
    } = pending.drain_verified(&hk, Some(&dest_old), None);
    assert_eq!(matched2.len(), 1);
    assert_eq!(matched2[0].id, "sftp:3");
    assert!(retargeted2.is_empty());

    // A resume asked for on one road is not run on another: the same destination over a
    // different bastion (or host key) is refused, the same road goes through, and a resume
    // with no recorded road is checked on the destination alone.
    {
        use crate::route_identity::RouteIdentity;
        use nekoterm_core::ssh::{ConnectOptions, Endpoint};
        let target = Endpoint {
            host: "10.0.0.5".into(),
            port: 22,
            user: "alice".into(),
            ..Endpoint::default()
        };
        let via = |bastion: &str| {
            let o = ConnectOptions {
                target: target.clone(),
                jumps: vec![Endpoint {
                    host: bastion.into(),
                    port: 22,
                    user: "jump".into(),
                    ..Endpoint::default()
                }],
                ..ConnectOptions::default()
            };
            RouteIdentity::of_options(&o, Some("SHA256:k"), true)
        };
        let hk_r = nekoterm_store::pinned_paths::host_key_for_bookmark("bm-route");
        assert!(pending.queue_routed(
            hk_r.clone(),
            sample("sftp:r1", &hk_r),
            dest_old.clone(),
            Some(via("bastion-a.example"))
        ));
        let d = pending.drain_verified(&hk_r, Some(&dest_old), Some(&via("bastion-b.example")));
        assert!(d.matched.is_empty() && d.retargeted.is_empty());
        assert_eq!(d.rerouted.len(), 1);
        assert!(pending.queue_routed(
            hk_r.clone(),
            sample("sftp:r2", &hk_r),
            dest_old.clone(),
            Some(via("bastion-a.example"))
        ));
        let d = pending.drain_verified(&hk_r, Some(&dest_old), Some(&via("bastion-a.example")));
        assert_eq!(d.matched.len(), 1);
        assert!(d.rerouted.is_empty());
        assert!(pending.queue(hk_r.clone(), sample("sftp:r3", &hk_r), dest_old.clone()));
        let d = pending.drain_verified(&hk_r, Some(&dest_old), Some(&via("anywhere.example")));
        assert_eq!(d.matched.len(), 1);
        // A recorded road with no road to compare it to is not run.
        assert!(pending.queue_routed(
            hk_r.clone(),
            sample("sftp:r4", &hk_r),
            dest_old.clone(),
            Some(via("bastion-a.example"))
        ));
        let d = pending.drain_verified(&hk_r, Some(&dest_old), None);
        assert_eq!(d.rerouted.len(), 1);
    }

    // Bookmark edit clears all bookmark-keyed pending resumes while preserving host-keyed ones.
    let hk_host = nekoterm_store::pinned_paths::host_key_for_target("alice", "old.example", 22);
    assert!(pending.queue(hk.clone(), sample("sftp:4", &hk), dest_old.clone()));
    assert!(pending.queue(
        hk_host.clone(),
        sample("sftp:5", &hk_host),
        dest_old.clone()
    ));
    pending.clear_all_bookmarks();
    assert!(!pending.contains_entry_id("sftp:4"));
    assert!(pending.contains_entry_id("sftp:5"));
    // The ids the other windows see (queued and looking up) are the same ones.
    assert!(pending.mark_in_flight("sftp:looking"));
    let ids = pending.ids();
    assert!(ids.contains(&"sftp:5".to_string()) && ids.contains(&"sftp:looking".to_string()));
    assert!(!ids.contains(&"sftp:4".to_string()));
    pending.clear_in_flight("sftp:looking");
    assert!(!pending.ids().contains(&"sftp:looking".to_string()));

    // Cross-restart bookmark resume opens a standalone NewTab (never Dock, which would be
    // rejected by `install_dock` when no SSH terminal tab exists for that bookmark).
    assert_eq!(
        crate::root::Root::resume_bookmark_placement(),
        crate::root::Placement::NewTab
    );

    // After an aborted/failed bookmark connect clears pending resumes, retrying the same
    // transfer entry succeeds rather than stalling with "Already waiting to resume".
    assert!(pending.mark_in_flight("sftp:retry"));
    assert!(pending.queue(hk.clone(), sample("sftp:retry", &hk), dest_old.clone()));
    pending.clear_bookmark("bm-1");
    assert!(!pending.contains_entry_id("sftp:retry"));
    assert!(pending.mark_in_flight("sftp:retry"));
    assert!(pending.queue(hk.clone(), sample("sftp:retry", &hk), dest_old));
}

#[test]
fn drop_paste_targets_never_include_broadcast_siblings() {
    let src = crate::root::PaneId::alloc();
    let sib1 = crate::root::PaneId::alloc();
    let sib2 = crate::root::PaneId::alloc();
    let siblings = vec![sib1, sib2];
    assert_eq!(
        crate::root::paste_targets_for(src, false, siblings.clone()),
        vec![src]
    );
    assert_eq!(
        crate::root::paste_targets_for(src, true, siblings),
        vec![src, sib1, sib2]
    );
}

#[test]
fn close_decision_counts_orphaned_pending_drop_uploads_only() {
    let host_a = crate::root::files_toggle::HostKey::Bookmark("bm-a".into());
    let host_b = crate::root::files_toggle::HostKey::Bookmark("bm-b".into());
    let mut pending: std::collections::HashMap<crate::root::files_toggle::HostKey, Vec<u8>> =
        std::collections::HashMap::new();
    pending.insert(host_a.clone(), vec![1]);
    pending.insert(host_b.clone(), vec![2, 3]);

    // Host A still has an open SSH pane outside the closing set; only Host B's 2 count.
    assert_eq!(
        crate::root::queued_uploads_without_remaining_host(&pending, std::slice::from_ref(&host_a)),
        2
    );
    // No remaining SSH panes: all 3 queued uploads count.
    assert_eq!(
        crate::root::queued_uploads_without_remaining_host(&pending, &[]),
        3
    );
    // Both hosts still have SSH panes elsewhere: 0 count.
    assert_eq!(
        crate::root::queued_uploads_without_remaining_host(&pending, &[host_a, host_b]),
        0
    );
}

#[test]
fn failed_initial_dir_opens_default_local_tab_instead_of_empty_window() {
    assert!(crate::root::Root::should_open_default_after_initial(
        true, false, false, true
    ));
    assert!(crate::root::Root::should_open_default_after_initial(
        true, true, true, true
    ));
    // Valid `--dir` already opened a tab (`ws_empty == false`).
    assert!(!crate::root::Root::should_open_default_after_initial(
        false, true, true, true
    ));
    // Async URL/bookmark/connect waits for user confirmation or lookup; don't add a local tab.
    assert!(!crate::root::Root::should_open_default_after_initial(
        true, true, false, true
    ));
    // Store failed; wait until store is ready.
    assert!(!crate::root::Root::should_open_default_after_initial(
        true, true, true, false
    ));
}

#[test]
fn deferred_only_dir_from_store_failure_recovers_to_default_tab_when_bad_dir_fails() {
    use crate::deep_link::Open;
    use crate::root::external::{DirTarget, ExternalQueue, resolve_dir_target};

    // Simulate cold start on StorePhase::Failed with `--dir <nonexistent>`.
    let missing = std::env::temp_dir().join("nekoterm-missing-deferred-dir-test");
    let _ = std::fs::remove_dir_all(&missing);
    let mut queue = ExternalQueue::default();
    assert!(queue.push(Open::Dir(missing.to_string_lossy().into_owned())));
    // StorePhase::Failed: `services_ready == false`, so `only_dir_initial` is deferred.
    let mut only_dir_initial = true;
    let mut ws_empty = true;
    assert!(!crate::root::Root::should_open_default_after_initial(
        ws_empty,
        true,
        only_dir_initial,
        false
    ));
    assert!(queue.next(false).is_none());
    assert!(!queue.is_idle());

    // User switches to Temporary Profile -> Store becomes ready -> pump_external runs.
    while let Some(o) = queue.next(true) {
        if let Open::Dir(raw) = o
            && let DirTarget::Open(_) = resolve_dir_target(&raw)
        {
            ws_empty = false;
        }
    }
    assert!(ws_empty, "bad --dir opened no tab");
    assert!(queue.is_idle());
    assert!(crate::root::Root::should_finish_deferred_only_dir(
        only_dir_initial,
        ws_empty,
        true,
        queue.is_idle()
    ));
    only_dir_initial = false;
    assert!(!crate::root::Root::should_finish_deferred_only_dir(
        only_dir_initial,
        ws_empty,
        true,
        queue.is_idle()
    ));

    // If the deferred `--dir` succeeded, no extra default tab is opened.
    let existing = tempfile::tempdir().expect("tempdir");
    assert!(queue.push(Open::Dir(existing.path().to_string_lossy().into_owned())));
    ws_empty = true;
    while let Some(Open::Dir(raw)) = queue.next(true) {
        if let DirTarget::Open(_) = resolve_dir_target(&raw) {
            ws_empty = false;
        }
    }
    assert!(!ws_empty);
    assert!(!crate::root::Root::should_finish_deferred_only_dir(
        true,
        ws_empty,
        true,
        queue.is_idle()
    ));

    // If a pending URL dialog is active (`!queue.is_idle()`), do not inject a local tab behind it.
    assert!(queue.push(Open::Url("ssh://host.example".into())));
    assert!(queue.next(true).is_some());
    assert!(!queue.is_idle());
    assert!(!crate::root::Root::should_finish_deferred_only_dir(
        true,
        true,
        true,
        queue.is_idle()
    ));
    queue.finish();
    assert!(queue.is_idle());
}

#[test]
fn start_up_writes_the_migration_once() {
    let store = Store::open_in_memory().unwrap();
    store
        .set_setting_raw("ui.window_backdrop", serde_json::json!("mica"))
        .unwrap();
    let o = load_opened(store.clone(), std::path::Path::new("x"))
        .ok()
        .unwrap();
    assert_eq!(crate::bg_effect::opacity(&o.settings), 85);
    assert_eq!(
        store.settings().unwrap().extra.get("ui.window_opacity"),
        Some(&serde_json::json!(85))
    );
    store.reset_setting("ui.window_opacity").unwrap();
    let o = load_opened(store, std::path::Path::new("x")).ok().unwrap();
    assert_eq!(
        crate::bg_effect::opacity(&o.settings),
        100,
        "a reset stays reset"
    );
}

#[test]
fn a_failed_migration_write_does_not_stop_the_store_opening() {
    let store = Store::open_in_memory().unwrap();
    store
        .set_setting_raw("ui.window_backdrop", serde_json::json!("mica"))
        .unwrap();
    // Writing the marker fails (a read-only or locked database, in effect).
    store
        .with_raw_for_tests(|c| {
            c.execute_batch(
                "CREATE TRIGGER no_marker BEFORE INSERT ON settings
                 WHEN NEW.key = 'appearance.migrated'
                 BEGIN SELECT RAISE(ABORT, 'read only'); END;",
            )
        })
        .unwrap();
    let Ok(o) = load_opened(store, std::path::Path::new("x")) else {
        panic!("opens anyway");
    };
    assert_eq!(
        crate::bg_effect::opacity(&o.settings),
        85,
        "the migrated values are used for this run"
    );
}

#[test]
fn altgr_digit_on_an_unrecognised_layout_is_text() {
    // German AltGr+7 = `{`, AltGr+Q = `@`; reported as ctrl+alt.
    assert!(crate::root::ctrl_alt_is_text(
        "7",
        Some("{"),
        true,
        true,
        false
    ));
    assert!(crate::root::ctrl_alt_is_text(
        "q",
        Some("@"),
        true,
        true,
        false
    ));
    // The digit itself (US layout) stays a shortcut, and so does a key with no text.
    assert!(!crate::root::ctrl_alt_is_text(
        "3",
        Some("3"),
        true,
        true,
        false
    ));
    assert!(!crate::root::ctrl_alt_is_text(
        "pageup", None, true, true, false
    ));
    // Only Ctrl+Alt without Shift; a control or empty text is not a character.
    assert!(!crate::root::ctrl_alt_is_text(
        "7",
        Some("{"),
        true,
        false,
        false
    ));
    assert!(!crate::root::ctrl_alt_is_text(
        "7",
        Some("{"),
        false,
        true,
        false
    ));
    // Shift does not make a character a shortcut (AltGr+Shift+7), a real chord still is one.
    assert!(crate::root::ctrl_alt_is_text(
        "7",
        Some("{"),
        true,
        true,
        true
    ));
    for (key, text) in [
        ("a", "\u{104}"),
        ("s", "\u{15a}"),
        ("x", "\u{179}"),
        ("d", "\u{110}"),
    ] {
        assert!(
            crate::root::ctrl_alt_is_text(key, Some(text), true, true, true),
            "AltGr+Shift+{key}"
        );
    }
    for (key, text) in [("a", "A"), ("s", "S"), ("x", "X")] {
        assert!(
            !crate::root::ctrl_alt_is_text(key, Some(text), true, true, true),
            "Ctrl+Alt+Shift+{key}"
        );
    }
    assert!(!crate::root::ctrl_alt_is_text(
        "7",
        Some("\u{1b}"),
        true,
        true,
        false
    ));
    assert!(!crate::root::ctrl_alt_is_text(
        "7",
        Some(""),
        true,
        true,
        false
    ));
    assert!(!crate::root::ctrl_alt_is_text(
        "7",
        Some("ab"),
        true,
        true,
        false
    ));
}

#[test]
fn plain_esc_is_never_bound_so_it_reaches_the_terminal_while_the_keychain_bar_shows() {
    // The key handler only consumes a key that the keymap binds (or a dialog/sidebar owner
    // takes): with the terminal owning the keyboard and the bar showing, Esc is neither.
    let k = crate::actions::Keymap::from_overrides(&Default::default());
    assert_eq!(
        k.lookup(&crate::actions::Chord::from_modifiers(
            "escape", false, false, false, false
        )),
        None
    );
    for a in crate::actions::listed() {
        for d in a.defaults() {
            assert_ne!(*d, "escape", "{a:?} must not take plain Esc");
        }
    }
    assert!(
        crate::actions::Action::CancelKeychainWait
            .defaults()
            .is_empty(),
        "the cancel action has no default chord: the Cancel button and the palette are the way"
    );
}

use crate::root::*;
struct Flag(std::sync::Arc<std::sync::atomic::AtomicBool>);
impl Drop for Flag {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

#[test]
fn prefetched_shell_is_used_only_for_the_default_shell() {
    let mut s = AppSettings::default();
    assert!(prefetch_usable(&s));
    s.default_shell = Some("  ".into());
    assert!(prefetch_usable(&s), "a blank shell means the default");
    s.default_shell = Some("cmd.exe".into());
    assert!(!prefetch_usable(&s));
    s.default_shell = None;
    s.default_shell_args = vec!["-l".into()];
    assert!(!prefetch_usable(&s));
    let mut s = AppSettings::default();
    crate::inband_ui::set_enabled(&mut s, false);
    assert!(!prefetch_usable(&s));
    let mut s = AppSettings::default();
    crate::tmux_ui::set_mode(&mut s, crate::tmux_ui::TmuxCcMode::Off);
    assert!(!prefetch_usable(&s));
    crate::tmux_ui::set_mode(&mut s, crate::tmux_ui::TmuxCcMode::Auto);
    assert!(!prefetch_usable(&s));
}

#[test]
fn plain_local_spec_equals_the_default_shell_spec() {
    let a = nekoterm_core::SpawnSpec::default_shell(80, 24);
    let b = flow::local_spawn_spec(None, &AppSettings::default(), 80, 24);
    assert_eq!(a.exec, b.exec);
    // Not equal to the profile's own arguments (e.g. PowerShell's `-NoLogo`): the tab path
    // replaces them with `default_shell_args`, so the prefetch must use `local_spawn_spec` too.
    assert_eq!(b.args, AppSettings::default().default_shell_args);
    assert_eq!(a.cwd, b.cwd);
    assert_eq!(a.env, b.env);
}

#[test]
fn hand_over_keeps_a_match_and_drops_a_mismatch() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let dropped = std::sync::Arc::new(AtomicBool::new(false));
    let kept = hand_over(Some(Flag(dropped.clone())), true);
    assert!(kept.is_some());
    assert!(!dropped.load(Ordering::SeqCst), "a match is not killed");
    drop(kept);
    assert!(dropped.load(Ordering::SeqCst));

    let dropped = std::sync::Arc::new(AtomicBool::new(false));
    assert!(hand_over(Some(Flag(dropped.clone())), false).is_none());
    assert!(
        dropped.load(Ordering::SeqCst),
        "a mismatch is dropped at once"
    );
    assert!(hand_over::<Flag>(None, true).is_none());
}

#[test]
fn reconnecting_a_live_session_always_asks_whatever_confirm_on_close_says() {
    // A key can reconnect a session that works fine (it ends it): ask. A session that is down
    // reconnects at once. The "confirm on close" setting is about closing, not about this.
    assert!(reconnect_asks(true));
    assert!(!reconnect_asks(false));
}

#[test]
fn a_theme_preview_does_not_pass_to_the_tab_that_takes_the_closed_ones_place() {
    assert!(!preview_survives_close(2, 2), "its own tab closed");
    assert!(preview_survives_close(0, 2), "another tab closed");
}

/// Stable test ids: the same number is the same pane within one test.
fn pid(n: usize) -> PaneId {
    use std::sync::{Mutex, OnceLock};
    static IDS: OnceLock<Mutex<Vec<PaneId>>> = OnceLock::new();
    let mut ids = IDS.get_or_init(Default::default).lock().expect("ids");
    while ids.len() <= n {
        ids.push(PaneId::alloc());
    }
    ids[n]
}

fn pend(b: &str, d: Dest) -> PendingConnect {
    PendingConnect {
        bookmark_id: b.into(),
        dest: d,
        label: b.into(),
        expect: None,
    }
}

#[test]
fn two_connects_waiting_for_an_unlock_are_both_kept() {
    let mut q = PendingQueue::default();
    assert!(q.push(pend("a", Dest::NewTab)));
    assert!(
        q.push(pend(
            "b",
            Dest::Pane {
                id: pid(7),
                fresh: false
            }
        )),
        "a second request no longer overwrites the first"
    );
    assert_eq!(q.len(), 2);
    assert!(
        !q.push(pend("a", Dest::NewTab)),
        "an identical request is not queued twice"
    );
    assert_eq!(q.len(), 2);
}

#[test]
fn a_refused_split_names_its_real_reason() {
    use tiles::Rect;
    // A tall, narrow pane (a Files pane beside a shell): side by side does not fit, down does.
    let tall = Rect::new(0.0, 0.0, 365.0, 590.0);
    assert_eq!(
        split_refusal(tall, Axis::Horizontal),
        Some(SplitRefusal::TooNarrow)
    );
    assert_eq!(split_refusal(tall, Axis::Vertical), None);
    // A wide, flat pane the other way round.
    let flat = Rect::new(0.0, 0.0, 900.0, 150.0);
    assert_eq!(
        split_refusal(flat, Axis::Vertical),
        Some(SplitRefusal::TooShort)
    );
    assert_eq!(split_refusal(flat, Axis::Horizontal), None);
    // Neither fits: the general message.
    let small = Rect::new(0.0, 0.0, 365.0, 150.0);
    assert_eq!(
        split_refusal(small, Axis::Horizontal),
        Some(SplitRefusal::NoRoom)
    );
    assert!(SplitRefusal::TooNarrow.message().contains("narrow"));
    assert!(SplitRefusal::TooShort.message().contains("short"));
}

#[test]
fn a_files_pane_waiting_for_an_unlock_goes_with_its_target_pane_and_places_like_a_split() {
    let at = |t: usize| Placement::Split {
        target: pid(t),
        axis: Axis::Horizontal,
    };
    assert_eq!(Dest::Files(at(1)).placement(), at(1));
    assert_eq!(
        Dest::Files(Placement::NewTab).placement(),
        Placement::NewTab
    );
    assert_eq!(split_target(&Dest::Files(at(2))), Some(pid(2)));
    assert_eq!(split_target(&Dest::Files(Placement::NewTab)), None);
    assert_eq!(split_target(&Dest::NewTab), None);
    let mut q = PendingQueue::default();
    assert!(q.push(pend("a", Dest::Files(at(1)))));
    assert!(q.push(pend("b", Dest::Files(at(2)))));
    assert!(q.push(pend("c", Dest::Files(Placement::NewTab))));
    q.drop_pane(pid(1));
    assert_eq!(
        q.take_all(),
        vec![
            pend("b", Dest::Files(at(2))),
            pend("c", Dest::Files(Placement::NewTab))
        ]
    );
}

#[test]
fn a_split_waiting_for_an_unlock_goes_with_its_target_pane() {
    let split = |t: usize, axis| Dest::Split {
        target: pid(t),
        axis,
    };
    let mut q = PendingQueue::default();
    assert!(q.push(pend("a", split(1, Axis::Horizontal))));
    assert!(q.push(pend("b", split(2, Axis::Vertical))));
    assert!(q.push(pend(
        "c",
        Dest::Pane {
            id: pid(1),
            fresh: false
        }
    )));
    // The target closes while the unlock dialog is up: its split and its reconnect are
    // dropped, the other pane's split stays.
    q.drop_pane(pid(1));
    assert_eq!(q.take_all(), vec![pend("b", split(2, Axis::Vertical))]);
}

#[test]
fn a_destination_names_where_the_new_pane_goes() {
    let t = pid(3);
    assert_eq!(Dest::NewTab.placement(), Placement::NewTab);
    assert_eq!(Dest::ActiveIfDead.placement(), Placement::NewTab);
    assert_eq!(
        Dest::Pane {
            id: t,
            fresh: false
        }
        .placement(),
        Placement::NewTab
    );
    assert_eq!(
        Dest::Pane { id: t, fresh: true }.placement(),
        Placement::NewTab
    );
    assert_eq!(
        Dest::Split {
            target: t,
            axis: Axis::Vertical
        }
        .placement(),
        Placement::Split {
            target: t,
            axis: Axis::Vertical
        }
    );
}

#[test]
fn a_newer_reconnect_of_the_same_tab_replaces_the_older() {
    let mut q = PendingQueue::default();
    q.push(pend(
        "a",
        Dest::Pane {
            id: pid(1),
            fresh: false,
        },
    ));
    q.push(pend(
        "b",
        Dest::Pane {
            id: pid(1),
            fresh: true,
        },
    ));
    let all = q.take_all();
    assert_eq!(
        all,
        vec![pend(
            "b",
            Dest::Pane {
                id: pid(1),
                fresh: true
            }
        )]
    );
    assert_eq!(
        q.len(),
        0,
        "taking the queue empties it: an unlock for another purpose finds nothing"
    );
}

#[test]
fn cancelling_or_closing_a_tab_clears_what_waited_for_it() {
    let mut q = PendingQueue::default();
    q.push(pend(
        "a",
        Dest::Pane {
            id: pid(1),
            fresh: false,
        },
    ));
    q.push(pend(
        "b",
        Dest::Pane {
            id: pid(2),
            fresh: false,
        },
    ));
    q.push(pend("c", Dest::NewTab));
    q.drop_pane(pid(1));
    assert_eq!(q.len(), 2);
    q.clear();
    assert_eq!(q.len(), 0);
    assert!(q.take_all().is_empty());
}

#[test]
fn a_save_offer_waits_in_the_same_queue_and_goes_with_its_tab() {
    let mut q = PendingQueue::default();
    assert!(q.push(pend("bm", Dest::SaveOffer(pid(4)))));
    assert!(
        !q.push(pend("bm", Dest::SaveOffer(pid(4)))),
        "one wait per offer"
    );
    q.push(pend(
        "bm",
        Dest::Pane {
            id: pid(4),
            fresh: false,
        },
    ));
    assert_eq!(
        q.len(),
        2,
        "a reconnect and an offer of the same tab are different purposes"
    );
    q.drop_pane(pid(4));
    assert_eq!(q.len(), 0, "closing the tab drops both");
}

#[test]
fn the_temporary_profile_never_uses_the_os_keychain() {
    let o = open_temporary().expect("temporary profile");
    assert_eq!(
        o.settings.secret_backend,
        nekoterm_store::settings::SecretBackendChoice::Vault
    );
}

#[test]
fn function_keys_are_recognised() {
    assert!(is_function_key("f1"));
    assert!(is_function_key("f12"));
    assert!(!is_function_key("f"));
    assert!(!is_function_key("fa"));
}

#[test]
fn open_failure_for_a_newer_database_is_flagged() {
    let dir = std::env::temp_dir().join(format!("nekoterm-root-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("dir");
    let db = dir.join(nekoterm_store::store::DB_FILE_NAME);
    {
        let c = rusqlite_probe::set_user_version(&db, 999);
        assert!(c, "could not prepare the fixture database");
    }
    let before = std::fs::read(&db).expect("read");
    let e = Store::open_in_dir(&dir).expect_err("must refuse");
    assert!(matches!(
        e,
        nekoterm_store::Error::SchemaTooNew { found: 999, .. }
    ));
    assert!(app::describe_store_error(&e).contains("nothing was changed"));
    // The refused database is not modified.
    assert_eq!(std::fs::read(&db).expect("read again"), before);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Minimal helper that sets `PRAGMA user_version` without a rusqlite dependency in this
/// crate: it uses the store's own error path by writing the SQLite header field directly.
mod rusqlite_probe {
    pub fn set_user_version(path: &std::path::Path, v: u32) -> bool {
        // A fresh database created by the store, then the header's user_version (offset 60) patched.
        let Ok(s) = nekoterm_store::Store::open(path) else {
            return false;
        };
        drop(s);
        let Ok(mut bytes) = std::fs::read(path) else {
            return false;
        };
        if bytes.len() < 100 {
            return false;
        }
        bytes[60..64].copy_from_slice(&v.to_be_bytes());
        // The WAL may hold the page; checkpointing happened on drop of the last connection.
        std::fs::write(path, bytes).is_ok()
    }
}

#[test]
fn a_withdrawn_offer_takes_its_wait_with_it_and_the_dialog_has_nothing_left_to_do() {
    let mut q = PendingQueue::default();
    q.push(pend("bm", Dest::SaveOffer(pid(4))));
    q.push(pend(
        "other",
        Dest::Pane {
            id: pid(2),
            fresh: false,
        },
    ));
    q.drop_offer(pid(4));
    assert_eq!(q.len(), 1, "the reconnect stays: it still needs the unlock");
    assert!(!q.is_empty());
    q.drop_offer(pid(4));
    q.drop_pane(pid(2));
    assert!(
        q.is_empty(),
        "nothing waits: the Unlock dialog opened for the queue closes itself"
    );
}

#[test]
fn the_unlock_dialog_lists_every_purpose_in_queue_order() {
    use crate::secrets_ui::UnlockPurpose as P;
    let mut q = PendingQueue::default();
    q.push(PendingConnect {
        bookmark_id: "a".into(),
        dest: Dest::NewTab,
        label: "alpha".into(),
        expect: None,
    });
    q.push(PendingConnect {
        bookmark_id: "b".into(),
        dest: Dest::SaveOffer(pid(1)),
        label: "beta".into(),
        expect: None,
    });
    assert_eq!(
        q.purposes(),
        vec![P::Use("alpha".into()), P::Save("beta".into())]
    );
}

// ---- Reconnect tabs after an update

struct Stub(String);
impl PaneEntry for Stub {
    fn pane_title(&self) -> &str {
        &self.0
    }
    fn set_pane_title(&mut self, t: String) {
        self.0 = t;
    }
}

#[test]
fn the_placeholder_closes_only_when_the_new_pane_was_placed() {
    let (old, new) = (pid(11), pid(12));
    let dest = Dest::Replace(old);
    assert_eq!(placeholder_to_close(&dest, Some(new)), Some(old));
    // A cancelled unlock, a deleted bookmark, a failed prepare or a placement that failed:
    // nothing was opened, so the placeholder stays.
    assert_eq!(placeholder_to_close(&dest, None), None);
    // Other destinations never close anything; a pane never closes itself.
    for d in [
        Dest::NewTab,
        Dest::ActiveIfDead,
        Dest::Pane {
            id: old,
            fresh: false,
        },
        Dest::SaveOffer(old),
    ] {
        assert_eq!(placeholder_to_close(&d, Some(new)), None, "{d:?}");
    }
    assert_eq!(placeholder_to_close(&dest, Some(old)), None);
}

#[test]
fn opening_before_closing_keeps_the_window_when_the_placeholder_is_the_last_tab() {
    let (old, new) = (pid(13), pid(14));
    let dest = Dest::Replace(old);
    // The fixed order: the new tab first, then the placeholder.
    let mut ws: Workspace<Stub> = Workspace::default();
    ws.push_tab(1, "Reconnect".into(), old, Stub("Reconnect".into()));
    ws.push_tab(2, "prod".into(), new, Stub("prod".into()));
    if let Some(gone) = placeholder_to_close(&dest, Some(new)) {
        ws.close_pane(gone);
    }
    assert!(
        !ws.is_empty(),
        "the window must stay (an empty one quits the app)"
    );
    assert_eq!(ws.tabs.len(), 1);
    // The old order left nothing: closing first empties the workspace.
    let mut ws: Workspace<Stub> = Workspace::default();
    ws.push_tab(1, "Reconnect".into(), old, Stub("Reconnect".into()));
    ws.close_pane(old);
    assert!(ws.is_empty());
}

#[test]
fn a_pending_replace_goes_with_its_placeholder_and_only_with_it() {
    let mut q = PendingQueue::default();
    q.push(pend("a", Dest::Replace(pid(15))));
    q.push(pend("b", Dest::Replace(pid(16))));
    q.drop_pane(pid(15));
    assert_eq!(q.take_all(), vec![pend("b", Dest::Replace(pid(16)))]);
    // It places like a new tab.
    assert_eq!(Dest::Replace(pid(1)).placement(), Placement::NewTab);
}

#[test]
fn a_connect_for_a_vanished_placeholder_opens_nothing() {
    let old = pid(17);
    assert!(stale_replace(&Dest::Replace(old), false));
    assert!(!stale_replace(&Dest::Replace(old), true));
    assert!(stale_replace(&Dest::ReplaceInPlace(old), false));
    assert!(!stale_replace(&Dest::ReplaceInPlace(old), true));
    // Only a replace can be stale this way.
    assert!(!stale_replace(&Dest::NewTab, false));
    assert!(!stale_replace(
        &Dest::Pane {
            id: old,
            fresh: false
        },
        false
    ));
}

#[test]
fn replace_in_place_places_in_place_and_drops_with_pane() {
    let id = pid(22);
    let dest = Dest::ReplaceInPlace(id);
    assert_eq!(dest.placement(), Placement::ReplaceInPlace(id));
    assert_eq!(placeholder_to_close(&dest, Some(pid(23))), None);
    let mut q = PendingQueue::default();
    q.push(pend("a", Dest::ReplaceInPlace(id)));
    q.push(pend("b", Dest::ReplaceInPlace(pid(24))));
    q.drop_pane(id);
    assert_eq!(q.take_all(), vec![pend("b", Dest::ReplaceInPlace(pid(24)))]);
}

#[test]
fn concurrent_shortcut_trust_checks_do_not_clobber_each_other() {
    let mut lookups = std::collections::HashSet::new();
    let mut modal_roles: Vec<ModalRole> = Vec::new();
    lookups.insert("ctrl-1 open-a".into());
    lookups.insert("ctrl-2 open-b".into());
    assert!(shortcut_is_pending(
        &lookups,
        modal_roles.iter(),
        "ctrl-1 open-a"
    ));
    assert!(shortcut_is_pending(
        &lookups,
        modal_roles.iter(),
        "ctrl-2 open-b"
    ));

    // Shortcut A finishes lookup and opens its modal: shortcut B remains guarded in flight.
    lookups.remove("ctrl-1 open-a");
    modal_roles.push(ModalRole::ShortcutTrust("ctrl-1 open-a".into()));
    assert!(shortcut_is_pending(
        &lookups,
        modal_roles.iter(),
        "ctrl-1 open-a"
    ));
    assert!(shortcut_is_pending(
        &lookups,
        modal_roles.iter(),
        "ctrl-2 open-b"
    ));

    // Closing shortcut A's modal unblocks only shortcut A while shortcut B is still pending.
    modal_roles.clear();
    assert!(!shortcut_is_pending(
        &lookups,
        modal_roles.iter(),
        "ctrl-1 open-a"
    ));
    assert!(shortcut_is_pending(
        &lookups,
        modal_roles.iter(),
        "ctrl-2 open-b"
    ));
}

#[test]
fn preview_drops_when_last_modal_or_last_settings_modal_closes() {
    assert!(should_drop_preview(&ModalRole::General, [].iter()));
    assert!(!should_drop_preview(
        &ModalRole::General,
        [ModalRole::Settings].iter()
    ));
    assert!(should_drop_preview(
        &ModalRole::Settings,
        [ModalRole::General].iter()
    ));
    assert!(!should_drop_preview(
        &ModalRole::Settings,
        [ModalRole::Settings].iter()
    ));
}

#[cfg(not(windows))]
fn add_test_notice_tab(
    r: &mut crate::root::Root,
    title: &str,
    window: &mut gpui::Window,
    cx: &mut gpui::Context<crate::root::Root>,
) -> crate::ui::panes::PaneId {
    use crate::notice_view::{NoticeEvent, NoticeKind, NoticeView};
    use crate::whats_new::WhatsNew;
    let id = crate::ui::panes::PaneId::alloc();
    let view = cx.new(|cx| {
        NoticeView::new(
            NoticeKind::WhatsNew(WhatsNew {
                version: "test".into(),
                notes: String::new(),
            }),
            cx,
        )
    });
    let sub = cx.subscribe_in(&view, window, |_, _, _: &NoticeEvent, _, _| {});
    assert!(r.push_tab(
        id,
        crate::root::Pane::Notice(view),
        title.into(),
        None,
        Default::default(),
        Default::default(),
        None,
        sub,
        crate::root::Placement::NewTab,
        window,
        cx,
    ));
    id
}

#[cfg(not(windows))]
fn add_test_notice_split(
    r: &mut crate::root::Root,
    target: crate::ui::panes::PaneId,
    title: &str,
    window: &mut gpui::Window,
    cx: &mut gpui::Context<crate::root::Root>,
) -> crate::ui::panes::PaneId {
    use crate::notice_view::{NoticeEvent, NoticeKind, NoticeView};
    use crate::whats_new::WhatsNew;
    let id = crate::ui::panes::PaneId::alloc();
    let view = cx.new(|cx| {
        NoticeView::new(
            NoticeKind::WhatsNew(WhatsNew {
                version: "test".into(),
                notes: String::new(),
            }),
            cx,
        )
    });
    let sub = cx.subscribe_in(&view, window, |_, _, _: &NoticeEvent, _, _| {});
    assert!(r.push_tab(
        id,
        crate::root::Pane::Notice(view),
        title.into(),
        None,
        Default::default(),
        Default::default(),
        None,
        sub,
        crate::root::Placement::Split {
            target,
            axis: crate::ui::panes::Axis::Horizontal,
        },
        window,
        cx,
    ));
    id
}

#[cfg(not(windows))]
fn test_ssh_start(target: &str, bookmark_id: Option<&str>) -> SshStart {
    let mut s = SshStart::from_args_in(
        &crate::ssh_view::SshArgs {
            target: target.into(),
            ..Default::default()
        },
        || Ok(Arc::new(nekoterm_core::ssh::SshConfig::default())),
    )
    .expect("start");
    s.bookmark_id = bookmark_id.map(str::to_string);
    s
}

#[cfg(not(windows))]
fn test_telnet_plan(host: &str, bookmark_id: Option<&str>) -> StreamPlan {
    StreamPlan {
        target: crate::streams::plan::StreamTarget::Telnet {
            session: nekoterm_store::model::TelnetSession {
                host: host.into(),
                port: 23,
                ..Default::default()
            },
            password: None,
        },
        label: host.into(),
        bookmark_id: bookmark_id.map(str::to_string),
        trust: None,
        log: None,
        terminal: Default::default(),
        notices: Vec::new(),
        private: false,
        external: Default::default(),
    }
}

#[cfg(not(windows))]
#[gpui::test]
fn root_drop_pane_on_tab_and_new_tab_clears_drag_hover_and_snap_state(
    cx: &mut gpui::TestAppContext,
) {
    use crate::root::{FloatDragKind, FloatDragSession, tab_menu::PaneDragHover};
    use crate::ui::floating::{FloatRect, SnapZone};
    use gpui::{VisualTestContext, px, size};

    let (root, cx): (_, &mut VisualTestContext) =
        cx.add_window_view(crate::root::Root::new_ready_for_test);
    cx.simulate_resize(size(px(1200.0), px(700.0)));
    cx.run_until_parked();

    root.update_in(cx, |r, window, cx| {
        let p1 = add_test_notice_tab(r, "t1", window, cx);
        let p2 = add_test_notice_split(r, p1, "t1b", window, cx);
        let _p3 = add_test_notice_tab(r, "t2", window, cx);
        let tab2_id = r.ws.tabs[1].id;
        r.select(0, window, cx);
        r.toggle_float_pane(p2, window, cx);

        // Simulate active FloatMoveDrag + SnapPreview + Tab hover, then drop onto Tab 2.
        r.float_drag = Some(FloatDragSession {
            pane_id: p2,
            kind: FloatDragKind::Move,
            start_rect: FloatRect::new(0.2, 0.2, 0.5, 0.5),
            start_x: 300.0,
            start_y: 200.0,
        });
        r.snap_preview = Some((p2, SnapZone::RightHalf));
        r.pane_drag_hover = Some(PaneDragHover::Tab {
            pane: p2,
            tab_id: tab2_id,
        });
        r.drop_pane_on_tab(p2, tab2_id, window, cx);
        assert!(r.float_drag.is_none());
        assert!(r.snap_preview.is_none());
        assert!(r.pane_drag_hover.is_none());
        assert_eq!(r.ws.tab_index_of(p2), Some(1));

        // Float p2 in Tab 2, simulate NewTab drop, verify all drag/hover/snap state clears.
        r.toggle_float_pane(p2, window, cx);
        r.float_drag = Some(FloatDragSession {
            pane_id: p2,
            kind: FloatDragKind::Move,
            start_rect: FloatRect::new(0.2, 0.2, 0.5, 0.5),
            start_x: 300.0,
            start_y: 200.0,
        });
        r.snap_preview = Some((p2, SnapZone::LeftHalf));
        r.pane_drag_hover = Some(PaneDragHover::NewTab { pane: p2 });
        r.drop_pane_on_new_tab(p2, window, cx);
        assert!(r.float_drag.is_none());
        assert!(r.snap_preview.is_none());
        assert!(r.pane_drag_hover.is_none());
        assert_eq!(r.ws.tabs.len(), 3);
    });
}

#[cfg(not(windows))]
#[gpui::test]
fn root_closing_dragged_pane_or_switching_tabs_cancels_drag_and_snap_state(
    cx: &mut gpui::TestAppContext,
) {
    use crate::root::{FloatDragKind, FloatDragSession, tab_menu::PaneDragHover};
    use crate::ui::floating::{FloatRect, SnapZone};
    use gpui::{VisualTestContext, px, size};

    let (root, cx): (_, &mut VisualTestContext) =
        cx.add_window_view(crate::root::Root::new_ready_for_test);
    cx.simulate_resize(size(px(1200.0), px(700.0)));
    cx.run_until_parked();

    root.update_in(cx, |r, window, cx| {
        let p1 = add_test_notice_tab(r, "t1", window, cx);
        let p2 = add_test_notice_split(r, p1, "t1b", window, cx);
        let _p3 = add_test_notice_tab(r, "t2", window, cx);
        r.select(0, window, cx);
        r.toggle_float_pane(p2, window, cx);

        let seed = |r: &mut crate::root::Root| {
            r.float_drag = Some(FloatDragSession {
                pane_id: p2,
                kind: FloatDragKind::Move,
                start_rect: FloatRect::new(0.2, 0.2, 0.5, 0.5),
                start_x: 300.0,
                start_y: 200.0,
            });
            r.snap_preview = Some((p2, SnapZone::TopHalf));
            r.pane_drag_hover = Some(PaneDragHover::NewTab { pane: p2 });
        };

        // Switching tabs mid-drag clears drag/snap/hover state.
        seed(r);
        r.select(1, window, cx);
        assert!(r.float_drag.is_none());
        assert!(r.snap_preview.is_none());
        assert!(r.pane_drag_hover.is_none());

        // Guard in update_float_drag clears stale drag for non-active tab.
        r.float_drag = Some(FloatDragSession {
            pane_id: p2,
            kind: FloatDragKind::Move,
            start_rect: FloatRect::new(0.2, 0.2, 0.5, 0.5),
            start_x: 300.0,
            start_y: 200.0,
        });
        r.snap_preview = Some((p2, SnapZone::TopHalf));
        r.update_float_drag(320.0, 210.0, 100.0, 100.0, false, true, window, cx);
        assert!(r.float_drag.is_none());
        assert!(r.snap_preview.is_none());

        // Switching back and arranging or toggling float cancels drag.
        r.select(0, window, cx);
        seed(r);
        r.arrange_tab(0, crate::ui::arrange::ArrangeMode::Cascade, window, cx);
        assert!(r.float_drag.is_none());
        assert!(r.snap_preview.is_none());
        assert!(r.pane_drag_hover.is_none());

        // Closing the dragged floating pane cancels drag/snap/hover state.
        seed(r);
        r.close_pane(p2, window, cx);
        assert!(r.float_drag.is_none());
        assert!(r.snap_preview.is_none());
        assert!(r.pane_drag_hover.is_none());
    });
}

#[cfg(not(windows))]
#[gpui::test]
async fn auto_reconnect_never_opens_unlock_or_bookmark_changed_dialogs(
    cx: &mut gpui::TestAppContext,
) {
    let store = Store::open_in_memory().expect("mem");
    let (root, cx) = cx.add_window_view(|w, cx| Root::new_in_memory_for_test(store, w, cx));

    let ssh_id = cx.update(|w, app| {
        root.update(app, |r, cx| {
            let id = r
                .open_ssh_at(
                    test_ssh_start("alice@one.example", Some("bm-1")),
                    SavedSecrets::default(),
                    Layers::default(),
                    None,
                    Placement::NewTab,
                    w,
                    cx,
                )
                .expect("ssh pane");
            if let Some(ps) = r.ws.pane_mut(id) {
                ps.fingerprint = Some("old-fp".into());
                if let Pane::Ssh(v) = &ps.view {
                    v.update(cx, |v, _| v.test_enter_attempting());
                }
            }
            id
        })
    });

    // 1. Auto-reconnect hitting NeedsUnlock must NOT open UnlockDialog, and cancels cleanly.
    cx.update(|w, app| {
        root.update(app, |r, cx| {
            r.on_prepared(
                "bm-1".into(),
                Dest::Pane {
                    id: ssh_id,
                    fresh: false,
                },
                None,
                true,
                crate::connect::flow::Prepared::NeedsUnlock {
                    bookmark_title: "bm-1".into(),
                },
                w,
                cx,
            );
        });
    });
    root.read_with(cx, |r, app| {
        assert!(
            r.modals.is_empty(),
            "auto-reconnect must not open UnlockDialog"
        );
        assert!(r.pending.is_empty());
        let Pane::Ssh(v) = &r.ws.pane(ssh_id).expect("pane").view else {
            panic!("ssh pane");
        };
        assert!(!v.read(app).is_auto_reconnect_attempting());
        assert!(!v.read(app).is_auto_reconnect_counting_down());
    });

    // 2. Auto-reconnect encountering a changed bookmark fingerprint must NOT open Confirm dialog.
    cx.update(|w, app| {
        root.update(app, |r, cx| {
            if let Some(ps) = r.ws.pane(ssh_id)
                && let Pane::Ssh(v) = &ps.view
            {
                let v = v.clone();
                v.update(cx, |v, _| v.test_enter_attempting());
            }
            let mut bm = nekoterm_store::Bookmark::new(
                "bm-1",
                nekoterm_store::Session::Ssh(nekoterm_store::model::SshSession {
                    host: "two.example".into(),
                    username: "alice".into(),
                    ..Default::default()
                }),
            );
            bm.id = "bm-1".into();
            let plan = crate::connect::plan_from_bookmark(&bm, &|_| None, &PlanDefaults::default())
                .expect("plan");
            let trust = Box::new(binding_trust::Trust {
                title: "bm-1".into(),
                fingerprint: "new-fp".into(),
                lines: Vec::new(),
            });
            r.on_prepared(
                "bm-1".into(),
                Dest::Pane {
                    id: ssh_id,
                    fresh: false,
                },
                None,
                true,
                crate::connect::flow::Prepared::Ssh {
                    bookmark: Box::new(bm),
                    plan: Box::new(plan),
                    saved: SavedSecrets::default(),
                    trust,
                    notes: Vec::new(),
                    left_behind: Default::default(),
                    degraded_secrets: false,
                    external: Default::default(),
                },
                w,
                cx,
            );
        });
    });
    root.read_with(cx, |r, app| {
        assert!(
            r.modals.is_empty(),
            "auto-reconnect must not open 'This bookmark changed' dialog"
        );
        let Pane::Ssh(v) = &r.ws.pane(ssh_id).expect("pane").view else {
            panic!("ssh pane");
        };
        assert!(!v.read(app).is_auto_reconnect_attempting());
        assert!(!v.read(app).is_auto_reconnect_counting_down());
    });

    // 3. Same guarantee for StreamView: auto-reconnect hitting NeedsUnlock never opens UnlockDialog.
    let stream_id = cx.update(|w, app| {
        root.update(app, |r, cx| {
            let id = r
                .open_stream_at(
                    test_telnet_plan("telnet.example", Some("bm-stream")),
                    Placement::NewTab,
                    w,
                    cx,
                )
                .expect("stream pane");
            if let Some(ps) = r.ws.pane(id)
                && let Pane::Stream(v) = &ps.view
            {
                let v = v.clone();
                v.update(cx, |v, _| v.test_enter_attempting());
            }
            r.on_prepared(
                "bm-stream".into(),
                Dest::Pane { id, fresh: false },
                None,
                true,
                crate::connect::flow::Prepared::NeedsUnlock {
                    bookmark_title: "bm-stream".into(),
                },
                w,
                cx,
            );
            id
        })
    });
    root.read_with(cx, |r, app| {
        assert!(r.modals.is_empty());
        let Pane::Stream(v) = &r.ws.pane(stream_id).expect("pane").view else {
            panic!("stream pane");
        };
        assert!(!v.read(app).is_auto_reconnect_attempting());
        assert!(!v.read(app).is_auto_reconnect_counting_down());
    });
}

#[test]
fn edited_tab_does_not_keep_its_original_bookmark() {
    assert_eq!(
        crate::root::live_bookmark(Some("bm-a"), false),
        Some("bm-a")
    );
    assert_eq!(crate::root::live_bookmark(Some("bm-a"), true), None);
    assert_eq!(crate::root::live_bookmark(None, true), None);
}

#[cfg(not(windows))]
#[gpui::test]
fn root_focus_pane_move_resize_active_and_border_inset(cx: &mut gpui::TestAppContext) {
    use crate::ui::floating::SnapZone;
    use crate::ui::tiles::{Dir, FocusTarget};
    use gpui::{VisualTestContext, px, size};

    let (root, cx): (_, &mut VisualTestContext) =
        cx.add_window_view(crate::root::Root::new_ready_for_test);
    cx.simulate_resize(size(px(1200.0), px(700.0)));
    cx.run_until_parked();

    root.update_in(cx, |r, window, cx| {
        let p1a = add_test_notice_tab(r, "t1a", window, cx);
        let _p1b = add_test_notice_split(r, p1a, "t1b", window, cx);
        let p2 = add_test_notice_tab(r, "t2", window, cx);
        r.snap_pane(p2, SnapZone::RightHalf, window, cx);
        assert_eq!(r.ws.active, 1);
        assert_eq!(r.ws.active_pane_id(), Some(p2));

        // Focus move Toward(Left) in Tab 2 must stay in Tab 2 and never jump to Tab 1's p1a.
        r.focus_pane_move(FocusTarget::Toward(Dir::Left), window, cx);
        assert_eq!(r.ws.active, 1);
        assert_eq!(r.ws.active_pane_id(), Some(p2));

        // Floating non-zoomed pane reserves 4px border inset; tiled pane reserves 0px.
        assert_eq!(r.pane_border_inset(p2), 4.0);
        assert_eq!(r.pane_border_inset(p1a), 0.0);

        // Keyboard ResizePane grows on Right/Down (from RightHalf right edge 1.0 -> shifts left
        // edge) and shrinks on Left.
        let before = r.ws.tabs[1].floating_pane(p2).unwrap().rect;
        assert!((before.w - 0.5).abs() < 1e-5);
        r.resize_active(Dir::Right, 5, window, cx);
        let grown = r.ws.tabs[1].floating_pane(p2).unwrap().rect;
        assert!((grown.w - 0.55).abs() < 1e-5);
        r.resize_active(Dir::Left, 5, window, cx);
        let shrunk = r.ws.tabs[1].floating_pane(p2).unwrap().rect;
        assert!((shrunk.w - 0.50).abs() < 1e-5);
    });
}

#[cfg(not(windows))]
#[gpui::test]
async fn store_ready_reloads_the_saved_marks_of_an_open_discovery_dialog(
    cx: &mut gpui::TestAppContext,
) {
    let store = Store::open_in_memory().expect("mem");
    let (root, cx) = cx.add_window_view(|w, cx| Root::new_in_memory_for_test(store, w, cx));
    cx.update(|w, app| {
        root.update(app, |r, cx| r.open_dialog(DialogKind::HostDiscovery, w, cx));
    });
    cx.run_until_parked();
    // A bookmark the open dialog has not loaded, as when it was opened before the store was
    // ready (its load then found no store and nothing asked again).
    cx.update(|_, app| {
        let bm = nekoterm_store::Bookmark::new(
            "saved box",
            nekoterm_store::Session::Ssh(nekoterm_store::model::SshSession {
                host: "100.64.0.5".into(),
                port: 22,
                ..Default::default()
            }),
        );
        crate::app::services(app)
            .expect("services")
            .store()
            .create_bookmark(bm)
            .expect("bookmark");
    });
    let dialog = root.read_with(cx, |r, _| {
        r.modals
            .iter()
            .find_map(|m| {
                m.view
                    .clone()
                    .downcast::<crate::host_discovery_ui::HostDiscoveryDialog>()
                    .ok()
            })
            .expect("discovery dialog open")
    });
    assert!(dialog.read_with(cx, |d, _| d.saved_titles()).is_empty());

    cx.update(|w, app| root.update(app, |r, cx| r.apply_runtime_store_ready(w, cx)));
    cx.run_until_parked();
    assert_eq!(
        dialog.read_with(cx, |d, _| d.saved_titles()),
        vec!["saved box".to_string()],
        "the store becoming ready must load the open dialog's saved marks"
    );
}

#[cfg(not(windows))]
#[gpui::test]
async fn an_edited_stream_tab_no_longer_belongs_to_its_bookmark(cx: &mut gpui::TestAppContext) {
    let store = Store::open_in_memory().expect("mem");
    let (root, cx) = cx.add_window_view(|w, cx| Root::new_in_memory_for_test(store, w, cx));
    cx.update(|w, app| {
        root.update(app, |r, cx| {
            let id = r
                .open_stream_at(
                    test_telnet_plan("one.example", Some("bm-a")),
                    Placement::NewTab,
                    w,
                    cx,
                )
                .expect("stream pane");
            let view = match r.ws.pane(id).map(|ps| &ps.view) {
                Some(Pane::Stream(v)) => v.clone(),
                _ => panic!("not a stream pane"),
            };
            if let Some(ps) = r.ws.pane_mut(id) {
                ps.quick_text = Some("telnet one.example".into());
            }
            {
                let ps = r.ws.pane(id).expect("pane");
                assert_eq!(ps.live_bookmark_id(cx), Some("bm-a"));
                assert_eq!(ps.live_quick_text(cx), Some("telnet one.example"));
            }
            view.update(cx, |v, cx| v.edit_target_for_test("two.example", 1, w, cx));
            let ps = r.ws.pane(id).expect("pane");
            // The root's own copies stay, but nothing that reconnects, tints, saves a layout or
            // restores after an update may read them for an edited tab.
            assert_eq!(ps.live_bookmark_id(cx), None);
            assert_eq!(ps.live_quick_text(cx), None);
        });
    });
}

/// The SSH pane of a test: the view behind `id`.
#[cfg(not(windows))]
fn ssh_of(r: &Root, id: PaneId) -> Entity<SshView> {
    match r.ws.pane(id).map(|ps| &ps.view) {
        Some(Pane::Ssh(v)) => v.clone(),
        _ => panic!("not an ssh pane"),
    }
}

/// The stream pane of a test: the view behind `id`.
#[cfg(not(windows))]
fn stream_of(r: &Root, id: PaneId) -> Entity<crate::streams::StreamView> {
    match r.ws.pane(id).map(|ps| &ps.view) {
        Some(Pane::Stream(v)) => v.clone(),
        _ => panic!("not a stream pane"),
    }
}

/// Saving a quick connect as a bookmark does not move the session anywhere: the Follow
/// identity stays, so a home learned before the save is kept. "Edit and retry" changes it.
#[cfg(not(windows))]
#[gpui::test]
async fn saving_a_quick_connect_keeps_its_follow_identity(cx: &mut gpui::TestAppContext) {
    let store = Store::open_in_memory().expect("mem");
    let (root, cx) = cx.add_window_view(|w, cx| Root::new_in_memory_for_test(store, w, cx));
    cx.update(|w, app| {
        root.update(app, |r, cx| {
            let id = r
                .open_ssh_at(
                    test_ssh_start("alice@one.example", None),
                    SavedSecrets::default(),
                    Layers::default(),
                    None,
                    Placement::NewTab,
                    w,
                    cx,
                )
                .expect("ssh pane");
            let v = ssh_of(r, id);
            v.update(cx, |v, _| v.cancel_connect_for_test());
            let before = v.read(cx).connection_identity();
            v.update(cx, |v, cx| {
                v.adopt_bookmark(
                    "bm-1".into(),
                    nekoterm_store::Destination::new("one.example", 22, "alice"),
                    cx,
                )
            });
            assert_eq!(
                v.read(cx).host_key(),
                files_toggle::HostKey::Bookmark("bm-1".into())
            );
            assert_eq!(
                v.read(cx).connection_identity(),
                before,
                "adoption is no retarget"
            );
            v.update(cx, |v, _| v.retarget_for_test("alice", "two.example", 22));
            assert_ne!(
                v.read(cx).connection_identity(),
                before,
                "Edit and retry is one"
            );
        });
    });
}

/// A quick tab sent elsewhere by "Edit and retry" is not offered to save its old address.
#[cfg(not(windows))]
#[gpui::test]
async fn an_edited_quick_tab_is_not_offered_to_save_its_old_address(cx: &mut gpui::TestAppContext) {
    let store = Store::open_in_memory().expect("mem");
    let (root, cx) = cx.add_window_view(|w, cx| Root::new_in_memory_for_test(store, w, cx));
    let id = cx.update(|w, app| {
        root.update(app, |r, cx| {
            let id = r
                .open_ssh_at(
                    test_ssh_start("alice@one.example", None),
                    SavedSecrets::default(),
                    Layers::default(),
                    None,
                    Placement::NewTab,
                    w,
                    cx,
                )
                .expect("ssh pane");
            if let Some(ps) = r.ws.pane_mut(id) {
                ps.quick_text = Some("alice@one.example".into());
            }
            assert!(r.quick_saves.track(id, "alice@one.example", false));
            ssh_of(r, id).update(cx, |v, _| v.retarget_for_test("alice", "two.example", 22));
            r.quick_established(id, cx);
            id
        })
    });
    cx.run_until_parked();
    root.read_with(cx, |r, app| {
        assert_eq!(r.quick_offer(id, app), None, "no offer for the old address");
    });
}

/// The bookmark saved from a quick tab's old address does not become the edited tab's: no
/// colour or profile from it (the view refuses it too).
#[cfg(not(windows))]
#[gpui::test]
async fn an_edited_quick_tab_does_not_take_the_saved_bookmark(cx: &mut gpui::TestAppContext) {
    let store = Store::open_in_memory().expect("mem");
    let (root, cx) = cx.add_window_view(|w, cx| Root::new_in_memory_for_test(store, w, cx));
    let id = cx.update(|w, app| {
        root.update(app, |r, cx| {
            let id = r
                .open_ssh_at(
                    test_ssh_start("alice@one.example", None),
                    SavedSecrets::default(),
                    Layers::default(),
                    None,
                    Placement::NewTab,
                    w,
                    cx,
                )
                .expect("ssh pane");
            if let Some(ps) = r.ws.pane_mut(id) {
                ps.quick_text = Some("alice@one.example".into());
            }
            // The offer was up before the edit; the user pressed Save, then edited the tab.
            assert!(r.quick_saves.track(id, "alice@one.example", false));
            assert!(r.quick_saves.established(id).is_some());
            r.quick_saves.checked(id, false);
            assert!(r.quick_saves.accept(id, 0).is_some());
            r.quick_saves.editing(id, Some(9_999));
            ssh_of(r, id).update(cx, |v, _| v.retarget_for_test("alice", "two.example", 22));
            id
        })
    });
    let profile = cx.update(|_, app| {
        let svc = crate::app::services(app).expect("services");
        let profile = svc
            .store()
            .create_profile("p", Default::default())
            .expect("profile");
        let mut b = nekoterm_store::Bookmark::ssh("one", "one.example", "alice");
        b.color = Some("#bookmark".into());
        b.profile_id = Some(profile.id.clone());
        svc.store().create_bookmark(b).expect("bookmark");
        profile
    });
    cx.update(|w, app| root.update(app, |r, cx| r.quick_editor_closed(9_999, w, cx)));
    cx.run_until_parked();
    root.read_with(cx, |r, app| {
        let ps = r.ws.pane(id).expect("pane");
        assert_eq!(ps.layers.tint, None, "no colour from the saved bookmark");
        assert_ne!(ps.layers.profile_id, Some(profile.id.clone()));
        assert_eq!(ps.fingerprint, None);
        assert!(matches!(
            ssh_of(r, id).read(app).host_key(),
            files_toggle::HostKey::Target { .. }
        ));
    });
}

/// A profile delete re-reads the bookmark of a tab; if the tab is edited before the read lands,
/// the bookmark's profile and colour are not applied to it.
#[cfg(not(windows))]
#[gpui::test]
async fn a_profile_reread_does_not_land_on_a_tab_edited_meanwhile(cx: &mut gpui::TestAppContext) {
    use nekoterm_store::profiles::{ProfileChange, ProfileChangeKind};
    let store = Store::open_in_memory().expect("mem");
    let used = store
        .create_profile("used", Default::default())
        .expect("profile");
    let later = store
        .create_profile("later", Default::default())
        .expect("profile");
    let mut b = nekoterm_store::Bookmark::ssh("one", "one.example", "u");
    b.color = Some("#bookmark".into());
    b.profile_id = Some(later.id.clone());
    let b = store.create_bookmark(b).expect("bookmark");
    let (root, cx) = cx.add_window_view(|w, cx| Root::new_in_memory_for_test(store, w, cx));
    let id = cx.update(|w, app| {
        root.update(app, |r, cx| {
            let id = r
                .open_stream_at(
                    test_telnet_plan("one.example", Some(&b.id)),
                    Placement::NewTab,
                    w,
                    cx,
                )
                .expect("stream pane");
            if let Some(ps) = r.ws.pane_mut(id) {
                ps.layers.profile_id = Some(used.id.clone());
                ps.layers.set_tint(Some("#opened".into()));
            }
            id
        })
    });
    let report = cx.update(|_, app| {
        crate::app::services(app)
            .expect("services")
            .store()
            .delete_profile(&used.id)
            .expect("delete")
    });
    cx.update(|w, app| {
        root.update(app, |r, cx| {
            r.on_profile_change(
                ProfileChange {
                    kind: ProfileChangeKind::Deleted,
                    ids: vec![used.id.clone()],
                    default_cleared: report.default_cleared,
                    bookmarks_cleared: report.bookmarks_cleared,
                },
                w,
                cx,
            );
            // Edit and retry before the read comes back.
            let v = stream_of(r, id);
            v.update(cx, |v, cx| v.edit_target_for_test("two.example", 23, w, cx));
        })
    });
    cx.run_until_parked();
    root.read_with(cx, |r, _| {
        let ps = r.ws.pane(id).expect("pane");
        assert_eq!(
            ps.layers.profile_id, None,
            "the deleted id is gone, nothing else"
        );
        assert_eq!(ps.layers.tint.as_deref(), Some("#opened"));
    });
}

/// A tint refresh read for a tab's bookmark does not land on the tab once it is edited.
#[cfg(not(windows))]
#[gpui::test]
async fn a_tint_reread_does_not_land_on_a_tab_edited_meanwhile(cx: &mut gpui::TestAppContext) {
    let store = Store::open_in_memory().expect("mem");
    let mut b = nekoterm_store::Bookmark::ssh("one", "one.example", "u");
    b.color = Some("#bookmark".into());
    let b = store.create_bookmark(b).expect("bookmark");
    let (root, cx) = cx.add_window_view(|w, cx| Root::new_in_memory_for_test(store, w, cx));
    let id = cx.update(|w, app| {
        root.update(app, |r, cx| {
            let id = r
                .open_stream_at(
                    test_telnet_plan("one.example", Some(&b.id)),
                    Placement::NewTab,
                    w,
                    cx,
                )
                .expect("stream pane");
            if let Some(ps) = r.ws.pane_mut(id) {
                ps.layers.set_tint(Some("#opened".into()));
            }
            r.refresh_tints(w, cx);
            let v = stream_of(r, id);
            v.update(cx, |v, cx| v.edit_target_for_test("two.example", 23, w, cx));
            id
        })
    });
    cx.run_until_parked();
    root.read_with(cx, |r, _| {
        let ps = r.ws.pane(id).expect("pane");
        assert_eq!(ps.layers.tint.as_deref(), Some("#opened"));
    });
}

/// Opening a bookmark "into the active tab if it is dead" reuses a dead tab of that bookmark,
/// but not one that "Edit and retry" sent elsewhere: that one is no longer the bookmark.
#[cfg(not(windows))]
#[gpui::test]
async fn a_dead_edited_tab_is_not_reused_for_its_old_bookmark(cx: &mut gpui::TestAppContext) {
    let store = Store::open_in_memory().expect("mem");
    let (root, cx) = cx.add_window_view(|w, cx| Root::new_in_memory_for_test(store, w, cx));
    cx.update(|w, app| {
        root.update(app, |r, cx| {
            // A dead tab of bm-a, not edited: reused.
            let a = r
                .open_stream_at(
                    test_telnet_plan("one.example", Some("bm-a")),
                    Placement::NewTab,
                    w,
                    cx,
                )
                .expect("stream pane");
            stream_of(r, a).update(cx, |v, _| v.end_for_test());
            let n = r.ws.panes().count();
            r.on_prepared(
                "bm-a".into(),
                Dest::ActiveIfDead,
                None,
                false,
                Prepared::Stream(Box::new(test_telnet_plan("one.example", Some("bm-a")))),
                w,
                cx,
            );
            assert_eq!(r.ws.panes().count(), n, "the dead tab was reused");
            assert_eq!(r.ws.active_pane_id(), Some(a));

            // A dead tab of bm-b that was edited to another host: a new tab opens.
            let b = r
                .open_stream_at(
                    test_telnet_plan("three.example", Some("bm-b")),
                    Placement::NewTab,
                    w,
                    cx,
                )
                .expect("stream pane");
            let v = stream_of(r, b);
            v.update(cx, |v, cx| {
                v.edit_target_for_test("four.example", 23, w, cx)
            });
            v.update(cx, |v, _| v.end_for_test());
            assert_eq!(r.ws.active_pane_id(), Some(b));
            let n = r.ws.panes().count();
            r.on_prepared(
                "bm-b".into(),
                Dest::ActiveIfDead,
                None,
                false,
                Prepared::Stream(Box::new(test_telnet_plan("three.example", Some("bm-b")))),
                w,
                cx,
            );
            assert_eq!(r.ws.panes().count(), n + 1, "a new tab, not the edited one");
            assert_ne!(r.ws.active_pane_id(), Some(b));
        });
    });
}

/// An edited tab is no longer its bookmark: when the profile it uses is deleted, it drops the
/// deleted id but does not take the bookmark's current profile or colour back.
#[cfg(not(windows))]
#[gpui::test]
async fn an_edited_tab_keeps_its_layers_when_its_profile_is_deleted(cx: &mut gpui::TestAppContext) {
    use nekoterm_store::profiles::{ProfileChange, ProfileChangeKind};
    let store = Store::open_in_memory().expect("mem");
    let used = store
        .create_profile("used", Default::default())
        .expect("profile");
    let later = store
        .create_profile("later", Default::default())
        .expect("profile");
    // The bookmark now names another profile and colour than the tab opened with.
    let mut b = nekoterm_store::Bookmark::ssh("one", "one.example", "u");
    b.color = Some("#bookmark".into());
    b.profile_id = Some(later.id.clone());
    let b = store.create_bookmark(b).expect("bookmark");
    let (root, cx) = cx.add_window_view(|w, cx| Root::new_in_memory_for_test(store, w, cx));
    let id = cx.update(|w, app| {
        root.update(app, |r, cx| {
            let id = r
                .open_stream_at(
                    test_telnet_plan("one.example", Some(&b.id)),
                    Placement::NewTab,
                    w,
                    cx,
                )
                .expect("stream pane");
            let view = match r.ws.pane(id).map(|ps| &ps.view) {
                Some(Pane::Stream(v)) => v.clone(),
                _ => panic!("not a stream pane"),
            };
            if let Some(ps) = r.ws.pane_mut(id) {
                ps.layers.profile_id = Some(used.id.clone());
                ps.layers.set_tint(Some("#opened".into()));
            }
            view.update(cx, |v, cx| v.edit_target_for_test("two.example", 23, w, cx));
            id
        })
    });
    let report = cx.update(|_, app| {
        crate::app::services(app)
            .expect("services")
            .store()
            .delete_profile(&used.id)
            .expect("delete")
    });
    cx.update(|w, app| {
        root.update(app, |r, cx| {
            r.on_profile_change(
                ProfileChange {
                    kind: ProfileChangeKind::Deleted,
                    ids: vec![used.id.clone()],
                    default_cleared: report.default_cleared,
                    bookmarks_cleared: report.bookmarks_cleared,
                },
                w,
                cx,
            )
        })
    });
    cx.run_until_parked();
    root.read_with(cx, |r, _| {
        let ps = r.ws.pane(id).expect("pane");
        assert_eq!(ps.layers.profile_id, None, "the deleted id is gone");
        assert_eq!(
            ps.layers.tint.as_deref(),
            Some("#opened"),
            "the edited tab keeps the colour it had"
        );
    });
}

#[cfg(not(windows))]
#[gpui::test]
async fn on_vault_locked_cancels_auto_reconnect_across_tabs_and_docks(
    cx: &mut gpui::TestAppContext,
) {
    let store = Store::open_in_memory().expect("mem");
    let (root, cx) = cx.add_window_view(|w, cx| Root::new_in_memory_for_test(store, w, cx));

    let (ssh_id, stream_id, dock_view) = cx.update(|w, app| {
        root.update(app, |r, cx| {
            let ssh_id = r
                .open_ssh_at(
                    test_ssh_start("alice@one.example", None),
                    SavedSecrets::default(),
                    Layers::default(),
                    None,
                    Placement::NewTab,
                    w,
                    cx,
                )
                .expect("ssh pane");
            let stream_id = r
                .open_stream_at(
                    test_telnet_plan("telnet.example", None),
                    Placement::NewTab,
                    w,
                    cx,
                )
                .expect("stream pane");

            let dock_id = PaneId::alloc();
            let dock_ssh = cx.new(|cx| {
                SshView::new(
                    test_ssh_start("alice@dock.example", None),
                    SavedSecrets::default(),
                    TermSettings::default(),
                    Arc::new(Theme::default()),
                    None,
                    w,
                    cx,
                )
            });
            let dock_sub = cx.subscribe(&dock_ssh, |_, _, _, _| {});
            r.docks.push(left::Dock {
                id: dock_id,
                owner: None,
                host: files_toggle::HostKey::Target {
                    user: "alice".into(),
                    host: "dock.example".into(),
                    port: 22,
                    private: false,
                },
                state: PaneState {
                    view: Pane::Ssh(dock_ssh.clone()),
                    title: "dock".into(),
                    osc: String::new(),
                    opened_from: OpenedFrom::new(None),
                    quick_text: None,
                    private: false,
                    layers: Layers::default(),
                    log: crate::streams::logging::LogMeta {
                        overrides: None,
                        host: "dock.example".into(),
                        kind: "ssh",
                        title: "dock".into(),
                        stopped: false,
                    },
                    fingerprint: None,
                    open_label: "dock".into(),
                    activity: Default::default(),
                    history_target: None,
                    broadcast_opt_out: false,
                    origin: LocalOrigin::DefaultShell,
                    _sub: Some(dock_sub),
                    flight: Default::default(),
                },
            });

            if let Some(ps) = r.ws.pane(ssh_id)
                && let Pane::Ssh(v) = &ps.view
            {
                let v = v.clone();
                v.update(cx, |v, _| {
                    v.test_arm_countdown();
                });
            }
            if let Some(ps) = r.ws.pane(stream_id)
                && let Pane::Stream(v) = &ps.view
            {
                let v = v.clone();
                v.update(cx, |v, _| {
                    v.test_arm_countdown();
                });
            }
            dock_ssh.update(cx, |v, _| {
                v.test_arm_countdown();
            });

            (ssh_id, stream_id, dock_ssh)
        })
    });

    root.read_with(cx, |r, app| {
        let Pane::Ssh(s) = &r.ws.pane(ssh_id).unwrap().view else {
            panic!("ssh");
        };
        let Pane::Stream(st) = &r.ws.pane(stream_id).unwrap().view else {
            panic!("stream");
        };
        assert!(s.read(app).is_auto_reconnect_counting_down());
        assert!(st.read(app).is_auto_reconnect_counting_down());
        assert!(dock_view.read(app).is_auto_reconnect_counting_down());
    });

    cx.update(|_, app| {
        root.update(app, |r, cx| r.on_vault_locked(cx));
    });

    root.read_with(cx, |r, app| {
        let Pane::Ssh(s) = &r.ws.pane(ssh_id).unwrap().view else {
            panic!("ssh");
        };
        let Pane::Stream(st) = &r.ws.pane(stream_id).unwrap().view else {
            panic!("stream");
        };
        assert!(!s.read(app).is_auto_reconnect_counting_down());
        assert!(!st.read(app).is_auto_reconnect_counting_down());
        assert!(!dock_view.read(app).is_auto_reconnect_counting_down());
    });
}

#[test]
fn ai_insert_triggers_confirm_for_bidi_and_combines_private_multiline_warnings() {
    let bidi = "echo hi\u{202E}txt";
    let bidi_clean = crate::view::quick_text_bytes(bidi);
    assert!(crate::root::ai_insert_needs_confirm(
        false,
        bidi,
        &bidi_clean
    ));
    let bidi_msg = crate::root::ai_insert_warning_message(false, bidi, &bidi_clean);
    assert!(bidi_msg.contains("bidirectional") || bidi_msg.contains("invisible"));

    let plain = "ls -la";
    let plain_clean = crate::view::quick_text_bytes(plain);
    assert!(!crate::root::ai_insert_needs_confirm(
        false,
        plain,
        &plain_clean
    ));
    assert!(crate::root::ai_insert_needs_confirm(
        true,
        plain,
        &plain_clean
    ));

    let multi = "echo one\necho two";
    let multi_clean = crate::view::quick_text_bytes(multi);
    let combined = crate::root::ai_insert_warning_message(true, multi, &multi_clean);
    assert!(combined.contains("Private"), "{combined}");
    assert!(combined.contains("multiple lines"), "{combined}");
}

#[test]
fn right_drawer_width_scales_within_bounds_for_small_and_large_viewports() {
    assert_eq!(crate::root::right_drawer_width(640.0), 640.0 * 0.42);
    assert_eq!(crate::root::right_drawer_width(780.0), 280.0);
    assert_eq!(crate::root::right_drawer_width(1280.0), 340.0);
    assert_eq!(crate::root::right_drawer_width(400.0), 240.0);
}

#[test]
fn new_tab_fresh_places_as_new_tab_and_does_not_replace() {
    assert_eq!(Dest::NewTabFresh.placement(), Placement::NewTab);
    assert_eq!(placeholder_to_close(&Dest::NewTabFresh, Some(pid(5))), None);
    assert!(!stale_replace(&Dest::NewTabFresh, false));
}

#[test]
fn dest_is_files_preserves_existing_files_pane_on_reconnect() {
    let p = pid(9);
    assert!(dest_is_files(&Dest::Files(Placement::NewTab), false));
    assert!(dest_is_files(
        &Dest::Pane {
            id: p,
            fresh: false
        },
        true
    ));
    assert!(!dest_is_files(
        &Dest::Pane {
            id: p,
            fresh: false
        },
        false
    ));
    assert!(!dest_is_files(&Dest::NewTab, false));
}

#[cfg(not(windows))]
#[gpui::test]
fn toggle_quick_commands_focuses_drawer_restores_after_dialog_esc_and_sidebar_symmetry(
    cx: &mut gpui::TestAppContext,
) {
    use crate::session::{Connected, EventSource, Session, SessionEvent};
    use crate::view::TerminalView;
    use gpui::{VisualTestContext, size};
    use nekoterm_store::{QuickCommandInput, Store};
    use std::sync::mpsc::channel;

    struct NullSession;
    impl Session for NullSession {
        fn write(&self, _data: &[u8]) {}
        fn resize(&self, _cols: u16, _rows: u16) {}
        fn close(&self) {}
    }
    struct Events(std::sync::mpsc::Receiver<SessionEvent>);
    impl EventSource for Events {
        fn recv(&mut self) -> Option<SessionEvent> {
            self.0.recv().ok()
        }
    }

    let store = Store::open_in_memory().unwrap();
    store
        .create_quick_command(&QuickCommandInput {
            name: "Echo".into(),
            text: "echo hi".into(),
            ..Default::default()
        })
        .unwrap();

    let (root, cx): (Entity<Root>, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
        let mut r = Root::new_in_memory_for_test(store, window, cx);
        let (_tx, rx) = channel();
        let term = cx.new(|cx| {
            TerminalView::from_connected_with(
                Default::default(),
                Arc::new(crate::theme::Theme::default()),
                "local".into(),
                Connected {
                    session: Arc::new(NullSession),
                    events: Box::new(Events(rx)),
                },
                None,
                80,
                24,
                cx,
            )
        });
        let pid = PaneId::alloc();
        let sub = cx.subscribe(&term, |_, _, _, _| {});
        let ps = PaneState {
            view: Pane::Local(term),
            title: "local".into(),
            osc: String::new(),
            opened_from: OpenedFrom::new(None),
            fingerprint: None,
            layers: Default::default(),
            log: Default::default(),
            private: false,
            quick_text: None,
            open_label: "local".into(),
            activity: Default::default(),
            history_target: None,
            broadcast_opt_out: false,
            origin: LocalOrigin::DefaultShell,
            _sub: Some(sub),
            flight: Default::default(),
        };
        r.ws.push_tab(1, "local".into(), pid, ps);
        r.intent = Some(Intent::ActivePane);
        r.sync_focus(window, cx);
        r
    });
    cx.simulate_resize(size(px(1200.0), px(720.0)));
    cx.run_until_parked();

    // Hide the sidebar on a wide window first to test symmetry.
    cx.update(|window, cx| {
        root.update(cx, |r, cx| {
            r.set_sidebar_visible(false, window, cx);
            assert!(!r.sidebar_visible);
            assert!(!r.sidebar_pref);
        });
    });
    cx.run_until_parked();

    // 1) ToggleQuickCommands auto-opens sidebar (without setting sidebar_pref) and focuses QuickDrawer.
    cx.update(|window, cx| {
        root.update(cx, |r, cx| {
            r.run_action(Action::ToggleQuickCommands, window, cx);
            assert!(r.sidebar_visible);
            assert!(r.quick_drawer_shown());
            assert!(
                !r.sidebar_pref,
                "auto-opening QuickDrawer must not overwrite SIDEBAR_VISIBLE pref"
            );
            assert_eq!(r.focus_state(window, cx).owner(), Layer::Sidebar);
            let qd_search = r.quick_drawer.read(cx).focus_handle(cx);
            assert!(qd_search.is_focused(window));
        });
    });
    cx.run_until_parked();

    // 2) Open a dialog from QuickDrawer (focus on + New button via Tab) and close it -> restores focus to QuickDrawer.
    cx.simulate_keystrokes("tab");
    cx.run_until_parked();
    cx.update(|window, cx| {
        root.update(cx, |r, cx| {
            assert!(r.quick_drawer.read(cx).has_focus(window, cx));
            assert!(!r.quick_drawer.read(cx).focus_handle(cx).is_focused(window));
            r.open_dialog(DialogKind::About, window, cx);
            assert_eq!(r.modals.len(), 1);
        });
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        root.update(cx, |r, cx| {
            let id = r.modals[0].id;
            r.remove_modal(id, window, cx);
            assert!(r.modals.is_empty());
            assert!(
                r.quick_drawer.read(cx).has_focus(window, cx),
                "closing dialog opened from QuickDrawer must restore focus to QuickDrawer"
            );
            assert_eq!(r.focus_state(window, cx).owner(), Layer::Sidebar);
        });
    });
    cx.run_until_parked();

    // 3) Set non-empty search while focus is on + New button (not search), press Esc once -> clears
    // search & stays in QuickDrawer; press Esc a second time -> returns focus to terminal pane.
    root.update(cx, |r, cx| {
        r.quick_drawer.update(cx, |qd, cx| {
            qd.search_field()
                .update(cx, |tf, cx| tf.set_text("Echo", cx));
        });
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    cx.update(|window, cx| {
        let r = root.read(cx);
        assert!(r.quick_drawer.read(cx).search_empty(cx));
        assert!(r.quick_drawer.read(cx).has_focus(window, cx));
        assert_eq!(r.focus_state(window, cx).owner(), Layer::Sidebar);
    });
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    cx.update(|window, cx| {
        let r = root.read(cx);
        assert!(!r.quick_drawer.read(cx).has_focus(window, cx));
        assert_eq!(r.focus_state(window, cx).owner(), Layer::Terminal);
    });

    // 4) Re-focus QuickDrawer via ToggleQuickCommands, then toggle off -> sidebar hides symmetrically.
    cx.update(|window, cx| {
        root.update(cx, |r, cx| {
            r.run_action(Action::ToggleQuickCommands, window, cx);
            assert!(!r.quick_drawer_shown());
            assert!(
                !r.sidebar_visible,
                "second ToggleQuickCommands must hide auto-opened sidebar"
            );
            assert!(!r.sidebar_pref);
            assert_eq!(r.focus_state(window, cx).owner(), Layer::Terminal);
        });
    });
}

#[cfg(not(windows))]
#[gpui::test]
fn floating_session_reconnect_plan_placement_and_needs_unlock_gate(cx: &mut gpui::TestAppContext) {
    use crate::notice_view::{NoticeEvent, NoticeKind, NoticeView};
    use crate::update::restore::{TabKind, TabRecord};
    use gpui::{VisualTestContext, px, size};

    let (root, cx): (_, &mut VisualTestContext) =
        cx.add_window_view(crate::root::Root::new_ready_for_test);
    cx.simulate_resize(size(px(1200.0), px(700.0)));
    cx.run_until_parked();

    root.update_in(cx, |r, window, cx| {
        let p1 = add_test_notice_tab(r, "tiled", window, cx);
        let notice = cx.new(|cx| {
            NoticeView::new(
                NoticeKind::SessionReconnect {
                    record: TabRecord {
                        title: "srv".into(),
                        name: None,
                        kind: TabKind::Bookmark { id: "bm-1".into() },
                    },
                    error: None,
                },
                cx,
            )
        });
        let sub = cx.subscribe_in(&notice, window, |_, _, _: &NoticeEvent, _, _| {});
        let fp_id = crate::ui::panes::PaneId::alloc();
        assert!(r.push_tab(
            fp_id,
            crate::root::Pane::Notice(notice.clone()),
            "srv".into(),
            None,
            Default::default(),
            Default::default(),
            None,
            sub,
            crate::root::Placement::Split {
                target: p1,
                axis: crate::root::Axis::Horizontal,
            },
            window,
            cx,
        ));
        r.toggle_float_pane(fp_id, window, cx);
        assert!(r.ws.tabs[0].floating_pane(fp_id).is_some());

        // D5a: plan_placement for ReplaceInPlace on a floating pane must succeed with its rect.
        let sz = r.plan_placement(
            crate::ui::panes::PaneId::alloc(),
            crate::root::Placement::ReplaceInPlace(fp_id),
            window,
            cx,
        );
        assert!(sz.is_some(), "floating ReplaceInPlace must resolve size");

        // D5c: NeedsUnlock in on_prepared keeps ReconnectGate busy while queued in pending,
        // and cancel_pending releases it.
        assert!(notice.update(cx, |v, cx| v.begin_reconnect(cx)));
        r.on_prepared(
            "bm-1".into(),
            crate::root::Dest::ReplaceInPlace(fp_id),
            None,
            false,
            crate::root::Prepared::NeedsUnlock {
                bookmark_title: "srv".into(),
            },
            window,
            cx,
        );
        assert!(!r.pending.is_empty());
        assert!(
            !notice.update(cx, |v, cx| v.begin_reconnect(cx)),
            "ReconnectGate must remain busy while waiting in pending"
        );
        r.cancel_pending(cx);
        assert!(
            notice.update(cx, |v, cx| v.begin_reconnect(cx)),
            "cancel_pending must clear ReconnectGate"
        );
        r.end_reconnect(fp_id, cx);
    });
}

#[cfg(not(windows))]
#[gpui::test]
fn push_modal_cancels_float_drag_and_blocks_pane_drops(cx: &mut gpui::TestAppContext) {
    use crate::root::{FloatDragKind, FloatDragSession, tab_menu::PaneDragHover};
    use crate::ui::floating::{FloatRect, SnapZone};
    use gpui::{VisualTestContext, px, size};

    let (root, cx): (_, &mut VisualTestContext) =
        cx.add_window_view(crate::root::Root::new_ready_for_test);
    cx.simulate_resize(size(px(1200.0), px(700.0)));
    cx.run_until_parked();

    root.update_in(cx, |r, window, cx| {
        let p1 = add_test_notice_tab(r, "t1", window, cx);
        let p2 = add_test_notice_split(r, p1, "t1b", window, cx);
        let _p3 = add_test_notice_tab(r, "t2", window, cx);
        let tab2_id = r.ws.tabs[1].id;
        r.select(0, window, cx);
        r.toggle_float_pane(p2, window, cx);

        r.float_drag = Some(FloatDragSession {
            pane_id: p2,
            kind: FloatDragKind::Move,
            start_rect: FloatRect::new(0.2, 0.2, 0.4, 0.4),
            start_x: 100.0,
            start_y: 100.0,
        });
        r.snap_preview = Some((p2, SnapZone::LeftHalf));
        r.pane_drag_hover = Some(PaneDragHover::Tab {
            pane: p2,
            tab_id: tab2_id,
        });

        // Opening a modal cancels active float/pane drags.
        r.run_action(Action::ShowAbout, window, cx);
        assert!(r.float_drag.is_none());
        assert!(r.snap_preview.is_none());
        assert!(r.pane_drag_hover.is_none());

        // While modal is open, drop_pane_on_tab / drop_pane_on_new_tab must be refused.
        r.drop_pane_on_tab(p2, tab2_id, window, cx);
        assert_eq!(r.ws.tab_index_of(p2), Some(0));
        r.drop_pane_on_new_tab(p2, window, cx);
        assert_eq!(r.ws.tabs.len(), 2);
    });
}

#[cfg(not(windows))]
#[gpui::test]
fn unlock_elsewhere_resumes_pending_and_closes_standalone_unlock_dialog(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{VisualTestContext, px, size};

    let (root, cx): (_, &mut VisualTestContext) =
        cx.add_window_view(crate::root::Root::new_ready_for_test);
    cx.simulate_resize(size(px(1200.0), px(700.0)));
    cx.run_until_parked();

    let p1 = root.update_in(cx, |r, window, cx| add_test_notice_tab(r, "t1", window, cx));
    cx.run_until_parked();

    // 1) Queue an UnlockQueue pending item, then simulate another window unlocking.
    root.update_in(cx, |r, window, cx| {
        r.on_prepared(
            "missing-bm".into(),
            crate::root::Dest::ReplaceInPlace(p1),
            None,
            false,
            crate::root::Prepared::NeedsUnlock {
                bookmark_title: "missing".into(),
            },
            window,
            cx,
        );
        assert!(r.unlock_queue_modal().is_some());
        assert!(!r.pending.is_empty());

        r.on_vault_unlocked_elsewhere(window, cx);
        assert!(r.unlock_queue_modal().is_none());
        assert!(r.pending.is_empty());
    });
    cx.run_until_parked();

    // 2) A standalone Unlock dialog (not an UnlockQueue) also closes on unlock elsewhere.
    root.update_in(cx, |r, window, cx| {
        r.open_dialog(
            DialogKind::Unlock {
                reason: "unlock".into(),
            },
            window,
            cx,
        );
        assert_eq!(r.modals.len(), 1);
        r.on_vault_unlocked_elsewhere(window, cx);
    });
    cx.run_until_parked();
    root.read_with(cx, |r, _| {
        assert_eq!(
            r.modals.len(),
            0,
            "D7a: standalone Unlock dialog must close when vault unlocks elsewhere"
        );
    });
}

#[cfg(not(windows))]
#[gpui::test]
fn unrelated_same_window_vault_unlocked_keeps_unlock_queue_and_pending(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{VisualTestContext, px, size};

    let (root, cx): (_, &mut VisualTestContext) =
        cx.add_window_view(crate::root::Root::new_ready_for_test);
    cx.simulate_resize(size(px(1200.0), px(700.0)));
    cx.run_until_parked();

    let p1 = root.update_in(cx, |r, window, cx| add_test_notice_tab(r, "t1", window, cx));
    cx.run_until_parked();

    let (queue_id, standalone_id) = root.update_in(cx, |r, window, cx| {
        // Queue a connect that needs vault unlock -> opens ModalRole::UnlockQueue.
        r.on_prepared(
            "missing-bm".into(),
            crate::root::Dest::ReplaceInPlace(p1),
            None,
            false,
            crate::root::Prepared::NeedsUnlock {
                bookmark_title: "missing".into(),
            },
            window,
            cx,
        );
        let queue_id = r
            .unlock_queue_modal()
            .expect("UnlockQueue modal should be open")
            .0;
        assert!(!r.pending.is_empty());

        // Open an unrelated standalone Unlock dialog in the same window.
        let standalone_id = r
            .open_dialog_id(
                DialogKind::Unlock {
                    reason: "unrelated unlock".into(),
                },
                window,
                cx,
            )
            .expect("standalone Unlock modal should open");
        assert_ne!(standalone_id, queue_id);
        assert_eq!(r.modals.len(), 2);

        // Emit VaultUnlocked from the unrelated modal (source != queue_id).
        r.handle_request(
            crate::app::AppRequest::VaultUnlocked,
            Some(standalone_id),
            window,
            cx,
        );
        (queue_id, standalone_id)
    });
    cx.run_until_parked();

    root.read_with(cx, |r, _| {
        assert_eq!(
            r.unlock_queue_modal().map(|(id, _)| id),
            Some(queue_id),
            "unrelated same-window VaultUnlocked must not close UnlockQueue modal"
        );
        assert!(
            !r.pending.is_empty(),
            "unrelated same-window VaultUnlocked must not cancel queued pending connects"
        );
        assert!(
            !r.modals.iter().any(|m| m.id == standalone_id),
            "standalone Unlock modal must still close on same-window VaultUnlocked"
        );
        assert_eq!(r.modals.len(), 1);
    });

    // Unlocking from the UnlockQueue modal itself must still resume pending and close it.
    root.update_in(cx, |r, window, cx| {
        r.handle_request(
            crate::app::AppRequest::VaultUnlocked,
            Some(queue_id),
            window,
            cx,
        );
    });
    cx.run_until_parked();
    root.read_with(cx, |r, _| {
        assert!(r.unlock_queue_modal().is_none());
        assert!(r.pending.is_empty());
    });
}

#[cfg(not(windows))]
#[gpui::test]
fn background_window_modal_or_deactivation_preserves_other_window_drag(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{VisualTestContext, px, size};

    let w1 = cx.add_window(crate::root::Root::new_ready_for_test);
    let w2 = cx.add_window(|w, cx| {
        let mut r = crate::root::Root::new(w, cx, Vec::new(), true);
        r.initial = None;
        r.sidebar_visible = false;
        r
    });
    cx.run_until_parked();

    let _ = w1.update(cx, |r, window, cx| {
        add_test_notice_tab(r, "w1-t1", window, cx);
        add_test_notice_tab(r, "w1-t2", window, cx);
    });
    let _ = w2.update(cx, |r, window, cx| {
        add_test_notice_tab(r, "w2-t1", window, cx);
        window.activate_window();
    });
    cx.run_until_parked();

    let mut vcx1 = VisualTestContext::from_window(w1.into(), cx);
    vcx1.simulate_resize(size(px(1200.0), px(700.0)));
    vcx1.refresh().expect("draw w1");

    let tab0_center = vcx1.read(|app| {
        let r1 = w1.entity(app).expect("r1").read(app);
        r1.tab_bounds_for_test(0).expect("tab 0 bounds").center()
    });

    // Start an active GPUI TabDrag owned by Window 1 while Window 2 is active, then activate
    // Window 1 so Window 2's `observe_window_activation` deactivation branch runs.
    vcx1.simulate_mouse_down(
        tab0_center,
        gpui::MouseButton::Left,
        gpui::Modifiers::none(),
    );
    vcx1.simulate_mouse_move(
        gpui::point(tab0_center.x + px(16.0), tab0_center.y),
        gpui::MouseButton::Left,
        gpui::Modifiers::none(),
    );
    assert!(
        vcx1.read(|app| app.has_active_drag()),
        "Window 1 tab drag must be active"
    );
    let _ = w1.update(&mut vcx1, |_, window, _| {
        window.activate_window();
    });
    vcx1.run_until_parked();
    assert!(
        vcx1.read(|app| app.has_active_drag()),
        "deactivating non-owning Window 2 must not cancel Window 1's active drag"
    );

    // Opening a modal in background Window 2 must NOT cancel Window 1's active drag.
    let _ = w2.update(&mut vcx1, |r2, window, cx| {
        r2.open_dialog(DialogKind::About, window, cx);
        assert_eq!(r2.modals.len(), 1);
    });
    assert!(
        vcx1.read(|app| app.has_active_drag()),
        "push_modal in background Window 2 must not cancel Window 1's active drag"
    );

    // Calling cancel_pane_drag on background Window 2 must NOT cancel Window 1's active drag.
    let _ = w2.update(&mut vcx1, |r2, window, cx| {
        r2.cancel_pane_drag(window, cx);
    });
    assert!(
        vcx1.read(|app| app.has_active_drag()),
        "cancel_pane_drag in background Window 2 must not cancel Window 1's active drag"
    );

    // Opening a modal in the drag-owning Window 1 MUST cancel its own active drag.
    let _ = w1.update(&mut vcx1, |r1, window, cx| {
        r1.open_dialog(DialogKind::About, window, cx);
        assert_eq!(r1.modals.len(), 1);
    });
    assert!(
        !vcx1.read(|app| app.has_active_drag()),
        "push_modal in drag-owning Window 1 must cancel its active drag"
    );

    // Dismiss Window 1's modal, start a fresh drag in Window 1, and verify that deactivating
    // the drag-owning Window 1 itself still cancels its own drag.
    let _ = w1.update(&mut vcx1, |r1, window, cx| {
        let id = r1.modals[0].id;
        r1.remove_modal(id, window, cx);
    });
    vcx1.refresh().expect("redraw w1");
    vcx1.simulate_mouse_down(
        tab0_center,
        gpui::MouseButton::Left,
        gpui::Modifiers::none(),
    );
    vcx1.simulate_mouse_move(
        gpui::point(tab0_center.x + px(16.0), tab0_center.y),
        gpui::MouseButton::Left,
        gpui::Modifiers::none(),
    );
    assert!(
        vcx1.read(|app| app.has_active_drag()),
        "second Window 1 tab drag must be active"
    );
    vcx1.deactivate_window();
    vcx1.run_until_parked();
    assert!(
        !vcx1.read(|app| app.has_active_drag()),
        "deactivating drag-owning Window 1 must cancel its own active drag"
    );
}

#[cfg(not(windows))]
#[gpui::test]
fn c7_split_of_independent_non_files_ssh_pane_stays_independent(cx: &mut gpui::TestAppContext) {
    use gpui::{VisualTestContext, px, size};
    use nekoterm_store::model::SshSession;
    use nekoterm_store::{Bookmark, Session};

    let (root, cx): (_, &mut VisualTestContext) =
        cx.add_window_view(crate::root::Root::new_ready_for_test);
    cx.simulate_resize(size(px(1200.0), px(700.0)));
    cx.run_until_parked();

    root.update_in(cx, |r, window, cx| {
        let bm = Bookmark::new(
            "host.example",
            Session::Ssh(SshSession {
                host: "host.example".into(),
                port: 22,
                username: "user".into(),
                ..Default::default()
            }),
        );
        let bm = crate::app::services(cx)
            .unwrap()
            .store()
            .create_bookmark(bm)
            .unwrap();

        let mut start = test_ssh_start("host.example", Some(&bm.id));
        start.force_new_connection = true;
        let parent_id = r
            .open_ssh_at(
                start,
                Default::default(),
                Default::default(),
                None,
                crate::root::Placement::NewTab,
                window,
                cx,
            )
            .expect("open parent ssh");
        let parent_view = match &r.ws.pane(parent_id).unwrap().view {
            crate::root::Pane::Ssh(v) => v.clone(),
            _ => panic!("expected ssh pane"),
        };
        assert!(parent_view.read(cx).is_independent());

        let svc = crate::app::services(cx).unwrap();
        let prepared = crate::connect::flow::prepare(&svc, &bm.id, &Default::default(), None);
        let fp = prepared.trust().map(|t| t.fingerprint.clone());
        if let Some(ps) = r.pane_any_mut(parent_id) {
            ps.fingerprint = fp.clone();
        }
        let before_count = r.ws.tabs[0].all_panes().len();
        r.on_prepared(
            bm.id.clone(),
            crate::root::Dest::Split {
                target: parent_id,
                axis: crate::root::Axis::Horizontal,
            },
            fp,
            false,
            prepared,
            window,
            cx,
        );
        let panes = r.ws.tabs[0].all_panes();
        assert_eq!(panes.len(), before_count + 1);
        let child_id = panes.into_iter().find(|id| *id != parent_id).unwrap();
        let child_view = match &r.ws.pane(child_id).unwrap().view {
            crate::root::Pane::Ssh(v) => v.clone(),
            _ => panic!("expected child ssh pane"),
        };
        assert!(
            child_view.read(cx).is_independent(),
            "C7: split of independent SSH pane must stay independent even when non-Files"
        );
    });
}

#[cfg(not(windows))]
#[gpui::test]
fn g5_connect_pane_with_mode_marks_remote_desktop_for_reconnect(cx: &mut gpui::TestAppContext) {
    use crate::remote_desktop_view::{
        RemoteDesktopPlan, RemoteDesktopView, RemoteDesktopViewEvent,
    };
    use gpui::{VisualTestContext, px, size};
    use nekoterm_core::remote_desktop::RemoteDesktopProtocol;

    let (root, cx): (_, &mut VisualTestContext) =
        cx.add_window_view(crate::root::Root::new_ready_for_test);
    cx.simulate_resize(size(px(1200.0), px(700.0)));
    cx.run_until_parked();

    let pane_and_view = root.update_in(cx, |r, window, cx| {
        let bm = nekoterm_store::Bookmark::new(
            "rdp",
            nekoterm_store::Session::Vnc(nekoterm_store::model::VncSession {
                host: "127.0.0.1".into(),
                port: 5900,
                ..Default::default()
            }),
        );
        let bm = crate::app::services(cx)
            .unwrap()
            .store()
            .create_bookmark(bm)
            .unwrap();

        // Start as RDP with a username and no password -> enters Phase::NeedPassword (live,
        // non-down, with restart_guard disarmed) so restart() is rejected unless mark_reconnect()
        // was called.
        let plan = RemoteDesktopPlan {
            protocol: RemoteDesktopProtocol::Rdp,
            host: "127.0.0.1".into(),
            port: 3389,
            username: "alice".into(),
            domain: None,
            password: None,
            width: 800,
            height: 600,
            tls_accept_self_signed: false,
            security_mode: nekoterm_core::remote_desktop::RdpSecurityMode::Auto,
            clipboard_mode: nekoterm_core::remote_desktop::RdpClipboardMode::Off,
            gfx: false,
            play_sound: false,
            clipboard_images: false,
            vnc_quality: nekoterm_core::remote_desktop::VncQuality::High,
            start_toggles: crate::remote_desktop_view::SessionToggles {
                auto_resize: true,
                view_only: false,
                scale_to_fit: false,
            },
            label: "rdp".into(),
            bookmark_id: Some(bm.id.clone()),
            trust: None,
            terminal: Default::default(),
            notices: Vec::new(),
            private: false,
            external: Default::default(),
        };
        let settings = r.term_settings(&Default::default(), cx);
        let tid = r.theme_id_of(&Default::default(), None, true).to_string();
        let theme = r.renderer_theme(&tid, &settings);
        let view = cx.new(|cx| RemoteDesktopView::new(plan, settings, theme, None, window, cx));
        let id = crate::ui::panes::PaneId::alloc();
        let sub = cx.subscribe_in(&view, window, |_, _, _: &RemoteDesktopViewEvent, _, _| {});
        let svc = crate::app::services(cx).unwrap();
        let fp = crate::connect::flow::prepare(&svc, &bm.id, &Default::default(), None)
            .trust()
            .map(|t| t.fingerprint.clone());
        assert!(r.push_tab(
            id,
            crate::root::Pane::RemoteDesktop(view.clone()),
            "rdp".into(),
            Some(bm.id.clone()),
            Default::default(),
            Default::default(),
            None,
            sub,
            crate::root::Placement::NewTab,
            window,
            cx,
        ));
        if let Some(ps) = r.pane_any_mut(id) {
            ps.fingerprint = fp;
        }
        assert!(view.read(cx).has_prompt());
        r.connect_pane_with_mode(id, false, false, window, cx);
        (id, view)
    });
    cx.run_until_parked();
    root.read_with(cx, |_, cx| {
        assert!(
            !pane_and_view.1.read(cx).has_prompt(),
            "G5: connect_pane_with_mode must call mark_reconnect so restart transitions off NeedPassword"
        );
    });
}

#[cfg(test)]
mod active_menu_stale_tests {
    use super::super::super::{MenuStaleContext, MenuStaleRule};
    use crate::ui::panes::PaneId;

    fn fresh_ctx() -> MenuStaleContext {
        MenuStaleContext {
            window_active: true,
            palette_open: false,
            modals_open: false,
            pane_question_open: false,
            toolbar_editor_open: false,
            toolbar_visible: true,
        }
    }

    #[test]
    fn window_and_overlays_rule_reacts_to_base_staleness_only() {
        let eval = |ctx| {
            MenuStaleRule::WindowAndOverlays.is_stale(ctx, |_| true, |_| true, |_| true, || true)
        };
        assert!(!eval(fresh_ctx()));
        assert!(eval(MenuStaleContext {
            window_active: false,
            ..fresh_ctx()
        }));
        assert!(eval(MenuStaleContext {
            palette_open: true,
            ..fresh_ctx()
        }));
        assert!(eval(MenuStaleContext {
            modals_open: true,
            ..fresh_ctx()
        }));
        assert!(eval(MenuStaleContext {
            pane_question_open: true,
            ..fresh_ctx()
        }));
        assert!(eval(MenuStaleContext {
            toolbar_editor_open: true,
            ..fresh_ctx()
        }));
        // Toolbar hidden alone does not invalidate WindowAndOverlays menus.
        assert!(!eval(MenuStaleContext {
            toolbar_visible: false,
            ..fresh_ctx()
        }));
    }

    #[test]
    fn base_overlay_guards_invalidate_every_rule_variant() {
        let p = PaneId::alloc();
        let all_rules = [
            MenuStaleRule::WindowAndOverlays,
            MenuStaleRule::ActivePane(p),
            MenuStaleRule::PaneInActiveTab(p),
            MenuStaleRule::TabPresent(7),
            MenuStaleRule::AnyTabPresent,
            MenuStaleRule::ToolbarVisible,
        ];
        let overlays = [
            MenuStaleContext {
                pane_question_open: true,
                ..fresh_ctx()
            },
            MenuStaleContext {
                toolbar_editor_open: true,
                ..fresh_ctx()
            },
        ];
        for rule in all_rules {
            assert!(
                !rule.is_stale(fresh_ctx(), |_| true, |_| true, |_| true, || true),
                "{rule:?} should not be stale under fresh_ctx"
            );
            for ctx in overlays {
                assert!(
                    rule.is_stale(ctx, |_| true, |_| true, |_| true, || true),
                    "{rule:?} must be stale under {ctx:?}"
                );
            }
        }
    }

    #[test]
    fn active_pane_and_pane_in_active_tab_rules() {
        let p = PaneId::alloc();
        let other = PaneId::alloc();
        assert!(!MenuStaleRule::ActivePane(p).is_stale(
            fresh_ctx(),
            |id| id == p,
            |_| false,
            |_| false,
            || false,
        ));
        assert!(MenuStaleRule::ActivePane(p).is_stale(
            fresh_ctx(),
            |id| id == other,
            |_| true,
            |_| true,
            || true,
        ));
        assert!(!MenuStaleRule::PaneInActiveTab(p).is_stale(
            fresh_ctx(),
            |_| false,
            |id| id == p,
            |_| false,
            || false,
        ));
        assert!(MenuStaleRule::PaneInActiveTab(p).is_stale(
            fresh_ctx(),
            |_| true,
            |id| id == other,
            |_| true,
            || true,
        ));
    }

    #[test]
    fn tab_present_and_any_tab_present_rules() {
        assert!(!MenuStaleRule::TabPresent(7).is_stale(
            fresh_ctx(),
            |_| false,
            |_| false,
            |id| id == 7,
            || false,
        ));
        assert!(MenuStaleRule::TabPresent(7).is_stale(
            fresh_ctx(),
            |_| true,
            |_| true,
            |id| id == 8,
            || true,
        ));
        assert!(!MenuStaleRule::AnyTabPresent.is_stale(
            fresh_ctx(),
            |_| false,
            |_| false,
            |_| false,
            || true,
        ));
        assert!(MenuStaleRule::AnyTabPresent.is_stale(
            fresh_ctx(),
            |_| true,
            |_| true,
            |_| true,
            || false,
        ));
    }

    #[test]
    fn toolbar_visible_rule() {
        assert!(!MenuStaleRule::ToolbarVisible.is_stale(
            fresh_ctx(),
            |_| false,
            |_| false,
            |_| false,
            || false,
        ));
        assert!(MenuStaleRule::ToolbarVisible.is_stale(
            MenuStaleContext {
                toolbar_visible: false,
                ..fresh_ctx()
            },
            |_| true,
            |_| true,
            |_| true,
            || true,
        ));
        assert!(MenuStaleRule::ToolbarVisible.is_stale(
            MenuStaleContext {
                toolbar_editor_open: true,
                ..fresh_ctx()
            },
            |_| true,
            |_| true,
            |_| true,
            || true,
        ));
    }
}

#[cfg(not(windows))]
#[gpui::test]
fn an_unapproved_reference_asks_on_connect_and_never_on_an_automatic_reconnect(
    cx: &mut gpui::TestAppContext,
) {
    use crate::ext_connect::fakes::{Fake, enable_pass};
    let store = nekoterm_store::Store::open_in_memory().expect("store");
    enable_pass(&store);
    let mut b = nekoterm_store::Bookmark::ssh("box", "one.example", "tester");
    b.external_refs
        .insert("password".into(), "pass://box".into());
    let b = store.create_bookmark(b).expect("bookmark");
    let for_root = store.clone();
    let (root, cx): (_, &mut gpui::VisualTestContext) =
        cx.add_window_view(|w, cx| Root::new_in_memory_for_test(for_root, w, cx));
    cx.run_until_parked();
    let shown = crate::ext_connect::ExtRef {
        owner: b.id.clone(),
        slot: "password".into(),
        reference: "pass://box".into(),
        dest: "d".into(),
        use_: crate::ext_connect::Use::Password(0),
        receiver: "one.example".into(),
    };
    let fake = Fake::giving("x");
    for auto in [true, false] {
        cx.update(|w, app| {
            root.update(app, |r, cx| {
                r.ask_external(
                    b.id.clone(),
                    Dest::NewTab,
                    None,
                    auto,
                    vec![shown.clone()],
                    "box".into(),
                    w,
                    cx,
                );
            });
        });
        root.read_with(cx, |r, _| {
            assert_eq!(r.modals.is_empty(), auto, "auto: {auto}");
            assert!(
                r.toast_log
                    .iter()
                    .any(|t| t.contains("was not reconnected")),
                "{:?}",
                r.toast_log
            );
        });
    }
    assert_eq!(fake.count(), 0);
    assert!(
        store
            .ext_secret_approval(&b.id, "password")
            .expect("read")
            .is_none(),
        "asking records nothing"
    );
}

/// A root with a bookmark per title, each with a reference nobody allowed yet. The address
/// refuses at once.
#[cfg(not(windows))]
fn with_references<'a>(
    titles: &[&str],
    cx: &'a mut gpui::TestAppContext,
) -> (
    gpui::Entity<Root>,
    nekoterm_store::Store,
    Vec<nekoterm_store::Bookmark>,
    &'a mut gpui::VisualTestContext,
) {
    let store = nekoterm_store::Store::open_in_memory().expect("store");
    crate::ext_connect::fakes::enable_pass(&store);
    let marks = titles
        .iter()
        .map(|t| {
            let mut b = nekoterm_store::Bookmark::ssh(*t, "127.0.0.1", "tester");
            if let nekoterm_store::Session::Ssh(s) = &mut b.session {
                s.port = 1;
            }
            b.external_refs
                .insert("password".into(), format!("pass://{t}"));
            store.create_bookmark(b).expect("bookmark")
        })
        .collect();
    let for_root = store.clone();
    let (root, cx) = cx.add_window_view(|w, cx| Root::new_in_memory_for_test(for_root, w, cx));
    // Nothing of this test reaches a real password manager.
    cx.update(|_, app| {
        let svc = crate::app::services(app).expect("services");
        app.set_global(svc.with_ext_lookup(crate::ext_connect::fakes::Fake::giving("x")));
    });
    cx.run_until_parked();
    (root, store, marks, cx)
}

/// The open question about manager entries; never more than one.
#[cfg(not(windows))]
fn entry_question(
    root: &gpui::Entity<Root>,
    cx: &mut gpui::VisualTestContext,
) -> Option<(u64, String, gpui::Entity<crate::confirm::ConfirmDialog>)> {
    cx.run_until_parked();
    root.read_with(cx, |r, cx| {
        let open: Vec<_> = r
            .modals
            .iter()
            .filter(|m| m.role == ModalRole::ExternalAsk)
            .collect();
        assert!(open.len() <= 1, "{} questions at once", open.len());
        open.first().map(|m| {
            let d = m.view.clone().downcast::<crate::confirm::ConfirmDialog>();
            let d = d.expect("a confirm dialog");
            (m.id, d.read(cx).message_for_test(), d.clone())
        })
    })
}

#[cfg(not(windows))]
fn allow(d: &gpui::Entity<crate::confirm::ConfirmDialog>, cx: &mut gpui::VisualTestContext) {
    cx.update(|w, app| d.update(app, |d, cx| d.confirm_for_test(w, cx)));
    cx.run_until_parked();
}

#[cfg(not(windows))]
fn connect_to(
    root: &gpui::Entity<Root>,
    b: &nekoterm_store::Bookmark,
    dest: Dest,
    cx: &mut gpui::VisualTestContext,
) {
    cx.update(|w, app| root.update(app, |r, cx| r.connect_bookmark(b.id.clone(), dest, w, cx)));
    cx.run_until_parked();
}

/// A new Reconnect tab, as a restored window has.
#[cfg(not(windows))]
fn reconnect_tab(
    root: &gpui::Entity<Root>,
    cx: &mut gpui::VisualTestContext,
) -> crate::ui::panes::PaneId {
    use crate::notice_view::{NoticeKind, NoticeView};
    cx.update(|window, app| {
        root.update(app, |r, cx| {
            let id = crate::ui::panes::PaneId::alloc();
            let pane =
                crate::root::Pane::Notice(cx.new(|cx| NoticeView::new(NoticeKind::Welcome, cx)));
            let sub = r.subscribe_pane(id, &pane, None, window, cx);
            assert!(r.push_tab(
                id,
                pane,
                "saved".into(),
                None,
                Default::default(),
                Default::default(),
                None,
                sub,
                crate::root::Placement::NewTab,
                window,
                cx,
            ));
            id
        })
    })
}

#[cfg(not(windows))]
fn panes(root: &gpui::Entity<Root>, cx: &mut gpui::VisualTestContext) -> usize {
    root.read_with(cx, |r, _| r.ws.panes().count())
}

/// Many connects that need a yes: one question at a time, each answer for its own bookmark, the
/// same question from two panes answered once, and Cancel goes on to the next.
#[cfg(not(windows))]
#[gpui::test]
fn questions_about_manager_entries_come_one_at_a_time_and_none_is_lost(
    cx: &mut gpui::TestAppContext,
) {
    let (root, store, marks, cx) = with_references(&["one", "two", "three"], cx);
    let before = panes(&root, cx);
    // "one" twice: a layout can hold the same bookmark in two panes.
    for i in [0, 1, 0, 2] {
        connect_to(&root, &marks[i], Dest::NewTab, cx);
    }
    let approved = |i: usize| {
        let id = &marks[i].id;
        store
            .ext_secret_approval(id, "password")
            .expect("read")
            .is_some()
    };

    let (_, text, d) = entry_question(&root, cx).expect("the first question");
    assert!(text.contains("\"one\""), "{text}");
    allow(&d, cx);
    assert_eq!([0, 1, 2].map(approved), [true, false, false]);

    let (id, text, _) = entry_question(&root, cx).expect("the second question");
    assert!(text.contains("\"two\""), "{text}");
    cx.update(|w, app| root.update(app, |r, cx| r.remove_modal(id, w, cx)));

    // The other "one" has its turn: it connects without a question.
    let (_, text, d) = entry_question(&root, cx).expect("the third question");
    assert!(text.contains("\"three\""), "{text}");
    allow(&d, cx);
    assert_eq!([0, 1, 2].map(approved), [true, false, true]);
    assert!(entry_question(&root, cx).is_none());
    assert_eq!(panes(&root, cx), before + 3, "one, one and three");
    root.read_with(cx, |r, _| {
        assert!(r.ext_asks.is_empty() && !r.ext_asks_busy());
    });
}

/// What a queued connect asks is read when its turn comes.
#[cfg(not(windows))]
#[gpui::test]
fn a_bookmark_changed_while_its_question_waits_is_asked_about_as_it_is(
    cx: &mut gpui::TestAppContext,
) {
    let (root, store, mut marks, cx) = with_references(&["one", "two", "three"], cx);
    for b in &marks {
        connect_to(&root, b, Dest::NewTab, cx);
    }
    marks[1].title = "renamed".into();
    marks[1]
        .external_refs
        .insert("password".into(), "pass://changed".into());
    let changed = store.update_bookmark(&marks[1]).expect("update");
    // "three" needs no manager any more.
    marks[2].external_refs.clear();
    store.update_bookmark(&marks[2]).expect("update");
    let before = panes(&root, cx);

    let (id, _, _) = entry_question(&root, cx).expect("the first question");
    cx.update(|w, app| root.update(app, |r, cx| r.remove_modal(id, w, cx)));
    let (_, text, d) = entry_question(&root, cx).expect("the second question");
    assert!(text.contains("\"renamed\""), "{text}");
    allow(&d, cx);
    let services = cx.update(|_, app| crate::app::services(app).expect("services"));
    let (refs, ask) = crate::ext_connect::fakes::prepared(&services, &changed.id);
    assert!(
        !refs.is_empty() && ask.is_empty(),
        "what it is now was allowed: {ask:?}"
    );
    assert!(
        entry_question(&root, cx).is_none(),
        "\"three\" asks nothing"
    );
    assert_eq!(panes(&root, cx), before + 2);
}

/// The place a waiting connect was for is gone: no question, a toast, and the next one is asked.
#[cfg(not(windows))]
#[gpui::test]
fn a_waiting_question_whose_place_is_gone_is_dropped_with_a_message(cx: &mut gpui::TestAppContext) {
    use crate::ui::panes::PaneId;
    type Make = fn(PaneId) -> Dest;
    let places: [(&str, Make); 5] = [
        ("replace", Dest::Replace),
        ("in place", Dest::ReplaceInPlace),
        ("pane", |id| Dest::Pane { id, fresh: false }),
        ("split", |target| Dest::Split {
            target,
            axis: Axis::Horizontal,
        }),
        ("files", |target| {
            Dest::Files(Placement::Split {
                target,
                axis: Axis::Horizontal,
            })
        }),
    ];
    let (root, _, marks, cx) = with_references(&["first", "gone", "last"], cx);
    for (name, make) in places {
        let old = reconnect_tab(&root, cx);
        // Opened from the bookmark as it is: no question about a change.
        cx.update(|_, app| {
            let svc = crate::app::services(app).expect("services");
            let now = crate::connect::flow::prepare(&svc, &marks[1].id, &Default::default(), None);
            let fp = now.trust().map(|t| t.fingerprint.clone());
            root.update(app, |r, _| {
                r.pane_any_mut(old).expect("pane").fingerprint = fp
            });
        });
        connect_to(&root, &marks[0], Dest::NewTab, cx);
        connect_to(&root, &marks[1], make(old), cx);
        connect_to(&root, &marks[2], Dest::NewTab, cx);
        cx.update(|w, app| {
            root.update(app, |r, cx| {
                r.toast_log.clear();
                r.close_pane_with_undo(old, false, w, cx);
            })
        });
        let (id, text, _) = entry_question(&root, cx).expect("the first question");
        assert!(text.contains("\"first\""), "{name}: {text}");
        cx.update(|w, app| root.update(app, |r, cx| r.remove_modal(id, w, cx)));
        let (id, text, _) = entry_question(&root, cx).expect("the last question");
        assert!(text.contains("\"last\""), "{name}: {text}");
        root.read_with(cx, |r, _| {
            let said = |t: &&String| t.starts_with("\"gone\" was not connected");
            assert_eq!(
                r.toast_log.iter().filter(said).count(),
                1,
                "{name}: {:?}",
                r.toast_log
            );
        });
        cx.update(|w, app| root.update(app, |r, cx| r.remove_modal(id, w, cx)));
        assert!(entry_question(&root, cx).is_none());
    }
}

/// The Reconnect tab is closed while its own question is open: Allow is recorded, nothing opens,
/// and that is said.
#[cfg(not(windows))]
#[gpui::test]
fn allowing_for_a_reconnect_tab_that_was_closed_says_that_nothing_opened(
    cx: &mut gpui::TestAppContext,
) {
    let (root, _, marks, cx) = with_references(&["one"], cx);
    let old = reconnect_tab(&root, cx);
    connect_to(&root, &marks[0], Dest::Replace(old), cx);
    let (_, _, d) = entry_question(&root, cx).expect("the question");
    cx.update(|w, app| root.update(app, |r, cx| r.close_pane_with_undo(old, false, w, cx)));
    let before = panes(&root, cx);
    allow(&d, cx);
    assert_eq!(panes(&root, cx), before);
    root.read_with(cx, |r, _| {
        assert!(
            r.toast_log.iter().any(|t| t.contains("was not connected")),
            "{:?}",
            r.toast_log
        );
        assert!(!r.ext_asks_busy());
    });
}

/// Between two questions no dialog is open. A tab does not leave the window then: a connect for
/// one of its panes may be waiting here.
#[cfg(not(windows))]
#[gpui::test]
fn a_tab_stays_in_its_window_while_a_question_for_it_waits(cx: &mut gpui::TestAppContext) {
    let (root, _, marks, cx) = with_references(&["one", "two"], cx);
    let old = reconnect_tab(&root, cx);
    connect_to(&root, &marks[0], Dest::NewTab, cx);
    connect_to(&root, &marks[1], Dest::Replace(old), cx);
    let move_it = |cx: &mut gpui::VisualTestContext| {
        cx.update(|w, app| {
            root.update(app, |r, cx| {
                let i = r.ws.tab_index_of(old).expect("tab");
                let id = r.ws.tabs[i].id;
                r.detach_tab_for_transfer(id, w, cx).is_some()
            })
        })
    };
    let (id, _, _) = entry_question(&root, cx).expect("the first question");
    assert!(!move_it(cx), "a dialog is open");
    // The dialog closes, and the next question is being prepared.
    cx.update(|w, app| {
        root.update(app, |r, cx| {
            r.remove_modal(id, w, cx);
            assert!(r.modals.is_empty() && r.ext_asks_busy());
            let i = r.ws.tab_index_of(old).expect("tab");
            let id = r.ws.tabs[i].id;
            assert!(r.detach_tab_for_transfer(id, w, cx).is_none());
            // Said, not only refused.
            assert_eq!(
                r.tab_move_refusal(id),
                Some(crate::tab_move::Refused::ConnectsWaiting)
            );
        })
    });
    let (id, text, _) = entry_question(&root, cx).expect("the second question");
    assert!(text.contains("\"two\""), "{text}");
    cx.update(|w, app| root.update(app, |r, cx| r.remove_modal(id, w, cx)));
    assert!(move_it(cx), "nothing waits");
}

/// One or two entries are on screen without scrolling; with more the text says how many.
#[cfg(not(windows))]
#[gpui::test]
fn the_question_about_manager_entries_hides_nothing(cx: &mut gpui::TestAppContext) {
    let store = nekoterm_store::Store::open_in_memory().expect("store");
    let (root, cx): (_, &mut gpui::VisualTestContext) =
        cx.add_window_view(|w, cx| Root::new_in_memory_for_test(store, w, cx));
    cx.run_until_parked();
    let item = |n: usize| crate::ext_connect::ExtRef {
        owner: "b".into(),
        slot: format!("s{n}"),
        reference: format!("op://Servers/Production database {n}/login/password"),
        dest: "d".into(),
        use_: crate::ext_connect::Use::Password(n),
        receiver: "jump host \"tester@a-rather-long-name.production.example:2222\"".into(),
    };
    for (w, h) in [(1280.0, 800.0), (1000.0, 640.0)] {
        for n in [1, 2, 12] {
            cx.simulate_resize(gpui::size(gpui::px(w), gpui::px(h)));
            cx.update(|w, app| {
                root.update(app, |r, cx| {
                    r.ask_external(
                        "b".into(),
                        Dest::NewTab,
                        None,
                        false,
                        (0..n).map(item).collect(),
                        "box".into(),
                        w,
                        cx,
                    );
                });
            });
            cx.run_until_parked();
            let (id, d) = root.read_with(cx, |r, _| {
                let m = r.modals.last().expect("question");
                let d = m.view.clone().downcast::<crate::confirm::ConfirmDialog>();
                (m.id, d.expect("confirm"))
            });
            let (hidden, text) = d.read_with(cx, |d, _| {
                (d.hidden_details_for_test(), d.message_for_test())
            });
            assert_eq!(hidden > 0.5, n == 12, "{n} at {w}x{h}: {hidden} px hidden");
            let count = if n == 1 {
                "takes a password from".to_string()
            } else {
                format!("takes {n} passwords from")
            };
            assert!(text.contains(&count), "{text}");
            cx.update(|w, app| root.update(app, |r, cx| r.remove_modal(id, w, cx)));
            cx.run_until_parked();
        }
    }
}
