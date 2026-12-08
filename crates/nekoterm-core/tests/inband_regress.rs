//! Regression tests for the driver, from an independent review: output lost when an offer is
//! declined, a second accept destroying a running transfer, offer storms, controls that name
//! their offer, ordering of events, writes that fail. No Docker.
#![cfg(feature = "inband")]

mod inband_common;

use bytes::Bytes;
use inband_common::*;
use nekoterm_core::inband::*;
use nekoterm_core::stream::{SessionEvent, StateChange};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

const SIG: &[u8] = b"**\x18B00000000000000\r\n";

fn zsender(files: &[(&str, Vec<u8>)]) -> Box<dyn Machine> {
    let outs = files
        .iter()
        .map(|(n, d)| MemSource::file(n, d.clone()))
        .collect();
    Box::new(zmodem::Sender::new(
        PipeProps::CLEAN,
        Limits::default(),
        outs,
        Instant::now(),
    ))
}

/// Every event until nothing came for `quiet`.
async fn drain(ib: &mut Inband, quiet: Duration) -> Vec<InbandEvent> {
    let mut v = Vec::new();
    while let Ok(Some(e)) = tokio::time::timeout(quiet, ib.events.recv()).await {
        v.push(e);
    }
    v
}

fn text_of(evs: &[InbandEvent]) -> Vec<u8> {
    let mut t = Vec::new();
    for e in evs {
        if let InbandEvent::Session(SessionEvent::Data(b)) = e {
            t.extend_from_slice(b);
        }
    }
    t
}

fn transfer_events(evs: &[InbandEvent]) -> Vec<(TransferId, TransferEvent)> {
    evs.iter()
        .filter_map(|e| match e {
            InbandEvent::Transfer { id, event } => Some((*id, event.clone())),
            _ => None,
        })
        .collect()
}

fn offers(evs: &[InbandEvent]) -> usize {
    transfer_events(evs)
        .iter()
        .filter(|(_, e)| is_offer(e))
        .count()
}

/// What a real receiver does: its request, repeated after a pause (a manual sender starts on the
/// second standalone one).
async fn request_twice(tx: &tokio::sync::mpsc::Sender<SessionEvent>, ask: &[u8]) {
    for i in 0..2 {
        if i > 0 {
            tokio::time::sleep(Duration::from_millis(350)).await;
        }
        tx.send(SessionEvent::Data(Bytes::copy_from_slice(ask)))
            .await
            .unwrap();
    }
}

fn no_limits() -> InbandOptions {
    InbandOptions {
        quiet_after_decline: Duration::ZERO,
        min_offer_interval: Duration::ZERO,
        ..InbandOptions::default()
    }
}

// ----- item 1: nothing is lost when an offer ends --------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_declined_offer_with_a_second_signature_keeps_every_chunk_in_order_once() {
    let (session, tx, rx, _wrx) = fake_session();
    // Storm protection off: the second signature makes a second offer, which is the hard case.
    let mut ib = attach(session, rx, no_limits());
    let chunks: Vec<&'static [u8]> = vec![
        b"one **\x18B00000000000000\r\n",
        b"two\r\n",
        b"three **\x18B00000000000000\r\n",
        b"four\r\n",
        b"five\r\n",
        b"six\r\n",
    ];
    let mut all = Vec::new();
    for c in &chunks {
        all.extend_from_slice(c);
        tx.send(SessionEvent::Data(Bytes::from_static(c)))
            .await
            .unwrap();
    }
    let mut shown = Vec::new();
    let s = collect(&mut ib, 5, |s| s.tx_events.iter().any(is_offer)).await;
    shown.extend_from_slice(&s.text);
    tokio::time::sleep(Duration::from_millis(200)).await; // all chunks buffered
    ib.control.decline(s.offer_id(), false);
    let s = collect(&mut ib, 5, |s| s.tx_events.iter().any(is_offer)).await;
    shown.extend_from_slice(&s.text);
    tokio::time::sleep(Duration::from_millis(100)).await;
    ib.control.decline(s.offer_id(), false);
    let s = collect(&mut ib, 2, |_| false).await;
    shown.extend_from_slice(&s.text);
    assert_eq!(
        String::from_utf8_lossy(&shown),
        String::from_utf8_lossy(&all)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn after_a_decline_the_rest_of_the_held_output_is_shown_without_more_offers() {
    let (session, tx, rx, _wrx) = fake_session();
    let mut ib = attach(session, rx, InbandOptions::default());
    let mut all = Vec::new();
    for i in 0..6 {
        let mut c = format!("line {i} ").into_bytes();
        c.extend_from_slice(SIG);
        all.extend_from_slice(&c);
        tx.send(SessionEvent::Data(Bytes::from(c))).await.unwrap();
    }
    let s = collect(&mut ib, 5, |s| s.tx_events.iter().any(is_offer)).await;
    let mut shown = s.text.clone();
    tokio::time::sleep(Duration::from_millis(200)).await;
    ib.control.decline(s.offer_id(), false);
    let evs = drain(&mut ib, Duration::from_millis(500)).await;
    shown.extend_from_slice(&text_of(&evs));
    assert_eq!(offers(&evs), 0, "no second offer from the held data");
    assert_eq!(
        String::from_utf8_lossy(&shown),
        String::from_utf8_lossy(&all)
    );
}

// ----- item 2 and 8: controls that do not apply change nothing -------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_second_accept_during_a_transfer_is_ignored_and_the_transfer_finishes() {
    let files = [("big.bin", data(3_000_000, 1))];
    let (session, tx, rx, wrx) = fake_session();
    let mut ib = attach(session, rx, InbandOptions::default());
    let _remote = run_peer(
        zsender(&files),
        b"x\r\n".to_vec(),
        b"$ ".to_vec(),
        tx,
        wrx,
        1,
        4000,
    );
    let s = collect(&mut ib, 10, |s| s.tx_events.iter().any(is_offer)).await;
    let id = s.offer_id();
    let sink = MemSink::new();
    ib.control.accept(id, Role::Receive(Box::new(sink.clone())));
    let _ = collect(&mut ib, 10, |s| {
        s.tx_events
            .iter()
            .any(|e| matches!(e, TransferEvent::Progress { .. }))
    })
    .await;
    // A double click in a UI.
    ib.control
        .accept(id, Role::Receive(Box::new(MemSink::new())));
    let s2 = collect(&mut ib, 40, |s| s.tx_events.iter().any(is_final)).await;
    assert_eq!(
        s2.ignored,
        vec![ControlIgnored {
            control: ControlKind::Accept,
            id: Some(id),
            reason: IgnoreReason::NotOffered
        }]
    );
    let finals: Vec<_> = s2.tx_events.iter().filter(|e| is_final(e)).collect();
    assert!(
        finals.len() == 1 && matches!(finals[0], TransferEvent::Finished { .. }),
        "{finals:?}"
    );
    assert!(
        !s2.text.iter().any(|&b| b == 0x18 || b >= 0x80),
        "protocol bytes reached the screen"
    );
    let got = sink.taken();
    assert_eq!(got.len(), 1);
    assert!(got[0].complete && got[0].data == files[0].1);
}

#[tokio::test(flavor = "multi_thread")]
async fn controls_naming_another_or_a_finished_transfer_are_ignored() {
    let (session, tx, rx, _wrx) = fake_session();
    let mut ib = attach(session, rx, InbandOptions::default());
    tx.send(SessionEvent::Data(Bytes::from_static(SIG)))
        .await
        .unwrap();
    let s = collect(&mut ib, 5, |s| s.tx_events.iter().any(is_offer)).await;
    let id = s.offer_id();
    let other = id + 100;
    ib.control
        .accept(other, Role::Receive(Box::new(MemSink::new())));
    ib.control.decline(other, true);
    ib.control.cancel(other);
    ib.control.skip(other);
    ib.control.skip(id); // an offer is not a running transfer
    let evs = drain(&mut ib, Duration::from_millis(300)).await;
    let kinds: Vec<_> = evs
        .iter()
        .filter_map(|e| match e {
            InbandEvent::ControlIgnored(i) => Some((i.control, i.id, i.reason)),
            _ => None,
        })
        .collect();
    assert_eq!(
        kinds,
        vec![
            (ControlKind::Accept, Some(other), IgnoreReason::UnknownId),
            (ControlKind::Decline, Some(other), IgnoreReason::UnknownId),
            (ControlKind::Cancel, Some(other), IgnoreReason::UnknownId),
            (ControlKind::Skip, Some(other), IgnoreReason::UnknownId),
            (ControlKind::Skip, Some(id), IgnoreReason::NotRunning),
        ]
    );
    assert!(
        transfer_events(&evs).is_empty(),
        "the offer must be undisturbed"
    );
    // The offer still answers to its own id.
    ib.control.decline(id, false);
    let s = collect(&mut ib, 5, |s| s.tx_events.iter().any(is_final)).await;
    assert!(matches!(
        s.tx_events.last(),
        Some(TransferEvent::Cancelled { by_user: true })
    ));
    // ...and once it is over its id is stale.
    ib.control.cancel(id);
    let evs = drain(&mut ib, Duration::from_millis(300)).await;
    assert!(evs.iter().any(|e| matches!(
        e,
        InbandEvent::ControlIgnored(ControlIgnored {
            control: ControlKind::Cancel,
            reason: IgnoreReason::UnknownId,
            ..
        })
    )));
}

#[tokio::test(flavor = "multi_thread")]
async fn start_while_an_offer_is_pending_is_refused_without_disturbing_the_offer() {
    let (session, tx, rx, _wrx) = fake_session();
    let mut ib = attach(session, rx, InbandOptions::default());
    tx.send(SessionEvent::Data(Bytes::from_static(SIG)))
        .await
        .unwrap();
    let s = collect(&mut ib, 5, |s| s.tx_events.iter().any(is_offer)).await;
    let id = s.offer_id();
    let started = ib
        .control
        .start(
            Protocol::Xmodem(XmodemKind::Crc),
            Role::Receive(Box::new(MemSink::new())),
        )
        .unwrap();
    let evs = drain(&mut ib, Duration::from_millis(300)).await;
    assert_eq!(
        evs,
        vec![InbandEvent::ControlIgnored(ControlIgnored {
            control: ControlKind::Start,
            id: Some(started),
            reason: IgnoreReason::Busy
        })]
    );
    // The offer is still there and still accepted by its id.
    ib.control.decline(id, false);
    let s = collect(&mut ib, 5, |s| s.tx_events.iter().any(is_final)).await;
    assert_eq!(s.ids.last(), Some(&id));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_offer_timeout_is_its_own_final_event() {
    let (session, tx, rx, _wrx) = fake_session();
    let opts = InbandOptions {
        offer_timeout: Duration::from_millis(200),
        ..InbandOptions::default()
    };
    let mut ib = attach(session, rx, opts);
    tx.send(SessionEvent::Data(Bytes::from_static(SIG)))
        .await
        .unwrap();
    let s = collect(&mut ib, 5, |s| s.tx_events.iter().any(is_final)).await;
    assert_eq!(s.tx_events.last(), Some(&TransferEvent::OfferExpired));
    assert_eq!(s.ids.first(), s.ids.last(), "same id as the offer");
}

// ----- item 4: offer storms ------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_storm_of_signatures_makes_one_offer_and_delays_the_output_once() {
    let (session, tx, rx, _wrx) = fake_session();
    let opts = InbandOptions {
        offer_timeout: Duration::from_millis(300),
        ..InbandOptions::default()
    };
    let mut ib = attach(session, rx, opts);
    let mut stream = Vec::new();
    for _ in 0..20 {
        stream.extend_from_slice(b"**\x18B00ab");
    }
    stream.extend_from_slice(b"PROMPT$ ");
    tx.send(SessionEvent::Data(Bytes::from(stream.clone())))
        .await
        .unwrap();
    let t0 = Instant::now();
    let s = collect(&mut ib, 20, |s| s.text.ends_with(b"PROMPT$ ")).await;
    let n = s.tx_events.iter().filter(|e| is_offer(e)).count();
    assert_eq!(n, 1, "one offer, not one per signature");
    assert!(
        t0.elapsed() < Duration::from_millis(1500),
        "held for {:?}, more than one offer timeout (300 ms) plus slack",
        t0.elapsed()
    );
    assert_eq!(s.text, stream, "the output is unchanged");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_signature_soon_after_a_decline_is_ordinary_output_until_detection_resumes() {
    let (session, tx, rx, _wrx) = fake_session();
    let mut ib = attach(session, rx, InbandOptions::default());
    tx.send(SessionEvent::Data(Bytes::from_static(SIG)))
        .await
        .unwrap();
    let s = collect(&mut ib, 5, |s| s.tx_events.iter().any(is_offer)).await;
    ib.control.decline(s.offer_id(), false);
    let _ = collect(&mut ib, 5, |s| s.tx_events.iter().any(is_final)).await;
    // Within the quiet period: shown, not offered.
    tx.send(SessionEvent::Data(Bytes::from_static(b"later ")))
        .await
        .unwrap();
    tx.send(SessionEvent::Data(Bytes::from_static(SIG)))
        .await
        .unwrap();
    let evs = drain(&mut ib, Duration::from_millis(400)).await;
    assert_eq!(offers(&evs), 0);
    assert!(text_of(&evs).ends_with(SIG), "{:?}", text_of(&evs));
    // The caller can lift the suppression.
    ib.control.resume_detection();
    tokio::time::sleep(Duration::from_millis(100)).await;
    tx.send(SessionEvent::Data(Bytes::from_static(SIG)))
        .await
        .unwrap();
    let s = collect(&mut ib, 5, |s| s.tx_events.iter().any(is_offer)).await;
    assert!(s.tx_events.iter().any(is_offer));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_signature_held_by_the_quiet_period_says_so_once() {
    // E10: a transfer started within the quiet period after a decline was shown as raw output
    // with nothing saying why no offer came.
    let (session, tx, rx, _wrx) = fake_session();
    let mut ib = attach(session, rx, InbandOptions::default());
    tx.send(SessionEvent::Data(Bytes::from_static(SIG)))
        .await
        .unwrap();
    let s = collect(&mut ib, 5, |s| s.tx_events.iter().any(is_offer)).await;
    ib.control.decline(s.offer_id(), false);
    let _ = collect(&mut ib, 5, |s| s.tx_events.iter().any(is_final)).await;
    for _ in 0..2 {
        tx.send(SessionEvent::Data(Bytes::from_static(SIG)))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let evs = drain(&mut ib, Duration::from_millis(400)).await;
    assert_eq!(offers(&evs), 0);
    let mut want = SIG.to_vec();
    want.extend_from_slice(SIG);
    assert!(
        text_of(&evs).ends_with(&want),
        "the output is still shown: {:?}",
        text_of(&evs)
    );
    let told: Vec<&InbandEvent> = evs
        .iter()
        .filter(|e| {
            !matches!(
                e,
                InbandEvent::Session(SessionEvent::Data(_)) | InbandEvent::Transfer { .. }
            )
        })
        .collect();
    assert_eq!(
        told.len(),
        1,
        "one notice for the held signatures: {told:?}"
    );
    assert_eq!(
        told[0],
        &InbandEvent::OfferHeld {
            quiet: InbandOptions::default().quiet_after_decline
        }
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn at_most_one_offer_per_interval_the_rest_is_ordinary_output() {
    let (session, tx, rx, _wrx) = fake_session();
    let opts = InbandOptions {
        quiet_after_decline: Duration::ZERO,
        min_offer_interval: Duration::from_secs(30),
        ..InbandOptions::default()
    };
    let mut ib = attach(session, rx, opts);
    tx.send(SessionEvent::Data(Bytes::from_static(SIG)))
        .await
        .unwrap();
    let s = collect(&mut ib, 5, |s| s.tx_events.iter().any(is_offer)).await;
    let mut shown = s.text.clone();
    ib.control.decline(s.offer_id(), false);
    let s = collect(&mut ib, 5, |s| s.tx_events.iter().any(is_final)).await;
    shown.extend_from_slice(&s.text);
    tx.send(SessionEvent::Data(Bytes::from_static(SIG)))
        .await
        .unwrap();
    let evs = drain(&mut ib, Duration::from_millis(400)).await;
    shown.extend_from_slice(&text_of(&evs));
    assert_eq!(offers(&evs), 0);
    let mut want = SIG.to_vec();
    want.extend_from_slice(SIG);
    assert_eq!(shown, want);
}

#[tokio::test(flavor = "multi_thread")]
async fn pausing_detection_passes_signatures_through_untouched() {
    let (session, tx, rx, _wrx) = fake_session();
    let mut ib = attach(session, rx, InbandOptions::default());
    ib.control.pause_detection();
    tokio::time::sleep(Duration::from_millis(50)).await;
    tx.send(SessionEvent::Data(Bytes::from_static(SIG)))
        .await
        .unwrap();
    let evs = drain(&mut ib, Duration::from_millis(400)).await;
    assert_eq!(offers(&evs), 0);
    assert_eq!(text_of(&evs), SIG);
    ib.control.resume_detection();
    tokio::time::sleep(Duration::from_millis(50)).await;
    tx.send(SessionEvent::Data(Bytes::from_static(SIG)))
        .await
        .unwrap();
    let s = collect(&mut ib, 5, |s| s.tx_events.iter().any(is_offer)).await;
    assert!(s.tx_events.iter().any(is_offer));
}

// ----- item 9: ordering, link loss, write failures --------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn other_session_events_keep_their_place_behind_held_output() {
    let (session, tx, rx, _wrx) = fake_session();
    let mut ib = attach(session, rx, InbandOptions::default());
    tx.send(SessionEvent::Data(Bytes::from_static(SIG)))
        .await
        .unwrap();
    let s = collect(&mut ib, 5, |s| s.tx_events.iter().any(is_offer)).await;
    for ev in [
        SessionEvent::Data(Bytes::from_static(b"A")),
        SessionEvent::Echo(Bytes::from_static(b"E")),
        SessionEvent::StateChanged(StateChange::Connected),
        SessionEvent::Data(Bytes::from_static(b"B")),
    ] {
        tx.send(ev).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    // Nothing overtook the held output while the offer waited.
    let waiting = drain(&mut ib, Duration::from_millis(100)).await;
    assert!(waiting.is_empty(), "{waiting:?}");
    ib.control.decline(s.offer_id(), false);
    let evs = drain(&mut ib, Duration::from_millis(300)).await;
    let shape: Vec<String> = evs
        .iter()
        .filter_map(|e| match e {
            InbandEvent::Session(SessionEvent::Data(b)) => Some(format!(
                "D:{}",
                String::from_utf8_lossy(b).replace("\r\n", "")
            )),
            InbandEvent::Session(SessionEvent::Echo(_)) => Some("echo".into()),
            InbandEvent::Session(SessionEvent::StateChanged(_)) => Some("state".into()),
            _ => None,
        })
        .collect();
    let joined = shape.join(",");
    let a = joined.find("D:A").expect("A shown");
    let e = joined.find("echo").expect("echo shown");
    let st = joined.find("state").expect("state shown");
    let b = joined.find("D:B").expect("B shown");
    assert!(a < e && e < st && st < b, "{joined}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_link_going_down_fails_a_running_transfer_at_once() {
    for change in [StateChange::LinkDown, StateChange::Connecting] {
        let files = [("big.bin", data(3_000_000, 2))];
        let (session, tx, rx, wrx) = fake_session();
        let mut ib = attach(session, rx, InbandOptions::default());
        let tx2 = tx.clone();
        let _remote = run_peer(
            zsender(&files),
            b"x\r\n".to_vec(),
            b"$ ".to_vec(),
            tx,
            wrx,
            1,
            4000,
        );
        let s = collect(&mut ib, 10, |s| s.tx_events.iter().any(is_offer)).await;
        ib.control
            .accept(s.offer_id(), Role::Receive(Box::new(MemSink::new())));
        let _ = collect(&mut ib, 10, |s| {
            s.tx_events
                .iter()
                .any(|e| matches!(e, TransferEvent::Progress { .. }))
        })
        .await;
        let _ = tx2.send(SessionEvent::StateChanged(change.clone())).await;
        let mut evs = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while let Ok(Some(e)) = tokio::time::timeout_at(deadline, ib.events.recv()).await {
            let done = matches!(e, InbandEvent::Session(SessionEvent::StateChanged(_)));
            evs.push(e);
            if done {
                break;
            }
        }
        let fin = transfer_events(&evs)
            .into_iter()
            .position(|(_, e)| matches!(e, TransferEvent::Failed(FailReason::LinkLost)));
        let state = evs
            .iter()
            .position(|e| matches!(e, InbandEvent::Session(SessionEvent::StateChanged(_))));
        assert!(
            fin.is_some() && state.is_some(),
            "{change:?}: the transfer did not fail before the state change was forwarded"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_write_of_one_transfer_does_not_block_the_next() {
    let (session, tx, rx, mut wrx, fail, _stuck) = gated_session();
    let mut ib = attach(session, rx, InbandOptions::default());
    let file = |n: &str| vec![MemSource::file(n, vec![7u8; 4000])];
    // Writes fail: the sender's first block cannot be written (the driver notes the failure).
    fail.store(true, Ordering::SeqCst);
    let id1 = ib
        .control
        .start(Protocol::Xmodem(XmodemKind::Crc), Role::Send(file("a")))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await; // the start is processed first
    request_twice(&tx, b"C").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    ib.control.cancel(id1);
    let _ = collect(&mut ib, 5, |s| s.tx_events.iter().any(is_final)).await;
    tokio::time::sleep(Duration::from_millis(3200)).await; // the drain after an abort
    while wrx.try_recv().is_ok() {}
    // The pipe works again: a new transfer must run, not wait on the old failure.
    fail.store(false, Ordering::SeqCst);
    let _id2 = ib
        .control
        .start(Protocol::Xmodem(XmodemKind::Crc), Role::Send(file("b")))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    request_twice(&tx, b"C").await;
    let got = tokio::time::timeout(Duration::from_secs(5), wrx.recv())
        .await
        .expect("the second transfer wrote nothing");
    assert!(got.is_some());
    // The receiver acknowledges block 1: the next block is produced by a pump, which a stale
    // failure flag would block for ever.
    tx.send(SessionEvent::Data(Bytes::from_static(&[0x06])))
        .await
        .unwrap();
    let next = tokio::time::timeout(Duration::from_secs(5), wrx.recv())
        .await
        .expect(
            "the second block was never written: the failure flag of the first transfer was kept",
        );
    assert!(next.is_some());
}

// ----- item 5: a remote that floods and never reads -------------------------------------------------

#[cfg(target_os = "linux")]
fn rss_bytes() -> u64 {
    let s = std::fs::read_to_string("/proc/self/statm").unwrap_or_default();
    s.split_whitespace()
        .nth(1)
        .and_then(|p| p.parse::<u64>().ok())
        .unwrap_or(0)
        * 4096
}

/// The remote sends valid ZRQINIT headers without end (each one draws a ZRINIT from us) and never
/// reads what we write: the queue of replies must stay bounded (the transfer fails with `Stalled`)
/// instead of growing with every header.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_remote_that_floods_and_never_reads_cannot_grow_the_write_queue() {
    let (session, tx, rx, _wrx, _fail, stuck) = gated_session();
    stuck.store(true, Ordering::SeqCst);
    let mut ib = attach(session, rx, InbandOptions::default());
    tx.send(SessionEvent::Data(Bytes::from_static(SIG)))
        .await
        .unwrap();
    let s = collect(&mut ib, 5, |s| s.tx_events.iter().any(is_offer)).await;
    ib.control
        .accept(s.offer_id(), Role::Receive(Box::new(MemSink::new())));
    let rss0 = rss_bytes();
    // 96 MiB of headers: unbounded replies would be about 120 MiB of queued bytes.
    let chunk: Vec<u8> = SIG[..SIG.len() - 1]
        .iter()
        .copied()
        .chain(*b"\x8a\x11")
        .cycle()
        .take(4096)
        .collect();
    let chunk = Bytes::from(chunk);
    let flood = tokio::spawn(async move {
        for _ in 0..24_000 {
            if tx.send(SessionEvent::Data(chunk.clone())).await.is_err() {
                break;
            }
        }
        tx
    });
    let s = collect(&mut ib, 60, |s| s.tx_events.iter().any(is_final)).await;
    assert!(
        s.tx_events
            .iter()
            .any(|e| matches!(e, TransferEvent::Failed(FailReason::Stalled))),
        "{:?}",
        s.tx_events
            .iter()
            .filter(|e| is_final(e))
            .collect::<Vec<_>>()
    );
    let grown = rss_bytes().saturating_sub(rss0);
    assert!(
        grown < 48 << 20,
        "memory grew by {} MiB while the remote did not read",
        grown >> 20
    );
    drop(flood);
}

// ----- item 9: a sender started by hand waits for the receiver ---------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_sender_started_by_hand_types_nothing_until_the_receiver_asks() {
    for protocol in [
        Protocol::Xmodem(XmodemKind::Checksum),
        Protocol::Xmodem(XmodemKind::Crc),
        Protocol::Ymodem { g: false },
    ] {
        let (session, tx, rx, mut wrx) = fake_session();
        let ib = attach(session, rx, InbandOptions::default());
        let outs = vec![MemSource::file("a", vec![5u8; 3000])];
        ib.control.start(protocol, Role::Send(outs)).unwrap();
        // The shell echoes the command and prints a prompt: no file byte may follow them.
        tx.send(SessionEvent::Data(Bytes::from_static(b"sb a\r\n")))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(
            wrx.try_recv().is_err(),
            "{protocol}: bytes were typed before the receiver's C or NAK"
        );
        // The receiver asks: now the first block goes out.
        let ask: &[u8] = if protocol == Protocol::Xmodem(XmodemKind::Checksum) {
            &[0x15]
        } else {
            b"C"
        };
        request_twice(&tx, ask).await;
        let got = tokio::time::timeout(Duration::from_secs(5), wrx.recv())
            .await
            .unwrap_or_else(|_| panic!("{protocol}: nothing was sent after the receiver asked"));
        assert!(got.is_some());
    }
}

// ----- after a cancel: binary data that looks like text must not end the drain -----------------------

/// The remote tool keeps sending binary frames for a while after our cancel (it has not read the
/// abort yet). Chunks whose last bytes happen to be printable used to end the drain early: the tail
/// was shown and every later frame went to the terminal. Now what follows the last protocol-only
/// byte is shown only after the line has been quiet, so only the prompt appears.
#[tokio::test(flavor = "multi_thread")]
async fn binary_frames_after_a_cancel_never_reach_the_terminal() {
    let (session, tx, rx, _wrx) = fake_session();
    let mut ib = attach(session, rx, InbandOptions::default());
    tx.send(SessionEvent::Data(Bytes::from_static(SIG)))
        .await
        .unwrap();
    let s = collect(&mut ib, 5, |s| s.tx_events.iter().any(is_offer)).await;
    let id = s.offer_id();
    ib.control
        .accept(id, Role::Receive(Box::new(MemSink::new())));
    tokio::time::sleep(Duration::from_millis(100)).await;
    ib.control.cancel(id);
    let s = collect(&mut ib, 5, |s| s.tx_events.iter().any(is_final)).await;
    assert!(s.tx_events.iter().any(is_final));
    // 60 frames, 20 ms apart: random bytes (the high half is protocol-only), half of them ending
    // in printable characters, some of them with printable runs in the middle.
    let mut rng = nekoterm_core::inband::testkit::Rng::new(5);
    for i in 0..60 {
        let mut f = rng.bytes(64 + (i % 7) * 50);
        f.push(0x80);
        if i % 2 == 0 {
            f.extend_from_slice(b"abc def");
        }
        tx.send(SessionEvent::Data(Bytes::from(f))).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // The tool exits; the shell prints its prompt.
    tx.send(SessionEvent::Data(Bytes::from_static(
        b"\r\nremote message\r\nuser@host:~$ ",
    )))
    .await
    .unwrap();
    let evs = drain(&mut ib, Duration::from_millis(1500)).await;
    let shown = text_of(&evs);
    assert!(
        !shown.iter().any(|&b| b >= 0x80),
        "binary reached the terminal: {} bytes shown",
        shown.len()
    );
    assert!(
        String::from_utf8_lossy(&shown).ends_with("remote message\r\nuser@host:~$ "),
        "{:?}",
        String::from_utf8_lossy(&shown)
    );
    assert!(
        !String::from_utf8_lossy(&shown).contains("abc def"),
        "text from inside the stream was shown"
    );
}

// ----- second review: link loss during an offer, UTF-8 after a cancel, ordering in the drain --------

/// The link is lost while an offer waits and a repeated signature is held behind it: the held
/// output is shown as it is, no new offer starts over the dead link, the state change follows the
/// held output at once (it used to wait behind a second offer) and the first offer ends with
/// `Failed(LinkLost)`.
#[tokio::test(flavor = "multi_thread")]
async fn link_loss_during_an_offer_starts_no_new_offer_and_forwards_the_state_change() {
    for change in [StateChange::LinkDown, StateChange::Connecting] {
        let (session, tx, rx, _wrx) = fake_session();
        let mut ib = attach(session, rx, InbandOptions::default());
        let mut c = b"a ".to_vec();
        c.extend_from_slice(SIG);
        tx.send(SessionEvent::Data(Bytes::from(c))).await.unwrap();
        let s = collect(&mut ib, 3, |s| s.tx_events.iter().any(is_offer)).await;
        let first = s.offer_id();
        let mut c2 = b"b ".to_vec();
        c2.extend_from_slice(SIG);
        tx.send(SessionEvent::Data(Bytes::from(c2))).await.unwrap();
        // The user takes longer than `min_offer_interval` (2 s) to answer.
        tokio::time::sleep(Duration::from_millis(2300)).await;
        tx.send(SessionEvent::StateChanged(change.clone()))
            .await
            .unwrap();
        let evs = drain(&mut ib, Duration::from_millis(700)).await;
        let tevs = transfer_events(&evs);
        assert_eq!(offers(&evs), 0, "{change:?}: a new offer over a dead link");
        assert!(
            tevs.iter()
                .any(|(id, e)| *id == first
                    && matches!(e, TransferEvent::Failed(FailReason::LinkLost))),
            "{change:?}: {tevs:?}"
        );
        let state = evs
            .iter()
            .position(|e| matches!(e, InbandEvent::Session(SessionEvent::StateChanged(_))));
        assert!(
            state.is_some(),
            "{change:?}: the state change was held back"
        );
        // In its place: after every byte that arrived before it.
        let last_data = evs
            .iter()
            .rposition(|e| matches!(e, InbandEvent::Session(SessionEvent::Data(_))));
        assert!(
            last_data < state,
            "{change:?}: state before the held output"
        );
        let text = String::from_utf8_lossy(&text_of(&evs)).into_owned();
        assert_eq!(text.matches("\x18B00").count(), 2, "{text:?}");
        assert!(text.contains("b "), "{text:?}");
        // The link comes back: offers work again.
        tx.send(SessionEvent::StateChanged(StateChange::Connected))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(2100)).await;
        tx.send(SessionEvent::Data(Bytes::from_static(SIG)))
            .await
            .unwrap();
        let s = collect(&mut ib, 3, |s| s.tx_events.iter().any(is_offer)).await;
        assert!(
            s.tx_events.iter().any(is_offer),
            "{change:?}: no offer after reconnect"
        );
    }
}

/// After a cancel, real UTF-8 output (a localised message, a path, a prompt glyph) is shown.
#[tokio::test(flavor = "multi_thread")]
async fn utf8_text_after_a_cancel_is_shown_whole_even_when_split_across_chunks() {
    let text = "rx: abgebrochen – Übertragung beendet\r\nbenutzer@host ~/Dokumente ❯ ";
    for split in [
        None,
        Some(text.find('–').unwrap() + 1),
        Some(text.find('❯').unwrap() + 2),
    ] {
        let (session, tx, rx, _wrx) = fake_session();
        let mut ib = attach(session, rx, no_limits());
        let id = ib
            .control
            .start(
                Protocol::Xmodem(XmodemKind::Crc),
                Role::Receive(Box::new(MemSink::new())),
            )
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        ib.control.cancel(id);
        tokio::time::sleep(Duration::from_millis(50)).await;
        let bytes = text.as_bytes();
        match split {
            None => tx
                .send(SessionEvent::Data(Bytes::from(bytes.to_vec())))
                .await
                .unwrap(),
            Some(i) => {
                tx.send(SessionEvent::Data(Bytes::from(bytes[..i].to_vec())))
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(10)).await;
                tx.send(SessionEvent::Data(Bytes::from(bytes[i..].to_vec())))
                    .await
                    .unwrap();
            }
        }
        let evs = drain(&mut ib, Duration::from_millis(1200)).await;
        let shown = String::from_utf8_lossy(&text_of(&evs)).into_owned();
        assert!(shown.ends_with(text), "split {split:?}: {shown:?}");
    }
}

/// Events keep their place relative to output the drain holds back.
#[tokio::test(flavor = "multi_thread")]
async fn events_do_not_overtake_text_held_by_the_drain() {
    let (session, tx, rx, _wrx) = fake_session();
    let mut ib = attach(session, rx, no_limits());
    let id = ib
        .control
        .start(
            Protocol::Xmodem(XmodemKind::Crc),
            Role::Receive(Box::new(MemSink::new())),
        )
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    ib.control.cancel(id);
    tokio::time::sleep(Duration::from_millis(50)).await;
    tx.send(SessionEvent::Data(Bytes::from_static(b"before\r\n")))
        .await
        .unwrap();
    tx.send(SessionEvent::StateChanged(StateChange::LinkDown))
        .await
        .unwrap();
    tx.send(SessionEvent::Data(Bytes::from_static(b"after\r\n")))
        .await
        .unwrap();
    let evs = drain(&mut ib, Duration::from_millis(1000)).await;
    let order: Vec<String> = evs
        .iter()
        .filter_map(|e| match e {
            InbandEvent::Session(SessionEvent::Data(b)) => {
                Some(format!("data {}", String::from_utf8_lossy(b).trim()))
            }
            InbandEvent::Session(SessionEvent::StateChanged(c)) => Some(format!("state {c:?}")),
            _ => None,
        })
        .collect();
    let joined = order.join("|");
    let b = joined.find("data before").expect("before shown");
    let l = joined.find("state LinkDown").expect("state shown");
    let a = joined.find("data after").expect("after shown");
    assert!(b < l && l < a, "{joined}");
}

/// `start` shows what the detector withholds (a possible signature start) before the transfer
/// begins, instead of discarding it.
#[tokio::test(flavor = "multi_thread")]
async fn start_shows_the_bytes_the_detector_was_withholding() {
    let (session, tx, rx, _wrx) = fake_session();
    let mut ib = attach(session, rx, InbandOptions::default());
    tx.send(SessionEvent::Data(Bytes::from_static(b"echo hi\r\n**")))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;
    ib.control
        .start(
            Protocol::Xmodem(XmodemKind::Crc),
            Role::Send(vec![MemSource::file("a", vec![1u8; 10])]),
        )
        .unwrap();
    let evs = drain(&mut ib, Duration::from_millis(300)).await;
    let shown = String::from_utf8_lossy(&text_of(&evs)).into_owned();
    assert_eq!(shown, "echo hi\r\n**", "{shown:?}");
}

/// The manual XMODEM sender does not start on a `C`, NAK or `G` inside ordinary output (it would
/// type the file into the shell); a real receiver repeats its request, alone on its line or after
/// a pause, and two of them start it.
#[tokio::test(flavor = "multi_thread")]
async fn the_manual_sender_ignores_stray_request_bytes_and_starts_on_two_standalone_ones() {
    let (session, tx, rx, mut wrx) = fake_session();
    let ib = attach(session, rx, no_limits());
    let _id = ib
        .control
        .start(
            Protocol::Xmodem(XmodemKind::Crc),
            Role::Send(vec![MemSource::file("x.sh", b"echo pwned\n".to_vec())]),
        )
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let chunks: [&[&[u8]]; 4] = [
        &[b"Press Ctrl-C to stop\r\n$ "],
        &[b"rx Changes.txt\r\n"],
        &[b"Cat", b"C", b"at\r\n"],
        &[b"Cat", b"CC", b"at\r\n"],
    ];
    for parts in chunks {
        for p in parts {
            tx.send(SessionEvent::Data(Bytes::copy_from_slice(p)))
                .await
                .unwrap();
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(wrx.try_recv().is_err(), "a block was typed after {parts:?}");
    }
    // One standalone request is not enough: a second of the same kind is needed.
    tx.send(SessionEvent::Data(Bytes::from_static(b"rx: ready\r\nC")))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(wrx.try_recv().is_err(), "started on the first request");
    tx.send(SessionEvent::Data(Bytes::from_static(b"C")))
        .await
        .unwrap();
    let got = tokio::time::timeout(Duration::from_secs(3), wrx.recv()).await;
    assert!(
        matches!(got, Ok(Some(_))),
        "did not start on two requests: {got:?}"
    );
    drop(ib);
}

/// `Collision::Ask` inside a running ZMODEM download: the transfer waits for the answer before the
/// first byte of the file, then carries on with it.
#[tokio::test(flavor = "multi_thread")]
async fn ask_inside_a_zmodem_download_waits_for_the_answer_and_follows_it() {
    for (answer, existing_kept, stored) in [
        (AskAnswer::Rename, true, Some("a (1).txt")),
        (AskAnswer::Overwrite, false, Some("a.txt")),
        (AskAnswer::Skip, true, None),
    ] {
        let dest = tempfile::tempdir().unwrap();
        std::fs::write(dest.path().join("a.txt"), b"OLD").unwrap();
        let files = [("a.txt", b"NEWDATA".to_vec())];
        let (session, tx, rx, wrx) = fake_session();
        let mut ib = attach(session, rx, InbandOptions::default());
        let _remote = run_peer(
            zsender(&files),
            b"x\r\n".to_vec(),
            b"$ ".to_vec(),
            tx,
            wrx,
            1,
            4000,
        );
        let s = collect(&mut ib, 10, |s| s.tx_events.iter().any(is_offer)).await;
        let sink = DirSink::new(dest.path(), Collision::Ask).on_ask(
            move |req| {
                assert_eq!(req.name, "a.txt");
                std::thread::sleep(Duration::from_millis(100));
                req.answer(answer);
            },
            Duration::from_secs(5),
        );
        ib.control
            .accept(s.offer_id(), Role::Receive(Box::new(sink)));
        let s = collect(&mut ib, 10, |s| s.tx_events.iter().any(is_final)).await;
        assert!(
            s.tx_events
                .iter()
                .any(|e| matches!(e, TransferEvent::Finished { .. })),
            "{answer:?}: {:?}",
            s.tx_events
        );
        let old = std::fs::read(dest.path().join("a.txt")).unwrap();
        assert_eq!(old == b"OLD", existing_kept, "{answer:?}");
        match stored {
            Some(n) => assert_eq!(
                std::fs::read(dest.path().join(n)).unwrap(),
                b"NEWDATA",
                "{answer:?}"
            ),
            None => assert_eq!(std::fs::read_dir(dest.path()).unwrap().count(), 1),
        }
    }
}
