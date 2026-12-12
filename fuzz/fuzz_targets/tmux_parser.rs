//! The tmux control-mode client fed arbitrary bytes. The first input byte picks how the rest is
//! cut into chunks. Checked: no panic; the result (passthrough bytes, events, phase, tracked
//! state) is the same whole and cut; the parser's output is bounded by its input; the octal
//! decoder never grows its input.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nekoterm_core::tmux_cc::{
    FeedOutput, MAX_TMUX_PANES, MAX_TMUX_WINDOWS, TmuxClient, TmuxPhase, TmuxState, unescape_octal,
};

fn run(data: &[u8], chunk: usize) -> (FeedOutput, TmuxPhase, TmuxState) {
    let mut client = TmuxClient::new();
    let mut all = FeedOutput::default();
    for part in data.chunks(chunk.max(1)) {
        let out = client.feed(part);
        all.passthrough.extend_from_slice(&out.passthrough);
        all.events.extend(out.events);
        assert!(client.state().windows.len() <= MAX_TMUX_WINDOWS);
        assert!(client.state().paused_panes.len() <= MAX_TMUX_PANES);
    }
    all.passthrough.extend(client.flush_passthrough());
    (all, client.phase(), client.state().clone())
}

fuzz_target!(|data: &[u8]| {
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    let chunk = match mode % 4 {
        0 => 1,
        1 => 1 + usize::from(mode >> 2) % 16,
        2 => 1 + usize::from(mode >> 2) * 7,
        _ => rest.len().max(1),
    };
    let whole = run(rest, rest.len().max(1));
    let cut = run(rest, chunk);
    assert!(whole == cut, "chunking changed the result");
    assert!(whole.0.passthrough.len() <= rest.len());
    assert!(whole.0.events.len() <= rest.len() + 1);
    assert!(unescape_octal(rest).len() <= rest.len());
});
