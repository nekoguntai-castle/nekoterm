//! The shell-integration and graphics parsers fed arbitrary bytes directly: the OSC 7 / 9;9 /
//! 133 / 9 / 777 / 99 scanner, the cwd parsers, and the Kitty, iTerm2 and Sixel decoders. Checked:
//! no panic, no hang, bounded memory.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nekoterm_core::shell_integration::cwd::{parse_osc7, parse_osc9_9};
use nekoterm_core::shell_integration::osc::OscScanner;
use nekoterm_core::shell_integration::osc_notify::{Osc99State, parse_osc9, parse_osc777_notify};
use nekoterm_core::terminal::graphics::{decode_sixel, parse_iterm2, parse_kitty, parse_sixel};

fuzz_target!(|data: &[u8]| {
    let mut sc = OscScanner::new("fuzzhost");
    let mut off = 0;
    while off < data.len() {
        let (used, _) = sc.scan(&data[off..]);
        assert!(used > 0, "OscScanner made no progress");
        off += used;
    }
    for host in ["fuzzhost", "other", ""] {
        if let Some(wd) = parse_osc7(data, host) {
            let _ = wd.display(Some("/home/u"), false);
            let _ = wd.leaf(Some("/home/u"), true);
        }
    }
    if let Some(wd) = parse_osc9_9(data) {
        let _ = wd.display(None, true);
    }
    let _ = parse_osc9(data);
    let _ = parse_osc777_notify(data);
    let mut st = Osc99State::default();
    for part in data.split(|&b| b == 0xff) {
        let _ = st.feed(part);
    }
    let _ = parse_kitty(data);
    let _ = parse_iterm2(data);
    let (params, body) = data.split_at(
        data.len()
            .min(data.first().map_or(0, |b| usize::from(*b % 16))),
    );
    if let Some(s) = parse_sixel(params, body) {
        let _ = decode_sixel(&s);
    }
});
