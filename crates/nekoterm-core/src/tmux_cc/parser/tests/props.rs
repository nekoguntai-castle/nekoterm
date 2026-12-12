//! Randomized-input properties of the control-mode parser and the client on top of it.
//!
//! The bytes come from the remote server (or from anything that can write into the terminal
//! before `tmux -CC` starts), so they are untrusted. Inputs: pure random bytes, random bytes
//! biased towards the protocol's tokens, valid streams, and mutations of valid streams (bit flips,
//! truncation, deleted, repeated and inserted ranges, splices, numbers set to huge values).
//!
//! Checked for every input: no panic; the result does not depend on how the stream is cut into
//! chunks (whole, byte by byte, random sizes: same passthrough bytes, same events, same final
//! client state); the number of events and the bytes they carry are bounded by the input; the
//! parser's buffer stays under its caps and never holds more than it was given; input without an
//! ESC byte comes out as passthrough unchanged; time is bounded. The octal decoder never grows its
//! input and inverts tmux's escaping.
//!
//! Replay and scale: `NEKOTERM_TMUX_MODEL_SEED=<case>`, `NEKOTERM_TMUX_MODEL_CASES=<n>`.

use crate::tmux_cc::testkit::{Rng, Trace, run_cases};
use crate::tmux_cc::*;
use std::time::{Duration, Instant};

const DEFAULT_CASES: u64 = 3000;
const TIME_LIMIT: Duration = Duration::from_secs(5);

const TOKENS: &[&[u8]] = &[
    b"%begin ",
    b"%end ",
    b"%error ",
    b"%output ",
    b"%extended-output ",
    b"%window-add ",
    b"%window-close ",
    b"%window-renamed ",
    b"%layout-change ",
    b"%session-changed ",
    b"%session-renamed ",
    b"%session-window-changed ",
    b"%subscription-changed ",
    b"%pause ",
    b"%continue ",
    b"%exit",
    b"%unlinked-window-close ",
    b"\x1bP1000p",
    b"\x1b\\",
    b"\x1b",
    b"\n",
    b"\r\n",
    b" : ",
    b" ",
    b"@1",
    b"$2",
    b"%3",
    b"1700000000 ",
    b" 1",
    b" 0",
    b"\\0",
    b"\\033",
    b"\\134",
    b"\\400",
    b"\\",
    b"b25d,80x24,0,0,0",
    b"80x24,0,0{40x24,0,0,1,39x24,41,0,2}",
    b"{",
    b"}",
    b"[",
    b"]",
    b"-",
    b"99999999999999999999",
];

fn random_bytes(rng: &mut Rng, len: usize) -> Vec<u8> {
    match rng.below(3) {
        0 => rng.bytes(len),
        1 => {
            let mut v = Vec::new();
            while v.len() < len {
                v.extend_from_slice(rng.pick(TOKENS));
            }
            v
        }
        _ => {
            let mut v = Vec::new();
            while v.len() < len {
                if rng.pct(60) {
                    v.extend_from_slice(rng.pick(TOKENS));
                } else {
                    let n = rng.below(6);
                    v.extend(rng.bytes(n));
                }
            }
            v
        }
    }
}

/// A valid session: control mode entered, replies, notifications, exit.
fn valid_stream(rng: &mut Rng) -> Vec<u8> {
    let mut v = Vec::new();
    if rng.pct(50) {
        v.extend_from_slice(b"login: banner\r\n");
    }
    v.extend_from_slice(DCS_START);
    let mut n = 1u64;
    for _ in 0..rng.range(3, 40) {
        let t = 1_700_000_000 + n;
        let line: String = match rng.below(16) {
            0 => format!("%begin {t} {n} {}\n%end {t} {n} {}\n", n % 2, n % 2),
            1 => {
                let r = format!(
                    "%begin {t} {n} 1\n@0 1 b25d,80x24,0,0,0 bash\nplain\n%end {t} {n} 1\n"
                );
                n += 1;
                r
            }
            2 => format!("%begin {t} {n} 1\nbad size\n%error {t} {n} 1\n"),
            3 => format!("%output %{} hello\\015\\012\\033[0m\n", rng.below(4)),
            4 => format!(
                "%extended-output %{} {} : x\\134y\n",
                rng.below(4),
                rng.below(900)
            ),
            5 => format!("%window-add @{}\n", rng.below(5)),
            6 => format!("%window-close @{}\n", rng.below(5)),
            7 => format!("%window-renamed @{} name {n}\n", rng.below(5)),
            8 => "%layout-change @1 b25d,80x24,0,0,0 b25d,80x24,0,0,0 *\n".to_string(),
            9 => format!("%session-changed ${} work\n", rng.below(3)),
            10 => format!("%pause %{}\n", rng.below(4)),
            11 => format!("%continue %{}\n", rng.below(4)),
            12 => "%subscription-changed x $0 - - - : a : b\n".to_string(),
            13 => format!("%unlinked-window-close @{}\n", rng.below(5)),
            14 => "%sessions-changed\n".to_string(),
            _ => "%future thing 1 2 3\n".to_string(),
        };
        n += 1;
        v.extend_from_slice(line.as_bytes());
    }
    if rng.pct(70) {
        v.extend_from_slice(b"%exit bye\n\x1b\\after");
    }
    v
}

fn mutate(rng: &mut Rng, base: &[u8], other: &[u8]) -> Vec<u8> {
    let mut v = base.to_vec();
    for _ in 0..1 + rng.below(4) {
        if v.is_empty() {
            v = random_bytes(rng, 16);
        }
        let n = v.len();
        match rng.below(9) {
            0 => {
                for _ in 0..1 + rng.below(8) {
                    let i = rng.below(n);
                    v[i] ^= 1 << rng.below(8);
                }
            }
            1 => v.truncate(rng.below(n)),
            2 => {
                let a = rng.below(n);
                let b = (a + 1 + rng.below(32)).min(n);
                v.drain(a..b);
            }
            3 => {
                let a = rng.below(n);
                let b = (a + 1 + rng.below(32)).min(n);
                let run = v[a..b].to_vec();
                let at = rng.below(n);
                for (k, byte) in run.into_iter().enumerate() {
                    v.insert((at + k).min(v.len()), byte);
                }
            }
            4 => {
                let at = rng.below(n + 1);
                let k = 1 + rng.below(16);
                let junk = random_bytes(rng, k);
                for (i, b) in junk.into_iter().enumerate() {
                    v.insert(at + i, b);
                }
            }
            5 => {
                if !other.is_empty() {
                    let a = rng.below(other.len());
                    let b = (a + 1 + rng.below(64)).min(other.len());
                    let at = rng.below(n + 1);
                    for (i, b) in other[a..b].iter().enumerate() {
                        v.insert(at + i, *b);
                    }
                }
            }
            6 => {
                // Replace a digit run with a huge number.
                if let Some(p) = v.iter().position(|b| b.is_ascii_digit()) {
                    let mut e = p;
                    while e < v.len() && v[e].is_ascii_digit() {
                        e += 1;
                    }
                    let huge: &[u8] = rng.pick(&[
                        &b"99999999999999999999"[..],
                        b"18446744073709551615",
                        b"4294967295",
                        b"-1",
                        b"0",
                    ]);
                    v.splice(p..e, huge.iter().copied());
                }
            }
            7 => {
                let at = rng.below(n + 1);
                v.insert(at, 0x1b);
            }
            _ => {
                let at = rng.below(n + 1);
                v.insert(at, b'\n');
            }
        }
    }
    v
}

fn make_input(rng: &mut Rng) -> Vec<u8> {
    match rng.below(10) {
        0..=2 => {
            let n = rng.below(600);
            random_bytes(rng, n)
        }
        3..=4 => valid_stream(rng),
        _ => {
            let a = valid_stream(rng);
            let b = valid_stream(rng);
            mutate(rng, &a, &b)
        }
    }
}

/// Everything one pass over `data` produced.
#[derive(Debug, PartialEq, Eq)]
struct Outcome {
    passthrough: Vec<u8>,
    events: Vec<TmuxEvent>,
    phase: TmuxPhase,
    state: TmuxState,
}

fn run_client(data: &[u8], cuts: &mut dyn FnMut(usize) -> usize) -> Outcome {
    let mut client = TmuxClient::new();
    let mut passthrough = Vec::new();
    let mut events = Vec::new();
    let mut at = 0;
    while at < data.len() {
        let n = cuts(data.len() - at).clamp(1, data.len() - at);
        let out = client.feed(&data[at..at + n]);
        at += n;
        passthrough.extend_from_slice(&out.passthrough);
        events.extend(out.events);
        let held = client.parser.buffered_bytes();
        assert!(
            held <= MAX_LINE_BYTES + MAX_COMMAND_RESPONSE_BYTES + MAX_COMMAND_RESPONSE_LINES,
            "parser holds {held} bytes"
        );
        assert!(
            held <= at * 4 + 1,
            "parser holds {held} bytes after {at} bytes in"
        );
        let st = client.state();
        assert!(st.windows.len() <= MAX_TMUX_WINDOWS);
        assert!(st.paused_panes.len() <= MAX_TMUX_PANES);
    }
    passthrough.extend(client.flush_passthrough());
    Outcome {
        passthrough,
        events,
        phase: client.phase(),
        state: client.state().clone(),
    }
}

fn payload_bytes(ev: &TmuxEvent) -> usize {
    match ev {
        TmuxEvent::Output { data, .. } | TmuxEvent::ExtendedOutput { data, .. } => data.len(),
        TmuxEvent::CommandResponse { lines, .. } => lines.iter().map(|l| l.len() + 1).sum(),
        TmuxEvent::WindowRenamed { name, .. }
        | TmuxEvent::UnlinkedWindowRenamed { name, .. }
        | TmuxEvent::SessionChanged { name, .. }
        | TmuxEvent::SessionRenamed { name, .. } => name.len(),
        TmuxEvent::LayoutChange {
            layout,
            visible_layout,
            flags,
            ..
        } => {
            layout.len()
                + visible_layout.as_ref().map_or(0, String::len)
                + flags.as_ref().map_or(0, String::len)
        }
        TmuxEvent::SubscriptionChanged { name, value, .. } => name.len() + value.len(),
        TmuxEvent::Exited { reason } => reason.as_ref().map_or(0, String::len),
        _ => 0,
    }
}

fn check_input(data: &[u8], rng: &mut Rng, trace: &Trace) {
    let started = Instant::now();
    let whole = run_client(data, &mut |rest| rest);
    let bytewise = run_client(data, &mut |_| 1);
    assert!(
        whole == bytewise,
        "byte-by-byte differs from whole feed\n whole: {:?}\n bytes: {:?}",
        (&whole.phase, &whole.events.len(), whole.passthrough.len()),
        (
            &bytewise.phase,
            &bytewise.events.len(),
            bytewise.passthrough.len()
        ),
    );
    for _ in 0..2 {
        let max = 1 + rng.below(40);
        let mut r = rng.clone();
        let rand = run_client(data, &mut |_| 1 + r.below(max));
        assert!(
            rand == whole,
            "random chunks (max {max}) differ from whole feed"
        );
    }
    // Bounds on what comes out.
    assert!(whole.passthrough.len() <= data.len(), "passthrough grew");
    assert!(
        whole.events.len() <= data.len() + 1,
        "more events than bytes"
    );
    let carried: usize = whole.events.iter().map(payload_bytes).sum();
    // Invalid UTF-8 becomes U+FFFD (three bytes for one).
    assert!(
        carried <= data.len() * 4 + 64,
        "events carry {carried} bytes for {} in",
        data.len()
    );
    if !data.contains(&0x1b) {
        assert!(
            whole.passthrough == data,
            "input without ESC is not passed through unchanged"
        );
        assert!(whole.events.is_empty());
    }
    assert!(
        started.elapsed() < TIME_LIMIT,
        "took {:?}",
        started.elapsed()
    );
    trace.note(format!(
        "{} bytes in, {} events, phase {:?}",
        data.len(),
        whole.events.len(),
        whole.phase
    ));
}

#[test]
fn any_byte_stream_is_chunk_invariant_bounded_and_panic_free() {
    run_cases(
        "any_byte_stream_is_chunk_invariant_bounded_and_panic_free",
        "tmux_cc::parser::tests::props",
        DEFAULT_CASES,
        0,
        |_case, rng, trace| {
            let data = make_input(rng);
            check_input(&data, rng, trace);
            false
        },
    );
}

/// A stream cut anywhere inside the DCS signature or the ST, in any state, behaves as the whole.
#[test]
fn every_two_way_split_of_a_session_gives_the_same_result() {
    let mut rng = Rng::new(7);
    for _ in 0..40 {
        let data = valid_stream(&mut rng);
        let whole = run_client(&data, &mut |rest| rest);
        for cut in 1..data.len() {
            let mut first = true;
            let two = run_client(&data, &mut |rest| {
                if first {
                    first = false;
                    cut
                } else {
                    rest
                }
            });
            assert!(two == whole, "cut at {cut} of {} differs", data.len());
        }
    }
}

fn line_stream(len: usize, eol: &[u8], tail: &[u8]) -> Vec<u8> {
    let mut v = DCS_START.to_vec();
    v.extend_from_slice(b"%output %1 ");
    v.resize(v.len() + len.saturating_sub(11), b'a');
    v.extend_from_slice(eol);
    v.extend_from_slice(tail);
    v
}

/// The line limit is exact and does not depend on chunking: a line of [`MAX_LINE_BYTES`] is read,
/// one byte more aborts control mode (also with a CR ahead of the LF, which counts).
#[test]
fn line_limit_edges_do_not_depend_on_chunking() {
    for (len, eol, aborts) in [
        (MAX_LINE_BYTES, &b"\n"[..], false),
        (MAX_LINE_BYTES, &b"\r\n"[..], true),
        (MAX_LINE_BYTES - 1, &b"\r\n"[..], false),
        (MAX_LINE_BYTES + 1, &b"\n"[..], true),
        (MAX_LINE_BYTES + 5000, &b"\n"[..], true),
    ] {
        let data = line_stream(len, eol, b"%window-add @1\n");
        let whole = run_client(&data, &mut |rest| rest);
        assert_eq!(
            whole.phase == TmuxPhase::Aborted,
            aborts,
            "line of {len} + {eol:?}"
        );
        let mut r = Rng::new(len as u64);
        let rand = run_client(&data, &mut |_| 1 + r.below(70_000));
        assert!(
            rand == whole,
            "line of {len} + {eol:?}: chunking changed the result"
        );
        let mut r = Rng::new(len as u64 + 1);
        let small = run_client(&data, &mut |_| 1 + r.below(3000));
        assert!(
            small == whole,
            "line of {len} + {eol:?}: small chunks changed the result"
        );
        if aborts {
            // Everything after the cut-off is passthrough; nothing else was reported.
            assert!(matches!(
                whole.events.last(),
                Some(TmuxEvent::ProtocolError(TmuxError::LineTooLong { .. }))
            ));
        } else {
            assert_eq!(whole.phase, TmuxPhase::Active);
            assert!(
                whole
                    .events
                    .contains(&TmuxEvent::WindowAdd(TmuxWindowId(1)))
            );
        }
    }
}

/// A block over the line cap aborts, however the bytes are cut; memory does not grow past it.
#[test]
fn response_over_the_line_cap_aborts_the_same_way_for_every_chunking() {
    let mut data = DCS_START.to_vec();
    data.extend_from_slice(b"%begin 1 1 1\n");
    for _ in 0..MAX_COMMAND_RESPONSE_LINES + 10 {
        data.extend_from_slice(b"x\n");
    }
    data.extend_from_slice(b"%end 1 1 1\n%window-add @3\n");
    let whole = run_client(&data, &mut |rest| rest);
    assert_eq!(whole.phase, TmuxPhase::Aborted);
    assert!(
        whole
            .events
            .contains(&TmuxEvent::ProtocolError(TmuxError::ResponseTooLong {
                limit: MAX_COMMAND_RESPONSE_LINES
            }))
    );
    let mut r = Rng::new(3);
    let rand = run_client(&data, &mut |_| 1 + r.below(5000));
    assert!(rand == whole);
    let bytes = run_client(&data, &mut |_| 1);
    assert!(bytes == whole);
}

#[test]
fn octal_decoder_never_grows_and_inverts_tmux_escaping() {
    run_cases(
        "octal_decoder_never_grows_and_inverts_tmux_escaping",
        "tmux_cc::parser::tests::props",
        DEFAULT_CASES,
        0,
        |_case, rng, _trace| {
            let n = rng.below(400);
            let raw = random_bytes(rng, n);
            let out = unescape_octal(&raw);
            assert!(out.len() <= raw.len(), "decoder grew its input");
            if !raw.contains(&b'\\') {
                assert_eq!(out, raw);
            }
            // tmux's escaping: bytes below 0x20 and the backslash as three octal digits.
            let data = rng.bytes(n);
            let mut esc = Vec::new();
            for &b in &data {
                if b < 0x20 || b == b'\\' {
                    esc.extend_from_slice(format!("\\{b:03o}").as_bytes());
                } else {
                    esc.push(b);
                }
            }
            assert_eq!(unescape_octal(&esc), data, "tmux-style escaping");
            // Every byte escaped is valid too.
            let all: Vec<u8> = data
                .iter()
                .flat_map(|b| format!("\\{b:03o}").into_bytes())
                .collect();
            assert_eq!(unescape_octal(&all), data, "all bytes escaped");
            // And a whole `%output` line carries them through the parser.
            let mut line = DCS_START.to_vec();
            line.extend_from_slice(b"%output %7 ");
            line.extend_from_slice(&esc);
            line.push(b'\n');
            let out = Parser::new().feed(&line);
            assert_eq!(
                out.events,
                vec![
                    TmuxEvent::Entered,
                    TmuxEvent::Output {
                        pane: TmuxPaneId(7),
                        data,
                    }
                ]
            );
            false
        },
    );
}

/// A full table: 64 windows of 128 panes each (a flat split), then (when `paused`) pane 1000 paused.
fn full_table(paused: bool) -> Vec<u8> {
    let mut data = DCS_START.to_vec();
    for w in 0..MAX_TMUX_WINDOWS {
        let mut body = String::from("500x500,0,0{");
        for p in 0..MAX_TMUX_PANES {
            if p > 0 {
                body.push(',');
            }
            body.push_str(&format!("1x1,0,0,{}", w * 1000 + p));
        }
        body.push('}');
        data.extend_from_slice(format!("%layout-change @{w} {body}\n").as_bytes());
    }
    if paused {
        data.extend_from_slice(b"%pause %1000\n");
    }
    data
}

/// Seconds per flood byte: the setup is fed first and left out of the time; the flood goes in
/// 64 KiB chunks. The best of three runs, so a busy machine does not decide the result.
fn flood_cost(name: &str, setup: &[u8], line: impl Fn(u64) -> String, lines: u64) -> f64 {
    let mut flood = Vec::new();
    for i in 0..lines {
        flood.extend_from_slice(line(i).as_bytes());
    }
    let mut best = f64::MAX;
    for _ in 0..3 {
        let mut client = TmuxClient::new();
        let _ = client.feed(setup);
        let started = Instant::now();
        let mut events = 0;
        for chunk in flood.chunks(64 * 1024) {
            events += client.feed(chunk).events.len();
        }
        let secs = started.elapsed().as_secs_f64();
        assert!(events > 0, "{name}: the flood produced nothing");
        best = best.min(secs);
    }
    let per_byte = best / flood.len() as f64;
    eprintln!(
        "{name}: {} bytes of flood in {best:.4}s ({:.1} MB/s)",
        flood.len(),
        1e-6 / per_byte
    );
    per_byte
}

/// A hostile server cannot make the client spend time out of proportion to the bytes it sends:
/// tiny `%layout-change` lines against a full window table and a paused pane. Before the fix every
/// one of them walked all 8192 panes (about 100 times slower than with no paused pane); now only a
/// layout that drops a paused pane does. The comparison is against the same flood without a paused
/// pane, measured in the same process, so the machine's speed cancels out.
#[test]
fn small_layout_changes_against_a_full_window_table_cost_time_in_proportion_to_their_size() {
    let small = |i: u64| format!("%layout-change @0 80x24,0,0,{}\n", 7000 + i % 3);
    let base = flood_cost(
        "small layout changes, nothing paused",
        &full_table(false),
        small,
        100_000,
    );
    let paused = flood_cost(
        "small layout changes, one pane paused",
        &full_table(true),
        small,
        100_000,
    );
    let ratio = paused / base;
    eprintln!("paused / baseline = {ratio:.1}");
    assert!(
        ratio < 20.0,
        "a paused pane makes layout changes {ratio:.1} times slower"
    );

    // The pane that leaves is the paused one each time (it is paused again by the next line): the
    // walk over the other windows is needed, once per two lines. It is allowed to cost more than
    // the baseline, but not without bound.
    let drop = flood_cost(
        "pause and drop",
        &full_table(true),
        |i| {
            let (old, new) = (7000 + i % 2, 7000 + (i + 1) % 2);
            format!("%pause %{old}\n%layout-change @0 80x24,0,0,{new}\n")
        },
        10_000,
    );
    let ratio = drop / base;
    eprintln!("pause and drop / baseline = {ratio:.1}");
    assert!(
        ratio < 60.0,
        "pause and drop is {ratio:.1} times the baseline"
    );
}
