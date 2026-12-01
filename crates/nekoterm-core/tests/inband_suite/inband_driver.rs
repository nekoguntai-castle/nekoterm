//! The in-band driver against a scripted remote peer (no Docker): offers, consent, declined
//! signatures that must come back as ordinary output, cancel, session end, hostile peers.

use super::inband_common;

use bytes::Bytes;
use inband_common::*;
use nekoterm_core::inband::testkit::Rng;
use nekoterm_core::inband::*;
use nekoterm_core::stream::{SessionEnd, SessionEvent};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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

fn zreceiver(sink: MemSink) -> Box<dyn Machine> {
    Box::new(zmodem::Receiver::new(
        PipeProps::CLEAN,
        Limits::default(),
        Box::new(sink),
        Instant::now(),
    ))
}

#[tokio::test(flavor = "multi_thread")]
async fn download_is_offered_accepted_and_the_prompt_comes_back() {
    for (seed, cut) in [(1, 7), (2, 64), (3, 3000), (4, 1)] {
        let files = [
            ("a b.bin", data(70_000, 1)),
            ("日本.txt", data(0, 2)),
            ("z", data(5, 3)),
        ];
        let (session, tx, rx, wrx) = fake_session();
        let mut ib = attach(session, rx, InbandOptions::default());
        // The remote prints a banner, then the sender's handshake; after the transfer, a prompt.
        let _remote = run_peer(
            zsender(&files),
            b"rz waiting\r\nbanner line\r\n".to_vec(),
            b"user@host:~$ ".to_vec(),
            tx,
            wrx,
            seed,
            cut,
        );
        let s = collect(&mut ib, 20, |s| {
            s.tx_events
                .iter()
                .any(|e| matches!(e, TransferEvent::Offered(_)))
        })
        .await;
        let TransferEvent::Offered(o) = s.tx_events.last().cloned().unwrap() else {
            panic!()
        };
        assert_eq!(
            (o.direction, o.protocol, o.source),
            (Direction::Download, Protocol::Zmodem, OfferSource::Detected)
        );
        // Nothing of the signature was shown; the text before it was.
        let shown = String::from_utf8_lossy(&s.text).to_string();
        assert!(shown.contains("banner line"), "{shown:?}");
        assert!(!shown.contains('\u{18}'), "{shown:?}");
        let sink = MemSink::new();
        assert!(
            ib.control
                .accept(s.offer_id(), Role::Receive(Box::new(sink.clone())))
        );
        let s2 = collect(&mut ib, 30, |s| {
            s.tx_events.iter().any(is_final) && s.text.ends_with(b"user@host:~$ ")
        })
        .await;
        assert!(
            matches!(
                s2.tx_events.last(),
                Some(TransferEvent::Finished { files_ok: 3, .. })
            ),
            "{:?}",
            s2.tx_events.last()
        );
        assert!(
            s2.text.ends_with(b"user@host:~$ "),
            "{:?}",
            String::from_utf8_lossy(&s2.text)
        );
        let got = sink.taken();
        assert_eq!(got.len(), 3);
        for ((n, d), g) in files.iter().zip(&got) {
            assert_eq!(&g.meta.name, n);
            assert_eq!(&g.data, d);
        }
        // Progress events existed and were throttled (not one per subpacket).
        let progress = s2
            .tx_events
            .iter()
            .filter(|e| matches!(e, TransferEvent::Progress { .. }))
            .count();
        assert!(progress < 200, "{progress}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn upload_to_a_remote_receiver() {
    let files = [("up.bin", data(300_000, 9)), ("two", data(1, 8))];
    let (session, tx, rx, wrx) = fake_session();
    let mut ib = attach(session, rx, InbandOptions::default());
    let sink = MemSink::new();
    let _remote = run_peer(
        zreceiver(sink.clone()),
        b"rz waiting to receive.".to_vec(),
        b"$ ".to_vec(),
        tx,
        wrx,
        5,
        100,
    );
    let s = collect(&mut ib, 20, |s| {
        s.tx_events
            .iter()
            .any(|e| matches!(e, TransferEvent::Offered(_)))
    })
    .await;
    let TransferEvent::Offered(o) = s.tx_events.last().cloned().unwrap() else {
        panic!()
    };
    assert_eq!(o.direction, Direction::Upload);
    let outs = files
        .iter()
        .map(|(n, d)| MemSource::file(n, d.clone()))
        .collect();
    assert!(ib.control.accept(s.offer_id(), Role::Send(outs)));
    let s2 = collect(&mut ib, 30, |s| {
        s.tx_events.iter().any(is_final) && s.text.ends_with(b"$ ")
    })
    .await;
    assert!(
        matches!(
            s2.tx_events.last(),
            Some(TransferEvent::Finished { files_ok: 2, .. })
        ),
        "{:?}",
        s2.tx_events.last()
    );
    let got = sink.taken();
    assert_eq!(got.len(), 2);
    assert_eq!(got[0].data, files[0].1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_signature_in_ordinary_output_is_not_swallowed_when_declined() {
    // `cat` of a captured session: text, a ZRQINIT header, more text with binary-ish bytes.
    let mut stream = b"before the header\r\n".to_vec();
    stream.extend_from_slice(b"**\x18B00000000000000\r\x8a\x11");
    stream.extend_from_slice(b"after the header \x01\x02\x03 and more text\r\n");
    stream.extend_from_slice(&data(5000, 4));
    stream.extend_from_slice(b"::TRZSZ:TRANSFER:R:1.1.5:1\r\ntail\r\n");
    for (seed, cut) in [(1, 1), (2, 5), (3, 100), (4, 100_000)] {
        let (session, tx, rx, wrx) = fake_session();
        let mut ib = attach(session, rx, InbandOptions::default());
        let rec = Arc::new(Mutex::new(Vec::new()));
        let rec2 = rec.clone();
        tokio::spawn(async move {
            let mut wrx = wrx;
            while let Some(b) = wrx.recv().await {
                rec2.lock().unwrap().extend_from_slice(&b);
            }
        });
        let mut rng = Rng::new(seed);
        let s2 = stream.clone();
        tokio::spawn(async move {
            let mut i = 0;
            while i < s2.len() {
                let n = (1 + rng.below(cut as u64) as usize).min(s2.len() - i);
                let _ = tx
                    .send(SessionEvent::Data(Bytes::copy_from_slice(&s2[i..i + n])))
                    .await;
                i += n;
            }
            let _ = tx.send(SessionEvent::End(SessionEnd::ClosedByRemote)).await;
        });
        // Decline each offer without aborting; everything must show up, in order, unchanged.
        let mut shown = Vec::new();
        let mut offers = 0;
        loop {
            let s = collect(&mut ib, 20, |s| {
                s.tx_events
                    .iter()
                    .any(|e| matches!(e, TransferEvent::Offered(_)))
                    || s.end.is_some()
            })
            .await;
            shown.extend_from_slice(&s.text);
            offers += s
                .tx_events
                .iter()
                .filter(|e| matches!(e, TransferEvent::Offered(_)))
                .count();
            if s.end.is_some() {
                break;
            }
            // (If the session's end already arrived, the offer was released by itself.)
            let _ = ib.control.decline(s.offer_id(), false);
        }
        assert!(offers >= 1, "seed {seed}");
        assert_eq!(shown, stream, "seed {seed} cut {cut}: output changed");
        assert!(
            rec.lock().unwrap().is_empty(),
            "nothing may be sent to the remote when declining quietly"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unanswered_offer_releases_the_output() {
    let (session, tx, rx, _wrx) = fake_session();
    let opts = InbandOptions {
        offer_timeout: Duration::from_millis(300),
        ..InbandOptions::default()
    };
    let mut ib = attach(session, rx, opts);
    let mut stream = b"hello\r\n**\x18B00000000000000\r\x8a\x11".to_vec();
    stream.extend_from_slice(b"world\r\n");
    tx.send(SessionEvent::Data(Bytes::from(stream.clone())))
        .await
        .unwrap();
    let s = collect(&mut ib, 10, |s| s.text.len() >= stream.len()).await;
    assert_eq!(s.text, stream);
    assert!(
        s.tx_events
            .iter()
            .any(|e| matches!(e, TransferEvent::Offered(_)))
    );
    // A timeout is its own final event, not a cancel by the user.
    assert!(
        s.tx_events
            .iter()
            .any(|e| matches!(e, TransferEvent::OfferExpired))
    );
    assert!(
        !s.tx_events
            .iter()
            .any(|e| matches!(e, TransferEvent::Cancelled { .. }))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn held_prefix_bytes_are_released_by_the_timer() {
    let (session, tx, rx, _wrx) = fake_session();
    let mut ib = attach(session, rx, InbandOptions::default());
    tx.send(SessionEvent::Data(Bytes::from_static(b"2 * 3 = 6 **")))
        .await
        .unwrap();
    let t0 = Instant::now();
    let s = collect(&mut ib, 5, |s| s.text.len() >= 12).await;
    assert_eq!(s.text, b"2 * 3 = 6 **");
    assert!(
        t0.elapsed() < Duration::from_millis(500),
        "{:?}",
        t0.elapsed()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn decline_with_abort_sends_the_abort_and_hides_the_junk_then_text_returns() {
    let files = [("big.bin", data(2_000_000, 1))];
    let (session, tx, rx, wrx) = fake_session();
    let mut ib = attach(session, rx, InbandOptions::default());
    let remote = run_peer(
        zsender(&files),
        b"x\r\n".to_vec(),
        b"$ later text\r\n".to_vec(),
        tx,
        wrx,
        1,
        4000,
    );
    let offer_id = collect(&mut ib, 20, |s| {
        s.tx_events
            .iter()
            .any(|e| matches!(e, TransferEvent::Offered(_)))
    })
    .await
    .offer_id();
    assert!(ib.control.cancel(offer_id));
    let s = collect(&mut ib, 20, |s| s.tx_events.iter().any(is_final)).await;
    assert!(matches!(
        s.tx_events.last(),
        Some(TransferEvent::Cancelled { by_user: true })
    ));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let got = remote.got.lock().unwrap().clone();
    assert!(
        got.windows(8).any(|w| w == [24u8; 8]),
        "eight CAN were sent: {got:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_during_transfer_sends_the_abort_and_ends_once() {
    let files = [("big.bin", data(40_000_000, 1))];
    let (session, tx, rx, wrx) = fake_session();
    let mut ib = attach(session, rx, InbandOptions::default());
    let remote = run_peer(
        zsender(&files),
        Vec::new(),
        b"$ ".to_vec(),
        tx,
        wrx,
        1,
        1500,
    );
    let offer_id = collect(&mut ib, 20, |s| {
        s.tx_events
            .iter()
            .any(|e| matches!(e, TransferEvent::Offered(_)))
    })
    .await
    .offer_id();
    let sink = MemSink::new();
    assert!(
        ib.control
            .accept(offer_id, Role::Receive(Box::new(sink.clone())))
    );
    let _ = collect(&mut ib, 20, |s| {
        s.tx_events
            .iter()
            .any(|e| matches!(e, TransferEvent::Progress { bytes, .. } if *bytes > 10_000))
    })
    .await;
    assert!(ib.control.cancel(offer_id));
    let s = collect(&mut ib, 20, |s| s.tx_events.iter().any(is_final)).await;
    assert_eq!(s.tx_events.iter().filter(|e| is_final(e)).count(), 1);
    assert!(matches!(
        s.tx_events.iter().rev().find(|e| is_final(e)),
        Some(TransferEvent::Cancelled { by_user: true })
    ));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        remote
            .got
            .lock()
            .unwrap()
            .windows(8)
            .any(|w| w == [24u8; 8])
    );
    // The partial is not marked complete.
    assert!(sink.taken().iter().all(|f| !f.complete));
}

#[tokio::test(flavor = "multi_thread")]
async fn session_end_during_a_transfer_fails_it_before_the_end_event() {
    let files = [("big.bin", data(3_000_000, 1))];
    let (session, tx, rx, wrx) = fake_session();
    let mut ib = attach(session, rx, InbandOptions::default());
    let tx2 = tx.clone();
    let _remote = run_peer(zsender(&files), Vec::new(), Vec::new(), tx, wrx, 1, 1500);
    let offer_id = collect(&mut ib, 20, |s| {
        s.tx_events
            .iter()
            .any(|e| matches!(e, TransferEvent::Offered(_)))
    })
    .await
    .offer_id();
    assert!(
        ib.control
            .accept(offer_id, Role::Receive(Box::new(MemSink::new())))
    );
    let _ = collect(&mut ib, 20, |s| {
        s.tx_events
            .iter()
            .any(|e| matches!(e, TransferEvent::Progress { .. }))
    })
    .await;
    tx2.send(SessionEvent::End(SessionEnd::ClosedByRemote))
        .await
        .unwrap();
    let s = collect(&mut ib, 20, |s| s.end.is_some()).await;
    let fin: Vec<_> = s.tx_events.iter().filter(|e| is_final(e)).collect();
    assert_eq!(fin.len(), 1, "{:?}", s.tx_events);
    assert!(
        matches!(fin[0], TransferEvent::Failed(FailReason::SessionEnded)),
        "{:?}",
        fin[0]
    );
    let last_tx = s.order.iter().rposition(|o| *o == "transfer").unwrap();
    let end = s.order.iter().position(|o| *o == "end").unwrap();
    assert!(
        last_tx < end,
        "the transfer must end before the session's End"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hostile_remote_that_floods_garbage_ends_in_bounded_time() {
    let (session, tx, rx, _wrx) = fake_session();
    let limits = Limits {
        stall_timeout: Duration::from_millis(600),
        retry_timeout: Duration::from_millis(150),
        max_retries: 3,
        ..Limits::default()
    };
    let mut ib = attach(
        session,
        rx,
        InbandOptions {
            limits,
            ..InbandOptions::default()
        },
    );
    tx.send(SessionEvent::Data(Bytes::from_static(
        b"**\x18B00000000000000\r\x8a\x11",
    )))
    .await
    .unwrap();
    let offer_id = collect(&mut ib, 10, |s| {
        s.tx_events
            .iter()
            .any(|e| matches!(e, TransferEvent::Offered(_)))
    })
    .await
    .offer_id();
    ib.control
        .accept(offer_id, Role::Receive(Box::new(MemSink::new())));
    let flood = tokio::spawn(async move {
        let mut rng = Rng::new(1);
        for _ in 0..100_000 {
            if tx
                .send(SessionEvent::Data(Bytes::from(rng.bytes(4096))))
                .await
                .is_err()
            {
                break;
            }
        }
    });
    let t0 = Instant::now();
    let s = collect(&mut ib, 20, |s| s.tx_events.iter().any(is_final)).await;
    assert!(
        matches!(s.tx_events.last(), Some(TransferEvent::Failed(_))),
        "{:?}",
        s.tx_events.last()
    );
    assert!(t0.elapsed() < Duration::from_secs(15), "{:?}", t0.elapsed());
    flood.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn mismatched_accept_fails_once_and_tells_the_remote_to_stop() {
    let (session, tx, rx, wrx) = fake_session();
    let mut ib = attach(session, rx, InbandOptions::default());
    let remote = run_peer(
        zsender(&[("x", vec![1; 10])]),
        Vec::new(),
        Vec::new(),
        tx,
        wrx,
        1,
        50,
    );
    let offer_id = collect(&mut ib, 10, |s| {
        s.tx_events
            .iter()
            .any(|e| matches!(e, TransferEvent::Offered(_)))
    })
    .await
    .offer_id();
    ib.control
        .accept(offer_id, Role::Send(vec![MemSource::file("x", vec![1])]));
    let s = collect(&mut ib, 10, |s| s.tx_events.iter().any(is_final)).await;
    assert!(
        matches!(
            s.tx_events.last(),
            Some(TransferEvent::Failed(FailReason::Mismatch(_)))
        ),
        "{:?}",
        s.tx_events
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        remote
            .got
            .lock()
            .unwrap()
            .windows(8)
            .any(|w| w == [24u8; 8])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn detect_on_false_passes_zrqinit_through_with_zero_offers() {
    let (session, tx, rx, _wrx) = fake_session();
    let mut ib = attach(
        session,
        rx,
        InbandOptions {
            detect_on: false,
            ..InbandOptions::default()
        },
    );
    let sig = Bytes::from_static(b"**\x18B00000000000000\r\x8a\x11");
    tx.send(SessionEvent::Data(sig.clone())).await.unwrap();
    drop(tx);
    let s = collect(&mut ib, 5, |s| s.end.is_some()).await;
    assert!(
        !s.tx_events
            .iter()
            .any(|e| matches!(e, TransferEvent::Offered(_))),
        "expected zero Offered events, got {:?}",
        s.tx_events
    );
    assert_eq!(s.text, sig.as_ref());
}
