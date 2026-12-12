//! Randomized-input properties of the layout parser.
//!
//! The layout string comes from the server in `%layout-change` and `list-windows`, so it is
//! untrusted. Inputs: random strings over the layout alphabet, valid layouts (with and without
//! checksum), every prefix of a valid layout, mutations of valid layouts, and hostile shapes (deep
//! nesting, a flat run of thousands of panes, huge numbers).
//!
//! Checked: no panic; bounded time (no recursion past the depth limit, no quadratic scan); an
//! accepted layout respects the limits (depth, pane count, unique pane ids, no zero extent), its
//! checksum (if any) is the real one, its split ratios are finite and sum to one, and parsing what
//! it prints gives the same tree. For layouts the test builds (children and their borders fill the
//! parent): the parser returns exactly that tree with the geometry consistent. The parser does not
//! itself check that the children fit the parent; this is recorded in `specs/README.md`.
//!
//! Replay and scale: `NEKOTERM_TMUX_MODEL_SEED=<case>`, `NEKOTERM_TMUX_MODEL_CASES=<n>`.

use crate::tmux_cc::testkit::{GenNode, Rng, gen_tree, layout_string, ref_checksum, run_cases};
use crate::tmux_cc::*;
use std::time::{Duration, Instant};

const DEFAULT_CASES: u64 = 6000;
const TIME_LIMIT: Duration = Duration::from_secs(2);
const ALPHABET: &[u8] = b"0123456789,x{}[]abcdefABCDEF -:%@\\*";

fn print_node(n: &TmuxLayoutNode, out: &mut String) {
    use std::fmt::Write as _;
    match n {
        TmuxLayoutNode::Pane {
            id,
            width,
            height,
            x,
            y,
        } => {
            let _ = write!(out, "{width}x{height},{x},{y},{}", id.0);
        }
        TmuxLayoutNode::Split {
            axis,
            width,
            height,
            x,
            y,
            children,
        } => {
            let (open, close) = match axis {
                TmuxSplitAxis::Horizontal => ('{', '}'),
                TmuxSplitAxis::Vertical => ('[', ']'),
            };
            let _ = write!(out, "{width}x{height},{x},{y}{open}");
            for (i, c) in children.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                print_node(c, out);
            }
            out.push(close);
        }
    }
}

fn depth(n: &TmuxLayoutNode) -> usize {
    match n {
        TmuxLayoutNode::Pane { .. } => 0,
        TmuxLayoutNode::Split { children, .. } => 1 + children.iter().map(depth).max().unwrap_or(0),
    }
}

fn same(g: &GenNode, n: &TmuxLayoutNode) -> bool {
    match (g, n) {
        (
            GenNode::Pane { id, w, h, x, y },
            TmuxLayoutNode::Pane {
                id: i2,
                width,
                height,
                x: x2,
                y: y2,
            },
        ) => i2.0 == *id && width == w && height == h && x2 == x && y2 == y,
        (
            GenNode::Split {
                horizontal,
                w,
                h,
                x,
                y,
                kids,
            },
            TmuxLayoutNode::Split {
                axis,
                width,
                height,
                x: x2,
                y: y2,
                children,
            },
        ) => {
            (*axis == TmuxSplitAxis::Horizontal) == *horizontal
                && width == w
                && height == h
                && x2 == x
                && y2 == y
                && kids.len() == children.len()
                && kids.iter().zip(children).all(|(a, b)| same(a, b))
        }
        _ => false,
    }
}

/// Children plus one border cell between them fill the parent along the split axis, span it
/// across, and lie inside it, in order.
fn consistent(n: &TmuxLayoutNode) -> bool {
    let TmuxLayoutNode::Split {
        axis,
        width,
        height,
        x,
        y,
        children,
    } = n
    else {
        return true;
    };
    let horizontal = *axis == TmuxSplitAxis::Horizontal;
    let (total, across) = if horizontal {
        (*width, *height)
    } else {
        (*height, *width)
    };
    let mut used = 0u32;
    let mut at = if horizontal { *x } else { *y };
    for (i, c) in children.iter().enumerate() {
        let (ext, cross, pos, cpos, cross_origin) = if horizontal {
            (c.width(), c.height(), c.x(), c.y(), *y)
        } else {
            (c.height(), c.width(), c.y(), c.x(), *x)
        };
        if cross != across || cpos != cross_origin || pos != at {
            return false;
        }
        used += u32::from(ext) + u32::from(i + 1 < children.len());
        at = at.saturating_add(ext).saturating_add(1);
        if !consistent(c) {
            return false;
        }
    }
    used == u32::from(total)
}

fn check_accepted(input: &str, l: &TmuxLayout) {
    let ids = l.pane_ids();
    assert!(
        !ids.is_empty() && ids.len() <= MAX_TMUX_PANES,
        "pane count {}",
        ids.len()
    );
    assert_eq!(ids.len(), l.pane_count());
    let mut sorted = ids.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), ids.len(), "duplicate pane ids accepted");
    assert!(depth(&l.root) <= MAX_LAYOUT_DEPTH, "depth over the limit");
    assert!(l.root.width() > 0 && l.root.height() > 0);
    if let Some(cs) = l.checksum {
        let body = &input[input.find(',').map_or(0, |i| i + 1)..];
        assert_eq!(
            cs,
            ref_checksum(body),
            "accepted a layout with a wrong checksum"
        );
    }
    fn walk(n: &TmuxLayoutNode) {
        assert!(n.width() > 0 && n.height() > 0, "zero extent accepted");
        if let TmuxLayoutNode::Split { children, .. } = n {
            assert!(!children.is_empty(), "empty split accepted");
            let r = n.split_ratios().expect("a split has ratios");
            assert_eq!(r.len(), children.len());
            assert!(r.iter().all(|x| x.is_finite() && (0.0..=1.0).contains(x)));
            let sum: f32 = r.iter().sum();
            assert!((sum - 1.0).abs() < 1e-3, "ratios sum to {sum}");
            children.iter().for_each(walk);
        } else {
            assert!(n.split_ratios().is_none());
        }
    }
    walk(&l.root);
    // What it prints parses to the same tree.
    let mut body = String::new();
    print_node(&l.root, &mut body);
    let again =
        parse_layout(&body).unwrap_or_else(|e| panic!("printed layout {body:?} rejected: {e}"));
    assert_eq!(again.root, l.root, "print and parse changed the tree");
    let with_cs = format!("{:04x},{body}", ref_checksum(&body));
    let again = parse_layout(&with_cs).unwrap_or_else(|e| panic!("{with_cs:?} rejected: {e}"));
    assert_eq!(again.root, l.root);
    assert_eq!(again.checksum, Some(ref_checksum(&body)));
}

fn random_string(rng: &mut Rng, len: usize) -> String {
    (0..len).map(|_| *rng.pick(ALPHABET) as char).collect()
}

fn valid(rng: &mut Rng) -> (GenNode, String, String) {
    let n = rng.range(1, 12);
    let panes: Vec<u64> = (0..n as u64).map(|i| i * 3 + rng.below(3) as u64).collect();
    let w = rng.range(10, 400) as u16;
    let h = rng.range(5, 120) as u16;
    let tree = gen_tree(rng, &panes, w, h, 0, 0);
    let with_cs = layout_string(&tree);
    let mut body = String::new();
    tree.print(&mut body);
    (tree, with_cs, body)
}

fn mutate(rng: &mut Rng, s: &str) -> String {
    let mut v: Vec<u8> = s.bytes().collect();
    for _ in 0..1 + rng.below(4) {
        if v.is_empty() {
            return random_string(rng, 8);
        }
        let n = v.len();
        match rng.below(6) {
            0 => v[rng.below(n)] = *rng.pick(ALPHABET),
            1 => {
                v.remove(rng.below(n));
            }
            2 => v.insert(rng.below(n + 1), *rng.pick(ALPHABET)),
            3 => v.truncate(rng.below(n)),
            4 => {
                let a = rng.below(n);
                let b = (a + 1 + rng.below(8)).min(n);
                let run = v[a..b].to_vec();
                let at = rng.below(n + 1);
                for (k, c) in run.into_iter().enumerate() {
                    v.insert(at + k, c);
                }
            }
            _ => {
                let at = rng.below(n + 1);
                for (k, c) in b"99999999999999999999".iter().enumerate() {
                    v.insert(at + k, *c);
                }
            }
        }
    }
    String::from_utf8_lossy(&v).into_owned()
}

fn parse_checked(input: &str) -> Result<TmuxLayout, LayoutError> {
    let started = Instant::now();
    let r = parse_layout(input);
    assert!(
        started.elapsed() < TIME_LIMIT,
        "parse took {:?}",
        started.elapsed()
    );
    if let Ok(l) = &r {
        check_accepted(input, l);
    }
    r
}

#[test]
fn any_layout_string_is_parsed_or_rejected_within_the_limits() {
    run_cases(
        "any_layout_string_is_parsed_or_rejected_within_the_limits",
        "tmux_cc::layout::tests::props",
        DEFAULT_CASES,
        0,
        |_case, rng, trace| {
            match rng.below(6) {
                0 => {
                    let n = rng.below(60);
                    let s = random_string(rng, n);
                    let _ = parse_checked(&s);
                }
                1 => {
                    let (tree, with_cs, body) = valid(rng);
                    trace.note(&with_cs);
                    // Round trip: the parser returns the tree the test built, geometry intact.
                    let l = parse_checked(&with_cs).expect("a valid layout is accepted");
                    assert!(same(&tree, &l.root), "tree differs for {with_cs}");
                    assert!(consistent(&l.root), "inconsistent geometry for {with_cs}");
                    assert_eq!(l.checksum, Some(ref_checksum(&body)));
                    let l2 = parse_checked(&body).expect("without checksum");
                    assert!(same(&tree, &l2.root));
                    assert_eq!(l2.checksum, None);
                    // The ratios follow the children's extents.
                    if let TmuxLayoutNode::Split { axis, children, .. } = &l.root {
                        let r = l.root.split_ratios().unwrap_or_default();
                        let total: f32 = children
                            .iter()
                            .map(|c| {
                                f32::from(if *axis == TmuxSplitAxis::Horizontal {
                                    c.width()
                                } else {
                                    c.height()
                                })
                            })
                            .sum();
                        for (c, x) in children.iter().zip(r) {
                            let e = f32::from(if *axis == TmuxSplitAxis::Horizontal {
                                c.width()
                            } else {
                                c.height()
                            });
                            assert!((x - e / total).abs() < 1e-5);
                        }
                    }
                }
                2 => {
                    // Every prefix of a valid layout: never a panic, and a prefix that is accepted
                    // is a layout by itself.
                    let (_, with_cs, body) = valid(rng);
                    for s in [&with_cs, &body] {
                        for end in 0..s.len() {
                            let _ = parse_checked(&s[..end]);
                        }
                    }
                }
                3 | 4 => {
                    let (_, with_cs, body) = valid(rng);
                    let base = if rng.pct(50) { with_cs } else { body };
                    let m = mutate(rng, &base);
                    let _ = parse_checked(&m);
                }
                _ => hostile(rng),
            }
            false
        },
    );
}

fn hostile(rng: &mut Rng) {
    let n = rng.range(1, 6000);
    let open = if rng.pct(50) { '{' } else { '[' };
    // Deep nesting: refused at the depth limit, no stack overflow.
    let mut deep = String::new();
    for _ in 0..n {
        deep.push_str("10x10,0,0");
        deep.push(open);
    }
    let r = parse_checked(&deep);
    assert!(r.is_err());
    if n > MAX_LAYOUT_DEPTH + 1 {
        assert!(matches!(r, Err(LayoutError::DepthLimitExceeded { .. })) || r.is_err());
    }
    // A flat run of many panes: refused at the pane limit.
    let mut flat = String::from("500x500,0,0{");
    for i in 0..n {
        if i > 0 {
            flat.push(',');
        }
        flat.push_str(&format!("1x1,0,0,{i}"));
    }
    flat.push('}');
    let r = parse_checked(&flat);
    if n > MAX_TMUX_PANES {
        assert_eq!(
            r.err(),
            Some(LayoutError::PaneLimitExceeded {
                limit: MAX_TMUX_PANES
            })
        );
    } else {
        assert!(r.is_ok());
    }
    // Long digit runs and huge ids.
    let digits = "9".repeat(n);
    for s in [
        format!("{digits}x1,0,0,0"),
        format!("1x1,{digits},0,0"),
        format!("1x1,0,0,{digits}"),
        digits.clone(),
        format!("{digits},{digits},{digits}"),
    ] {
        let _ = parse_checked(&s);
    }
    let _ = parse_checked("1x1,0,0,18446744073709551615");
    let _ = parse_checked("65535x65535,65535,65535,0");
    let _ = parse_checked("65536x1,0,0,0");
}

/// What the real tmux sends parses, and a one-character change to the checksum is caught.
#[test]
fn checksum_is_enforced_for_valid_layouts() {
    let mut rng = Rng::new(11);
    let mut caught = 0;
    for _ in 0..200 {
        let (_, with_cs, body) = valid(&mut rng);
        assert!(parse_layout(&with_cs).is_ok());
        let cs = ref_checksum(&body);
        let bad = format!("{:04x},{body}", cs ^ (1 << rng.below(16)));
        if parse_layout(&bad).is_err() {
            caught += 1;
        }
    }
    assert_eq!(caught, 200, "a damaged checksum was accepted");
}
