//! The tmux layout parser fed arbitrary text. Checked: no panic; an accepted layout respects the
//! limits (pane count, unique pane ids, no zero extent) and its split ratios are finite and sum
//! to one.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nekoterm_core::tmux_cc::{MAX_TMUX_PANES, TmuxLayoutNode, parse_layout};

fn walk(node: &TmuxLayoutNode) {
    assert!(node.width() > 0 && node.height() > 0);
    if let TmuxLayoutNode::Split { children, .. } = node {
        assert!(!children.is_empty());
        let ratios = node.split_ratios().unwrap_or_default();
        assert_eq!(ratios.len(), children.len());
        assert!(ratios.iter().all(|r| r.is_finite() && (0.0..=1.0).contains(r)));
        let sum: f32 = ratios.iter().sum();
        assert!((sum - 1.0).abs() < 1e-3);
        children.iter().for_each(walk);
    }
}

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    if let Ok(layout) = parse_layout(&text) {
        let mut ids = layout.pane_ids();
        assert!(!ids.is_empty() && ids.len() <= MAX_TMUX_PANES);
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), layout.pane_count());
        walk(&layout.root);
    }
});
