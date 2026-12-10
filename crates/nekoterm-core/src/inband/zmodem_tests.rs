use super::*;
use crate::inband::testkit::*;
use crate::inband::{MemSink, MemSource};

fn parse_all(data: &[u8], rx: bool, chunk: usize) -> Vec<(Frame, Vec<u8>)> {
    let mut p = Parser::new(rx);
    let mut v = Vec::new();
    for c in data.chunks(chunk.max(1)) {
        let mut i = 0;
        while let Some(f) = p.step(c, &mut i) {
            let d = p.take_data();
            v.push((f, d));
        }
    }
    v
}

#[test]
fn hex_headers_match_the_published_wire_form() {
    let mut out = Vec::new();
    write_hex_header(&mut out, ZRQINIT, [0; 4]);
    assert_eq!(out, b"**\x18B00000000000000\r\x8a\x11");
    // ZRINIT with flags 0x23 as sent by common receivers (CRC-16 be50).
    let mut out = Vec::new();
    write_hex_header(&mut out, ZRINIT, [0, 0, 0, 0x23]);
    assert_eq!(out, b"**\x18B0100000023be50\r\x8a\x11");
    // ZFIN and ZACK carry no XON.
    let mut out = Vec::new();
    write_hex_header(&mut out, ZFIN, [0; 4]);
    assert_eq!(out.last(), Some(&0x8a));
    let mut out = Vec::new();
    write_hex_header(&mut out, ZRPOS, 0x0102_0304u32.to_le_bytes());
    let f = parse_all(&out, true, 1000);
    assert_eq!(f.len(), 1);
    assert_eq!(
        f[0].0,
        Frame::Hdr(Hdr {
            typ: ZRPOS,
            p: [4, 3, 2, 1],
            enc: Enc::Hex
        })
    );
}

#[test]
fn every_frame_type_roundtrips_in_every_encoding_and_chunking() {
    let tab = esc_table(Esc::default());
    for typ in 0..=ZSTDERR {
        for crc32 in [false, true] {
            let p = [typ ^ 0x18, 0x18, 0x11, 0xff];
            let mut out = Vec::new();
            write_bin_header(&mut out, typ, p, crc32, &tab);
            for chunk in [1, 2, 3, 1000] {
                let f = parse_all(&out, false, chunk);
                assert_eq!(
                    f,
                    vec![(
                        Frame::Hdr(Hdr {
                            typ,
                            p,
                            enc: if crc32 { Enc::Bin32 } else { Enc::Bin }
                        }),
                        vec![]
                    )],
                    "typ {typ} crc32 {crc32} chunk {chunk}"
                );
            }
        }
        let mut out = Vec::new();
        write_hex_header(&mut out, typ, [1, 2, 3, 4]);
        assert!(
            matches!(parse_all(&out, false, 1)[0].0, Frame::Hdr(h) if h.typ == typ && h.enc == Enc::Hex)
        );
    }
}

#[test]
fn corrupted_headers_are_rejected() {
    let tab = esc_table(Esc::default());
    let mut out = Vec::new();
    write_bin_header(&mut out, ZRPOS, [1, 0, 0, 0], false, &tab);
    let n = out.len();
    out[n - 1] ^= 1;
    assert_eq!(parse_all(&out, false, 7)[0].0, Frame::BadHdr);
    let mut out = Vec::new();
    write_hex_header(&mut out, ZRPOS, [1, 0, 0, 0]);
    out[8] = b'f';
    assert_eq!(parse_all(&out, false, 7)[0].0, Frame::BadHdr);
}

#[test]
fn all_byte_values_roundtrip_in_subpackets_for_every_escape_mode() {
    let data: Vec<u8> = (0..=255u8)
        .chain((0..=255u8).rev())
        .chain(b"@\r@\r\r@\x8d".iter().copied())
        .collect();
    for esc in [
        Esc::default(),
        Esc {
            ctl: true,
            hi: false,
        },
        Esc {
            ctl: false,
            hi: true,
        },
        Esc {
            ctl: true,
            hi: true,
        },
    ] {
        let tab = esc_table(esc);
        for crc32 in [false, true] {
            for term in [ZCRCE, ZCRCG, ZCRCQ, ZCRCW] {
                let mut out = Vec::new();
                write_subpacket(&mut out, &data, term, crc32, &tab);
                // No byte that flow control may eat appears raw; with ESCCTL no control byte at all.
                let mut i = 0;
                while i < out.len() {
                    if out[i] == ZDLE {
                        i += 2;
                        continue;
                    }
                    assert!(
                        !matches!(out[i], 0x10 | 0x11 | 0x13 | 0x90 | 0x91 | 0x93),
                        "raw flow control byte {:#x} {esc:?}",
                        out[i]
                    );
                    if esc.ctl {
                        assert!(
                            out[i] >= 0x20
                                && out[i] != 0x7f
                                && out[i] != 0xff
                                && !(0x80..0xa0).contains(&out[i]),
                            "raw control {:#x} with ESCCTL",
                            out[i]
                        );
                    }
                    i += 1;
                }
                let mut with_hdr = Vec::new();
                write_bin_header(&mut with_hdr, ZDATA, [0; 4], crc32, &tab);
                with_hdr.extend_from_slice(&out);
                for chunk in [1, 5, 4096] {
                    let f = parse_all(&with_hdr, true, chunk);
                    assert_eq!(
                        f.len(),
                        2,
                        "{esc:?} crc32 {crc32} term {term} chunk {chunk}: {f:?}"
                    );
                    assert_eq!(f[1], (Frame::Sub { term, ok: true }, data.clone()));
                }
            }
        }
    }
}

#[test]
fn cr_after_at_is_escaped() {
    let tab = esc_table(Esc::default());
    let mut out = Vec::new();
    write_subpacket(&mut out, b"a@\rb\r", ZCRCE, false, &tab);
    assert!(out.windows(3).any(|w| w == [b'@', ZDLE, 0x4d]));
    assert!(out.windows(2).any(|w| w == *b"b\r"));
}

#[test]
fn data_crc_failure_and_five_cans() {
    let tab = esc_table(Esc::default());
    let mut out = Vec::new();
    write_bin_header(&mut out, ZDATA, [0; 4], true, &tab);
    write_subpacket(&mut out, b"hello world", ZCRCG, true, &tab);
    let n = out.len();
    out[n - 7] ^= 4;
    let f = parse_all(&out, true, 3);
    assert!(
        matches!(f.last(), Some((Frame::Sub { ok: false, .. }, _))),
        "{f:?}"
    );
    assert_eq!(
        parse_all(&[ZDLE; 5], true, 1).last().map(|x| &x.0),
        Some(&Frame::Abort)
    );
    assert_eq!(
        parse_all(&ABORT, true, 2).last().map(|x| &x.0),
        Some(&Frame::Abort)
    );
    assert!(parse_all(&[ZDLE; 4], true, 1).is_empty());
}

fn file(name: &str, len: usize, seed: u64) -> (String, Vec<u8>) {
    (name.to_string(), Rng::new(seed).bytes(len))
}

struct Run {
    sink: MemSink,
    out: Outcome,
}

#[allow(clippy::too_many_arguments)]
fn transfer(
    files: &[(String, Vec<u8>)],
    pa: PipeProps,
    pb: PipeProps,
    chunking: Chunking,
    fa: Faults,
    fb: Faults,
    limits: Limits,
    sink: MemSink,
) -> Run {
    let t0 = Instant::now();
    let outs: Vec<OutFile> = files
        .iter()
        .map(|(n, d)| MemSource::file(n, d.clone()))
        .collect();
    let s = Sender::new(pa, limits.clone(), outs, t0);
    let r = Receiver::new(pb, limits, Box::new(sink.clone()), t0);
    let mut sim = Sim::new(Box::new(s), Box::new(r), chunking)
        .faults_a_to_b(fa)
        .faults_b_to_a(fb);
    let out = sim.run(5_000_000);
    Run { sink, out }
}

fn clean() -> (PipeProps, PipeProps) {
    (PipeProps::CLEAN, PipeProps::CLEAN)
}

fn check_ok(files: &[(String, Vec<u8>)], r: &Run) {
    assert!(
        !r.out.stuck,
        "stuck: a {:?} b {:?}",
        r.out.a_events.last(),
        r.out.b_events.last()
    );
    assert_eq!(final_count(&r.out.a_events), 1, "{:?}", r.out.a_events);
    assert_eq!(final_count(&r.out.b_events), 1, "{:?}", r.out.b_events);
    assert!(
        matches!(
            final_event(&r.out.a_events),
            Some(TransferEvent::Finished { .. })
        ),
        "sender: {:?}",
        final_event(&r.out.a_events)
    );
    assert!(
        matches!(
            final_event(&r.out.b_events),
            Some(TransferEvent::Finished { .. })
        ),
        "receiver: {:?}",
        final_event(&r.out.b_events)
    );
    let got = r.sink.taken();
    assert_eq!(got.len(), files.len());
    for ((n, d), g) in files.iter().zip(&got) {
        assert_eq!(&g.meta.name, n);
        assert!(g.complete);
        assert!(
            g.data == *d,
            "content of {n} differs ({} vs {} bytes)",
            g.data.len(),
            d.len()
        );
    }
}

#[test]
fn sizes_chunkings_and_escape_modes() {
    let sizes = [0usize, 1, 127, 1023, 1024, 1025, 3000, 100_000];
    for (si, &len) in sizes.iter().enumerate() {
        let files = vec![file("a file.bin", len, si as u64 + 1)];
        for chunking in [
            Chunking::Whole,
            Chunking::Bytes,
            Chunking::Random { seed: 3, max: 50 },
            Chunking::Random { seed: 4, max: 4000 },
        ] {
            if matches!(chunking, Chunking::Bytes) && len > 5000 {
                continue;
            }
            for (pa, pb) in [
                clean(),
                (PipeProps::CAUTIOUS, PipeProps::CLEAN),
                (PipeProps::CLEAN, PipeProps::CAUTIOUS),
                (PipeProps::CAUTIOUS, PipeProps::CAUTIOUS),
            ] {
                let r = transfer(
                    &files,
                    pa,
                    pb,
                    chunking,
                    Faults::default(),
                    Faults::default(),
                    Limits::default(),
                    MemSink::new(),
                );
                check_ok(&files, &r);
            }
        }
    }
}

#[test]
fn batch_with_awkward_names_and_results_independent_of_chunking() {
    let files = vec![
        file("one two.txt", 5000, 1),
        file("日本語🐈.bin", 0, 2),
        file("x", 1, 3),
        file("last file (2).tar.gz", 70_000, 4),
    ];
    let mut wires = Vec::new();
    for chunking in [
        Chunking::Whole,
        Chunking::Bytes,
        Chunking::Random { seed: 11, max: 33 },
    ] {
        let t0 = Instant::now();
        let outs: Vec<OutFile> = files
            .iter()
            .map(|(n, d)| MemSource::file(n, d.clone()))
            .collect();
        let sink = MemSink::new();
        let s = Sender::new(PipeProps::CLEAN, Limits::default(), outs, t0);
        let r = Receiver::new(
            PipeProps::CLEAN,
            Limits::default(),
            Box::new(sink.clone()),
            t0,
        );
        let mut sim = Sim::new(Box::new(s), Box::new(r), chunking);
        sim.keep_log = true;
        let out = sim.run(5_000_000);
        let r = Run { sink, out };
        check_ok(&files, &r);
        let started: Vec<u32> = r
            .out
            .b_events
            .iter()
            .filter_map(|e| {
                if let TransferEvent::FileStarted { index, .. } = e {
                    Some(*index)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(started, vec![0, 1, 2, 3]);
        wires.push((sim.log_a_to_b.clone(), sim.log_b_to_a.clone()));
    }
    // (The sender's byte stream itself may differ with the chunking: how far it runs ahead depends on
    // when the acknowledgements reach it. Files, names and events are what must not.)
    assert!(wires.iter().all(|w| !w.0.is_empty() && !w.1.is_empty()));
}

#[test]
fn the_receiver_never_resumes_even_when_the_sender_asks_for_recovery() {
    let (n, d) = file("big.bin", 50_000, 9);
    let sink = MemSink::new();
    let mut f = MemSource::file(&n, d.clone());
    f.meta.resume = true;
    let t0 = Instant::now();
    let s = Sender::new(PipeProps::CLEAN, Limits::default(), vec![f], t0);
    let r = Receiver::new(
        PipeProps::CLEAN,
        Limits::default(),
        Box::new(sink.clone()),
        t0,
    );
    let mut sim = Sim::new(
        Box::new(s),
        Box::new(r),
        Chunking::Random { seed: 1, max: 300 },
    );
    let out = sim.run(1_000_000);
    assert!(!out.stuck);
    let got = sink.taken();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].data, d);
    assert!(out.b_events.iter().any(|e| matches!(
        e,
        TransferEvent::FileStarted {
            resumed_from: 0,
            ..
        }
    )));
    assert!(out.a_to_b > 50_000, "{}", out.a_to_b);
}

#[test]
fn skip_by_the_sink() {
    let files = vec![file("skipme", 4000, 1), file("keep", 3000, 2)];
    let sink = MemSink::new();
    sink.skip.lock().unwrap().push("skipme".into());
    let r = transfer(
        &files,
        PipeProps::CLEAN,
        PipeProps::CLEAN,
        Chunking::Whole,
        Faults::default(),
        Faults::default(),
        Limits::default(),
        sink,
    );
    assert!(!r.out.stuck);
    let got = r.sink.taken();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].meta.name, "keep");
    assert!(r.out.a_events.iter().any(|e| matches!(
        e,
        TransferEvent::FileDone {
            index: 0,
            result: FileResult::Skipped,
            ..
        }
    )));
    assert!(matches!(
        final_event(&r.out.a_events),
        Some(TransferEvent::Finished {
            files_ok: 1,
            files_skipped: 1,
            ..
        })
    ));
}

#[test]
fn receiver_user_skip_mid_file_moves_on() {
    let files = [file("first", 400_000, 1), file("second", 3000, 2)];
    let t0 = Instant::now();
    let outs: Vec<OutFile> = files
        .iter()
        .map(|(n, d)| MemSource::file(n, d.clone()))
        .collect();
    let sink = MemSink::new();
    let mut sim = Sim::new(
        Box::new(Sender::new(PipeProps::CLEAN, Limits::default(), outs, t0)),
        Box::new(Receiver::new(
            PipeProps::CLEAN,
            Limits::default(),
            Box::new(sink.clone()),
            t0,
        )),
        Chunking::Whole,
    );
    let _ = sim.run(12);
    let mut ev = Vec::new();
    let mut out = Vec::new();
    sim.b.m.control(
        &mut Io {
            out: &mut out,
            events: &mut ev,
            now: sim.now,
        },
        Control::Skip,
    );
    sim.b.events.append(&mut ev);
    let mut a_out = Vec::new();
    sim.a.m.input(
        &mut Io {
            out: &mut a_out,
            events: &mut sim.a.events,
            now: sim.now,
        },
        &out,
    );
    let o = sim.run(2_000_000);
    assert!(!o.stuck, "{:?}", o.b_events.last());
    let got = sink.taken();
    assert_eq!(got.last().map(|g| g.meta.name.as_str()), Some("second"));
    assert_eq!(got.last().map(|g| g.data.clone()), Some(files[1].1.clone()));
}

#[test]
fn lossy_pipe_recovers_with_correct_content() {
    let files = vec![file("lossy.bin", 200_000, 5), file("tiny", 10, 6)];
    for seed in 1..=12u64 {
        let fa = Faults {
            drop_ppm: 400,
            corrupt_ppm: 400,
            garbage_ppm: 200,
            seed,
            ..Faults::default()
        };
        let fb = Faults {
            drop_ppm: 5000,
            corrupt_ppm: 3000,
            seed: seed + 100,
            ..Faults::default()
        };
        let r = transfer(
            &files,
            PipeProps::CLEAN,
            PipeProps::CLEAN,
            Chunking::Random { seed, max: 700 },
            fa,
            fb,
            Limits {
                max_retries: 200,
                stall_timeout: Duration::from_secs(600),
                ..Limits::default()
            },
            MemSink::new(),
        );
        eprintln!(
            "seed {seed}: elapsed {:?} a_to_b {} b_to_a {} a_last {:?} b_last {:?}",
            r.out.elapsed,
            r.out.a_to_b,
            r.out.b_to_a,
            final_event(&r.out.a_events),
            final_event(&r.out.b_events)
        );
        check_ok(&files, &r);
    }
}

#[test]
fn flow_control_eating_pipe_with_escctl() {
    let files = vec![file("fc.bin", 60_000, 8)];
    let f = Faults {
        eat_flow_control: true,
        ..Faults::default()
    };
    let r = transfer(
        &files,
        PipeProps::CAUTIOUS,
        PipeProps::CAUTIOUS,
        Chunking::Random { seed: 2, max: 200 },
        f.clone(),
        f,
        Limits::default(),
        MemSink::new(),
    );
    check_ok(&files, &r);
}

#[test]
fn dead_link_ends_in_bounded_virtual_time() {
    let files = vec![file("dead.bin", 500_000, 5)];
    let f = Faults {
        die_after: 20_000,
        ..Faults::default()
    };
    let r = transfer(
        &files,
        PipeProps::CLEAN,
        PipeProps::CLEAN,
        Chunking::Whole,
        f,
        Faults::default(),
        Limits::default(),
        MemSink::new(),
    );
    assert!(!r.out.stuck);
    assert!(
        matches!(final_event(&r.out.b_events), Some(TransferEvent::Failed(_))),
        "{:?}",
        final_event(&r.out.b_events)
    );
    assert!(matches!(
        final_event(&r.out.a_events),
        Some(TransferEvent::Failed(_))
    ));
    assert!(
        r.out.elapsed < Duration::from_secs(120),
        "{:?}",
        r.out.elapsed
    );
    assert!(r.sink.taken().iter().all(|f| !f.complete));
}

#[test]
fn cancel_from_either_side() {
    for who in 0..2 {
        let files = [file("c.bin", 2_000_000, 1)];
        let t0 = Instant::now();
        let outs: Vec<OutFile> = files
            .iter()
            .map(|(n, d)| MemSource::file(n, d.clone()))
            .collect();
        let sink = MemSink::new();
        let mut sim = Sim::new(
            Box::new(Sender::new(PipeProps::CLEAN, Limits::default(), outs, t0)),
            Box::new(Receiver::new(
                PipeProps::CLEAN,
                Limits::default(),
                Box::new(sink.clone()),
                t0,
            )),
            Chunking::Whole,
        );
        let _ = sim.run(30);
        let now = sim.now;
        let (me, peer) = if who == 0 {
            (&mut sim.a, &mut sim.b)
        } else {
            (&mut sim.b, &mut sim.a)
        };
        let mut out = Vec::new();
        me.m.control(
            &mut Io {
                out: &mut out,
                events: &mut me.events,
                now,
            },
            Control::Cancel,
        );
        assert!(
            out.ends_with(&ABORT),
            "abort sequence: CAN x8 then backspaces"
        );
        assert_eq!(me.m.phase(), Phase::Aborted);
        assert!(
            me.events
                .iter()
                .any(|e| matches!(e, TransferEvent::Cancelled { by_user: true }))
        );
        peer.m.input(
            &mut Io {
                out: &mut Vec::new(),
                events: &mut peer.events,
                now,
            },
            &out,
        );
        assert_eq!(peer.m.phase(), Phase::Aborted);
        assert!(
            peer.events
                .iter()
                .any(|e| matches!(e, TransferEvent::Failed(FailReason::RemoteCancelled(_)))),
            "{:?}",
            peer.events
        );
        assert_eq!(final_count(&me.events), 1);
        assert_eq!(final_count(&peer.events), 1);
    }
}

// ----- hostile peers --------------------------------------------------------------------------

fn feed_receiver(r: &mut Receiver, data: &[u8], now: Instant) -> (Vec<u8>, Vec<TransferEvent>) {
    let mut out = Vec::new();
    let mut ev = Vec::new();
    r.input(
        &mut Io {
            out: &mut out,
            events: &mut ev,
            now,
        },
        data,
    );
    (out, ev)
}

fn zfile(name: &[u8], size: u64) -> Vec<u8> {
    let tab = esc_table(Esc::default());
    let mut v = Vec::new();
    write_bin_header(&mut v, ZFILE, [0, 0, 0, 1], false, &tab);
    let mut info = name.to_vec();
    info.push(0);
    info.extend_from_slice(format!("{size} 0 100644 0 1 {size}").as_bytes());
    info.push(0);
    write_subpacket(&mut v, &info, ZCRCW, false, &tab);
    v
}

#[test]
fn hostile_names_are_sanitised_or_refused() {
    for (raw, want) in [
        (&b"../../etc/passwd"[..], Some("passwd")),
        (b"/abs/olute", Some("olute")),
        (b"..", None),
        (b"a\x1b]0;x\x07b", Some("a_]0;x_b")),
        (b"", None),
    ] {
        let t0 = Instant::now();
        let sink = MemSink::new();
        let mut r = Receiver::new(
            PipeProps::CLEAN,
            Limits::default(),
            Box::new(sink.clone()),
            t0,
        );
        let (_, ev) = feed_receiver(&mut r, &zfile(raw, 10), t0);
        match want {
            Some(w) => assert!(
                ev.iter()
                    .any(|e| matches!(e, TransferEvent::FileStarted { name, .. } if name == w)),
                "{raw:?}: {ev:?}"
            ),
            None => assert!(
                ev.iter().any(|e| matches!(
                    e,
                    TransferEvent::FileDone {
                        result: FileResult::Failed(FailReason::BadName(_)),
                        ..
                    }
                )),
                "{raw:?}: {ev:?}"
            ),
        }
    }
}

#[test]
fn announced_size_over_the_limit_is_refused_and_actual_overrun_is_cut() {
    let t0 = Instant::now();
    let limits = Limits {
        max_file_bytes: 5000,
        ..Limits::default()
    };
    let mut r = Receiver::new(
        PipeProps::CLEAN,
        limits.clone(),
        Box::new(MemSink::new()),
        t0,
    );
    let (out, ev) = feed_receiver(&mut r, &zfile(b"big", 1 << 30), t0);
    assert!(ev.iter().any(|e| matches!(
        e,
        TransferEvent::FileDone {
            result: FileResult::Failed(FailReason::LimitExceeded(_)),
            ..
        }
    )));
    assert!(!out.is_empty() && r.phase() == Phase::Running);
    let sink = MemSink::new();
    let mut r = Receiver::new(PipeProps::CLEAN, limits, Box::new(sink.clone()), t0);
    let _ = feed_receiver(&mut r, &zfile(b"liar", 10), t0);
    let tab = esc_table(Esc::default());
    let mut stream = Vec::new();
    write_bin_header(&mut stream, ZDATA, [0; 4], true, &tab);
    for _ in 0..20 {
        write_subpacket(&mut stream, &[7u8; 1024], ZCRCG, true, &tab);
    }
    let (out, ev) = feed_receiver(&mut r, &stream, t0);
    assert_eq!(r.phase(), Phase::Aborted, "{ev:?}");
    assert!(out.ends_with(&ABORT));
    assert!(
        ev.iter()
            .any(|e| matches!(e, TransferEvent::Failed(FailReason::LimitExceeded(_))))
    );
    assert!(
        sink.taken()
            .iter()
            .all(|f| f.data.len() <= 5000 + 1024 && !f.complete)
    );
}

#[test]
fn garbage_flood_and_silence_end_in_bounded_time() {
    let t0 = Instant::now();
    let mut r = Receiver::new(
        PipeProps::CLEAN,
        Limits::default(),
        Box::new(MemSink::new()),
        t0,
    );
    let mut rng = Rng::new(3);
    for _ in 0..100 {
        let junk = rng.bytes(5000);
        let _ = feed_receiver(&mut r, &junk, t0);
    }
    let mut now = t0;
    let mut out = Vec::new();
    let mut ev = Vec::new();
    while r.phase() == Phase::Running {
        now = r
            .deadline()
            .unwrap_or(now + Duration::from_secs(1))
            .max(now);
        r.tick(&mut Io {
            out: &mut out,
            events: &mut ev,
            now,
        });
        assert!(now.duration_since(t0) < Duration::from_secs(300));
    }
    assert!(matches!(ev.last(), Some(TransferEvent::Failed(_))));
    assert!(out.ends_with(&ABORT));
}

#[test]
fn zcommand_is_never_executed_and_zsinit_attention_is_ignored() {
    let t0 = Instant::now();
    let mut r = Receiver::new(
        PipeProps::CLEAN,
        Limits::default(),
        Box::new(MemSink::new()),
        t0,
    );
    let tab = esc_table(Esc::default());
    let mut v = Vec::new();
    write_bin_header(&mut v, ZCOMMAND, [0; 4], false, &tab);
    write_subpacket(&mut v, b"rm -rf /\0", ZCRCW, false, &tab);
    let (out, ev) = feed_receiver(&mut r, &v, t0);
    let f = parse_all(&out, false, 1);
    assert!(
        f.iter()
            .any(|(fr, _)| matches!(fr, Frame::Hdr(h) if h.typ == ZCOMPL && h.p[0] != 0)),
        "{f:?}"
    );
    assert!(ev.is_empty());
    let mut v = Vec::new();
    write_bin_header(&mut v, ZSINIT, [0; 4], false, &tab);
    write_subpacket(&mut v, b"\x03echo hi\r\0", ZCRCW, false, &tab);
    let (out, _) = feed_receiver(&mut r, &v, t0);
    assert!(
        parse_all(&out, false, 1)
            .iter()
            .any(|(fr, _)| matches!(fr, Frame::Hdr(h) if h.typ == ZACK))
    );
}

#[test]
fn sender_uses_windowed_zcrcw_when_the_receiver_cannot_stream() {
    let t0 = Instant::now();
    let data = Rng::new(1).bytes(50_000);
    let mut s = Sender::new(
        PipeProps::CLEAN,
        Limits::default(),
        vec![MemSource::file("w", data.clone())],
        t0,
    );
    let mut out = Vec::new();
    let mut ev = Vec::new();
    let mut z = Vec::new();
    write_hex_header(&mut z, ZRINIT, [0; 4]);
    s.input(
        &mut Io {
            out: &mut out,
            events: &mut ev,
            now: t0,
        },
        &z,
    );
    let mut z = Vec::new();
    write_hex_header(&mut z, ZRPOS, [0; 4]);
    s.input(
        &mut Io {
            out: &mut out,
            events: &mut ev,
            now: t0,
        },
        &z,
    );
    out.clear();
    s.pump(&mut Io {
        out: &mut out,
        events: &mut ev,
        now: t0,
    });
    let f = parse_all(&out, true, 100);
    let subs: Vec<_> = f
        .iter()
        .filter_map(|(fr, _)| {
            if let Frame::Sub { term, .. } = fr {
                Some(*term)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(subs, vec![ZCRCW]);
    assert!(!s.wants_pump());
    let mut z = Vec::new();
    write_hex_header(&mut z, ZACK, 8192u32.to_le_bytes());
    s.input(
        &mut Io {
            out: &mut out,
            events: &mut ev,
            now: t0,
        },
        &z,
    );
    assert!(s.wants_pump());
}

#[test]
fn sender_honours_a_receiver_buffer_size() {
    let t0 = Instant::now();
    let data = Rng::new(1).bytes(60_000);
    let mut s = Sender::new(
        PipeProps::CLEAN,
        Limits::default(),
        vec![MemSource::file("w", data)],
        t0,
    );
    let mut out = Vec::new();
    let mut ev = Vec::new();
    let mut z = Vec::new();
    write_hex_header(&mut z, ZRINIT, [0x20, 0x4e, 0, CANFDX | CANOVIO | CANFC32]); // 20000-byte buffer
    s.input(
        &mut Io {
            out: &mut out,
            events: &mut ev,
            now: t0,
        },
        &z,
    );
    let mut z = Vec::new();
    write_hex_header(&mut z, ZRPOS, [0; 4]);
    s.input(
        &mut Io {
            out: &mut out,
            events: &mut ev,
            now: t0,
        },
        &z,
    );
    out.clear();
    s.pump(&mut Io {
        out: &mut out,
        events: &mut ev,
        now: t0,
    });
    let subs: Vec<u8> = parse_all(&out, true, 100)
        .iter()
        .filter_map(|(fr, _)| {
            if let Frame::Sub { term, .. } = fr {
                Some(*term)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(subs, vec![ZCRCG, ZCRCG, ZCRCW]);
}

#[test]
fn zrpos_beyond_the_file_and_endless_zrpos_fail() {
    let t0 = Instant::now();
    let mut s = Sender::new(
        PipeProps::CLEAN,
        Limits::default(),
        vec![MemSource::file("w", vec![1; 100])],
        t0,
    );
    let mut out = Vec::new();
    let mut ev = Vec::new();
    let mut z = Vec::new();
    write_hex_header(&mut z, ZRINIT, [0, 0, 0, CANFDX | CANOVIO | CANFC32]);
    write_hex_header(&mut z, ZRPOS, 5000u32.to_le_bytes());
    s.input(
        &mut Io {
            out: &mut out,
            events: &mut ev,
            now: t0,
        },
        &z,
    );
    assert_eq!(s.phase(), Phase::Aborted);
    assert!(matches!(
        ev.last(),
        Some(TransferEvent::Failed(FailReason::Protocol(_)))
    ));
    let mut s = Sender::new(
        PipeProps::CLEAN,
        Limits::default(),
        vec![MemSource::file("w", vec![1; 100])],
        t0,
    );
    let mut ev = Vec::new();
    let mut z = Vec::new();
    write_hex_header(&mut z, ZRINIT, [0, 0, 0, CANFDX | CANOVIO | CANFC32]);
    s.input(
        &mut Io {
            out: &mut out,
            events: &mut ev,
            now: t0,
        },
        &z,
    );
    // The same position over and over, each time well after the restart could have arrived.
    for i in 0..50u32 {
        let mut z = Vec::new();
        write_hex_header(&mut z, ZRPOS, 0u32.to_le_bytes());
        s.input(
            &mut Io {
                out: &mut out,
                events: &mut ev,
                now: t0 + Duration::from_secs(u64::from(i)),
            },
            &z,
        );
    }
    assert_eq!(s.phase(), Phase::Aborted);
}

#[test]
fn big_files_are_refused_not_wrapped() {
    let t0 = Instant::now();
    let mut r = Receiver::new(
        PipeProps::CLEAN,
        Limits::default(),
        Box::new(MemSink::new()),
        t0,
    );
    let (_, ev) = feed_receiver(&mut r, &zfile(b"huge", 5 << 30), t0);
    assert!(ev.iter().any(|e| matches!(
        e,
        TransferEvent::FileDone {
            result: FileResult::Failed(FailReason::LimitExceeded(_)),
            ..
        }
    )));
}

#[test]
fn a_refused_name_reaches_the_event_without_control_or_bidi_characters() {
    let t0 = Instant::now();
    let mut r = Receiver::new(
        PipeProps::CLEAN,
        Limits::default(),
        Box::new(MemSink::new()),
        t0,
    );
    // Too long, so it is refused; it starts with a right-to-left override and has a bell and a
    // zero-width space inside.
    let mut name = "\u{202e}evil\x07\u{200b}".as_bytes().to_vec();
    name.extend(std::iter::repeat_n(b'a', 300));
    let (_, ev) = feed_receiver(&mut r, &zfile(&name, 10), t0);
    let shown = ev
        .iter()
        .find_map(|e| match e {
            TransferEvent::FileStarted { name, .. } => Some(name.clone()),
            _ => None,
        })
        .expect("the refused file is reported");
    assert!(shown.starts_with("evilaaa"), "{shown:?}");
    assert!(
        !shown
            .chars()
            .any(|c| c.is_control() || "\u{202e}\u{200b}".contains(c)),
        "{shown:?}"
    );
    assert!(shown.chars().count() <= 41, "{}", shown.chars().count());
    assert!(ev.iter().any(|e| matches!(
        e,
        TransferEvent::FileDone {
            result: FileResult::Failed(FailReason::BadName(_)),
            ..
        }
    )));
}

#[test]
fn rest_after_oo_goes_back_to_the_terminal_whatever_the_chunking() {
    for step in [1usize, 1000] {
        let t0 = Instant::now();
        let mut ev = Vec::new();
        let mut out = Vec::new();
        let mut r = Receiver::new(
            PipeProps::CLEAN,
            Limits::default(),
            Box::new(MemSink::new()),
            t0,
        );
        let mut z = Vec::new();
        write_hex_header(&mut z, ZFIN, [0; 4]);
        z.extend_from_slice(b"OOuser@host:~$ ");
        for b in z.chunks(step) {
            r.input(
                &mut Io {
                    out: &mut out,
                    events: &mut ev,
                    now: t0,
                },
                b,
            );
        }
        assert_eq!(r.phase(), Phase::Done);
        assert_eq!(r.take_rest(), b"user@host:~$ ");
    }
}

#[test]
fn zsinit_after_a_hex_header_accepts_either_crc_width() {
    for crc32 in [false, true] {
        let tab = esc_table(Esc {
            ctl: true,
            hi: false,
        });
        let mut v = Vec::new();
        write_hex_header(&mut v, ZSINIT, [0, 0, 0, ESCCTL]);
        write_subpacket(&mut v, b"\0", ZCRCW, crc32, &tab);
        for chunk in [1, 3, 100] {
            let f = parse_all(&v, true, chunk);
            assert_eq!(f.len(), 2, "crc32 {crc32} chunk {chunk}: {f:?}");
            assert_eq!(
                f[1].0,
                Frame::Sub {
                    term: ZCRCW,
                    ok: true
                }
            );
        }
    }
}

#[test]
fn a_new_zdata_header_follows_every_zcrcw() {
    // ZCRCW ends the data frame; what follows its acknowledgement must start with a ZDATA header
    // (a real receiver ignores data without one).
    let t0 = Instant::now();
    let data = Rng::new(2).bytes(40_000);
    let mut s = Sender::new(
        PipeProps::CLEAN,
        Limits::default(),
        vec![MemSource::file("w", data)],
        t0,
    );
    let mut out = Vec::new();
    let mut ev = Vec::new();
    let mut z = Vec::new();
    write_hex_header(&mut z, ZRINIT, [0; 4]); // cannot stream: one subpacket per acknowledgement
    write_hex_header(&mut z, ZRPOS, [0; 4]);
    s.input(
        &mut Io {
            out: &mut out,
            events: &mut ev,
            now: t0,
        },
        &z,
    );
    for _ in 0..4 {
        s.pump(&mut Io {
            out: &mut out,
            events: &mut ev,
            now: t0,
        });
        let pos = s.cur.as_ref().map_or(0, |c| c.pos);
        let mut a = Vec::new();
        write_hex_header(&mut a, ZACK, (pos as u32).to_le_bytes());
        s.input(
            &mut Io {
                out: &mut out,
                events: &mut ev,
                now: t0,
            },
            &a,
        );
    }
    let frames = parse_all(&out, true, 4096);
    let mut after_w = false;
    let mut checked = 0;
    for (f, _) in &frames {
        match f {
            Frame::Hdr(h) if h.typ == ZDATA => after_w = false,
            Frame::Sub { term, .. } => {
                assert!(
                    !after_w,
                    "a subpacket followed ZCRCW without a ZDATA header: {frames:?}"
                );
                if *term == ZCRCW {
                    after_w = true;
                    checked += 1;
                }
            }
            _ => {}
        }
    }
    assert!(checked >= 3, "{checked}");
}

/// A sender that is past the first request: ZRINIT, ZRPOS(0), a few bursts.
fn running_sender(t0: Instant) -> Sender {
    let mut s = Sender::new(
        PipeProps::CLEAN,
        Limits::default(),
        vec![MemSource::file("w", vec![1; 400_000])],
        t0,
    );
    let (mut out, mut ev) = (Vec::new(), Vec::new());
    let mut z = Vec::new();
    write_hex_header(&mut z, ZRINIT, [0, 0, 0, CANFDX | CANOVIO | CANFC32]);
    write_hex_header(&mut z, ZRPOS, 0u32.to_le_bytes());
    s.input(
        &mut Io {
            out: &mut out,
            events: &mut ev,
            now: t0,
        },
        &z,
    );
    for _ in 0..3 {
        out.clear();
        s.pump(&mut Io {
            out: &mut out,
            events: &mut ev,
            now: t0,
        });
    }
    s
}

fn zrpos(s: &mut Sender, pos: u32, now: Instant) {
    let (mut out, mut ev) = (Vec::new(), Vec::new());
    let mut z = Vec::new();
    write_hex_header(&mut z, ZRPOS, pos.to_le_bytes());
    s.input(
        &mut Io {
            out: &mut out,
            events: &mut ev,
            now,
        },
        &z,
    );
}

fn burst(s: &mut Sender, now: Instant) -> Vec<u8> {
    let (mut out, mut ev) = (Vec::new(), Vec::new());
    s.pump(&mut Io {
        out: &mut out,
        events: &mut ev,
        now,
    });
    out
}

#[test]
fn a_duplicate_zrpos_for_the_restart_in_flight_is_ignored_and_does_not_halve_again() {
    let t0 = Instant::now();
    let t1 = t0 + Duration::from_secs(1);
    // One error, then the burst after the restart.
    let mut a = running_sender(t0);
    zrpos(&mut a, 1000, t1);
    assert!(
        a.take_purge(),
        "a restart asks the driver to drop what is queued"
    );
    let once = burst(&mut a, t1);
    // The same error reported three times while the restart is on its way.
    let mut b = running_sender(t0);
    zrpos(&mut b, 1000, t1);
    assert!(b.take_purge());
    for k in 1..=3 {
        zrpos(&mut b, 1000, t1 + Duration::from_millis(50 * k));
        assert!(!b.take_purge(), "a duplicate must not restart again");
    }
    let thrice = burst(&mut b, t1 + Duration::from_millis(200));
    assert!(!once.is_empty());
    assert_eq!(
        once, thrice,
        "duplicates changed what is sent (halved again or restarted)"
    );
    // After the restart had time to arrive, the same position is a new error again.
    zrpos(&mut b, 1000, t1 + Duration::from_secs(2));
    assert!(b.take_purge());
    assert!(burst(&mut b, t1 + Duration::from_secs(2)).len() < once.len());
}

#[test]
fn a_remote_modification_time_is_never_in_the_future() {
    // 0o77777777777 octal seconds is the year 2527.
    let mut info = b"f\0".to_vec();
    info.extend_from_slice(b"10 77777777777 100644");
    info.push(0);
    let i = parse_info(&info).expect("parses");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    assert!(i.mtime.is_some_and(|t| t <= now), "{:?}", i.mtime);
}

/// lrz's `sz` was seen to send its ZFIN twice (a NAK of ours made it repeat). Finishing at the second
/// header, before the sender's `OO`, left `sz` running: it read the user's next command as its input.
#[test]
fn a_repeated_zfin_does_not_end_the_wait_for_oo() {
    for step in [1usize, 5, 1000] {
        let t0 = Instant::now();
        let mut r = Receiver::new(
            PipeProps::CLEAN,
            Limits::default(),
            Box::new(MemSink::new()),
            t0,
        );
        let mut zfin = Vec::new();
        write_hex_header(&mut zfin, ZFIN, [0; 4]);
        let (out, _) = feed_receiver(&mut r, &zfin, t0);
        assert!(!out.is_empty(), "our ZFIN");
        assert_eq!(r.phase(), Phase::Running);
        // The repeat, cut every `step` bytes: read and dropped, nothing answered, still waiting.
        let mut sent = 0;
        for c in zfin.chunks(step) {
            let (out, ev) = feed_receiver(&mut r, c, t0);
            assert!(out.is_empty() && ev.is_empty());
            sent += c.len();
            assert_eq!(r.phase(), Phase::Running, "after {sent} bytes");
        }
        // The sender's OO ends it, and what follows is the terminal's.
        let (_, ev) = feed_receiver(&mut r, b"OO\r\n$ ", t0);
        assert_eq!(r.phase(), Phase::Done);
        assert!(
            ev.iter()
                .any(|e| matches!(e, TransferEvent::Finished { .. }))
        );
        assert_eq!(r.take_rest(), b"\r\n$ ");
    }
}

/// The grace period for a repeated ZRPOS belongs to one file. The next file's first ZRPOS(0) comes
/// right after the last file's own, and was taken for its echo: the sender then sat silent until
/// the receiver's retry timer (5 s) ran out, once per file.
#[test]
fn a_batch_of_small_files_does_not_wait_for_a_retry_between_files() {
    let files = [
        file("a", 3_000, 1),
        file("empty", 0, 2),
        file("b", 5, 3),
        file("c", 700, 4),
    ];
    let t0 = Instant::now();
    let outs: Vec<OutFile> = files
        .iter()
        .map(|(n, d)| MemSource::file(n, d.clone()))
        .collect();
    let sink = MemSink::new();
    let s = Sender::new(PipeProps::CLEAN, Limits::default(), outs, t0);
    let r = Receiver::new(
        PipeProps::CLEAN,
        Limits::default(),
        Box::new(sink.clone()),
        t0,
    );
    let mut sim = Sim::new(Box::new(s), Box::new(r), Chunking::Whole);
    let out = sim.run(100_000);
    let run = Run { sink, out };
    check_ok(&files, &run);
    let waited = sim.now.saturating_duration_since(t0);
    assert!(
        waited < Duration::from_secs(1),
        "the batch waited {waited:?} on timers"
    );
}

#[test]
fn a_file_that_ends_before_its_announced_size_is_not_reported_done() {
    let t0 = Instant::now();
    let sink = MemSink::new();
    let mut r = Receiver::new(
        PipeProps::CLEAN,
        Limits::default(),
        Box::new(sink.clone()),
        t0,
    );
    let _ = feed_receiver(&mut r, &zfile(b"short.bin", 100), t0);
    let tab = esc_table(Esc::default());
    let mut stream = Vec::new();
    write_bin_header(&mut stream, ZDATA, [0; 4], true, &tab);
    write_subpacket(&mut stream, &[7u8; 10], ZCRCE, true, &tab);
    write_hex_header(&mut stream, ZEOF, 10u32.to_le_bytes());
    let (_, ev) = feed_receiver(&mut r, &stream, t0);
    let results: Vec<&FileResult> = ev
        .iter()
        .filter_map(|e| match e {
            TransferEvent::FileDone { result, .. } => Some(result),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 1, "{ev:?}");
    match results[0] {
        FileResult::Failed(FailReason::Protocol(m)) => {
            assert!(m.contains("10") && m.contains("100"), "{m}");
        }
        other => panic!("a 10 byte file announced as 100 bytes must fail, got {other:?}"),
    }
    assert!(sink.taken().iter().all(|f| !f.complete));
}
