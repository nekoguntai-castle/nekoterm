//! Pure-Rust parser for tmux window layout strings (`checksum,WxH,X,Y{...[...]}`).
//!
//! Enforces strict recursion depth ([`MAX_LAYOUT_DEPTH`]) and pane count ([`MAX_TMUX_PANES`])
//! limits so hostile or corrupted layout strings can never trigger stack overflows, integer
//! overflows, or unbounded allocations.

use std::collections::BTreeSet;
use std::fmt;

use super::{MAX_LAYOUT_DEPTH, MAX_TMUX_PANES, TmuxPaneId};

/// Split direction of a tmux layout container or `split-window` command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TmuxSplitAxis {
    /// Left-to-right split (`{...}` in tmux layout strings, `split-window -h`).
    Horizontal,
    /// Top-to-bottom split (`[...]` in tmux layout strings, `split-window -v`).
    Vertical,
}

/// Errors produced while parsing a tmux layout string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayoutError {
    /// Input layout string is empty.
    Empty,
    /// Checksum prefix is malformed or does not match the computed layout checksum.
    InvalidChecksum {
        expected: Option<u16>,
        actual: Option<u16>,
    },
    /// Width or height is zero, non-numeric, or overflows `u16`.
    InvalidDimensions,
    /// X or Y coordinate is non-numeric or overflows `u16`.
    InvalidCoordinates,
    /// Pane ID is missing, non-numeric, or overflows `u64`.
    InvalidPaneId,
    /// The same pane ID appeared more than once in a single layout string.
    DuplicatePaneId(TmuxPaneId),
    /// Nesting depth exceeded [`MAX_LAYOUT_DEPTH`].
    DepthLimitExceeded { limit: usize },
    /// Total leaf pane count exceeded [`MAX_TMUX_PANES`].
    PaneLimitExceeded { limit: usize },
    /// Split container (`{}` or `[]`) had no children.
    EmptyContainer,
    /// Split container was not closed before end of input.
    UnclosedContainer,
    /// Unexpected character or premature end of input at byte offset `pos`.
    UnexpectedToken { pos: usize },
    /// Trailing bytes remained after a complete root layout node.
    TrailingData { pos: usize },
}

impl fmt::Display for LayoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LayoutError::Empty => write!(f, "empty tmux layout string"),
            LayoutError::InvalidChecksum {
                expected: Some(exp),
                actual: Some(act),
            } => write!(
                f,
                "tmux layout checksum mismatch (expected {exp:04x}, computed {act:04x})"
            ),
            LayoutError::InvalidChecksum { .. } => write!(f, "malformed tmux layout checksum"),
            LayoutError::InvalidDimensions => write!(f, "invalid tmux layout dimensions"),
            LayoutError::InvalidCoordinates => write!(f, "invalid tmux layout coordinates"),
            LayoutError::InvalidPaneId => write!(f, "invalid tmux layout pane id"),
            LayoutError::DuplicatePaneId(id) => {
                write!(f, "duplicate pane id {id} in tmux layout")
            }
            LayoutError::DepthLimitExceeded { limit } => {
                write!(f, "tmux layout nesting depth exceeds limit ({limit})")
            }
            LayoutError::PaneLimitExceeded { limit } => {
                write!(f, "tmux layout pane count exceeds limit ({limit})")
            }
            LayoutError::EmptyContainer => write!(f, "empty tmux layout split container"),
            LayoutError::UnclosedContainer => write!(f, "unclosed tmux layout split container"),
            LayoutError::UnexpectedToken { pos } => {
                write!(f, "unexpected token in tmux layout at byte {pos}")
            }
            LayoutError::TrailingData { pos } => {
                write!(f, "trailing data in tmux layout at byte {pos}")
            }
        }
    }
}

impl std::error::Error for LayoutError {}

/// A parsed tmux window layout, including its optional verified 16-bit checksum.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TmuxLayout {
    pub checksum: Option<u16>,
    pub root: TmuxLayoutNode,
}

impl TmuxLayout {
    /// Returns all leaf pane IDs in depth-first traversal order.
    pub fn pane_ids(&self) -> Vec<TmuxPaneId> {
        self.root.pane_ids()
    }

    /// Returns the total number of leaf panes in this layout.
    pub fn pane_count(&self) -> usize {
        self.root.pane_count()
    }
}

/// A node in a parsed tmux window layout tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TmuxLayoutNode {
    /// A single terminal pane leaf.
    Pane {
        id: TmuxPaneId,
        width: u16,
        height: u16,
        x: u16,
        y: u16,
    },
    /// A horizontal (`{...}`) or vertical (`[...]`) split container.
    Split {
        axis: TmuxSplitAxis,
        width: u16,
        height: u16,
        x: u16,
        y: u16,
        children: Vec<TmuxLayoutNode>,
    },
}

impl TmuxLayoutNode {
    /// Width of this node in terminal columns.
    pub fn width(&self) -> u16 {
        match *self {
            TmuxLayoutNode::Pane { width, .. } | TmuxLayoutNode::Split { width, .. } => width,
        }
    }

    /// Height of this node in terminal rows.
    pub fn height(&self) -> u16 {
        match *self {
            TmuxLayoutNode::Pane { height, .. } | TmuxLayoutNode::Split { height, .. } => height,
        }
    }

    /// Leftmost column offset of this node within the tmux window.
    pub fn x(&self) -> u16 {
        match *self {
            TmuxLayoutNode::Pane { x, .. } | TmuxLayoutNode::Split { x, .. } => x,
        }
    }

    /// Topmost row offset of this node within the tmux window.
    pub fn y(&self) -> u16 {
        match *self {
            TmuxLayoutNode::Pane { y, .. } | TmuxLayoutNode::Split { y, .. } => y,
        }
    }

    /// Returns all leaf pane IDs in depth-first left-to-right / top-to-bottom order.
    pub fn pane_ids(&self) -> Vec<TmuxPaneId> {
        let mut out = Vec::new();
        self.collect_pane_ids(&mut out);
        out
    }

    fn collect_pane_ids(&self, out: &mut Vec<TmuxPaneId>) {
        match self {
            TmuxLayoutNode::Pane { id, .. } => out.push(*id),
            TmuxLayoutNode::Split { children, .. } => {
                for child in children {
                    child.collect_pane_ids(out);
                }
            }
        }
    }

    /// Returns the total number of leaf panes under this node.
    pub fn pane_count(&self) -> usize {
        match self {
            TmuxLayoutNode::Pane { .. } => 1,
            TmuxLayoutNode::Split { children, .. } => {
                children.iter().map(TmuxLayoutNode::pane_count).sum()
            }
        }
    }

    /// Computes normalized split ratios (summing to `1.0`) for a [`TmuxLayoutNode::Split`].
    ///
    /// Returns `None` for a leaf [`TmuxLayoutNode::Pane`]. Ratios are computed from the sum of
    /// child extents along the split axis so tmux's 1-cell border separators between children do
    /// not leave the ratios summing to less than `1.0`.
    pub fn split_ratios(&self) -> Option<Vec<f32>> {
        let TmuxLayoutNode::Split { axis, children, .. } = self else {
            return None;
        };
        if children.is_empty() {
            return Some(Vec::new());
        }
        let extents: Vec<f32> = children
            .iter()
            .map(|c| match axis {
                TmuxSplitAxis::Horizontal => f32::from(c.width()),
                TmuxSplitAxis::Vertical => f32::from(c.height()),
            })
            .collect();
        let total: f32 = extents.iter().copied().sum();
        if total <= 0.0 {
            let eq = 1.0 / (children.len() as f32);
            return Some(vec![eq; children.len()]);
        }
        Some(extents.into_iter().map(|e| e / total).collect())
    }
}

/// Computes the standard tmux 16-bit layout checksum (`layout-custom.c: layout_checksum`).
///
/// For each byte of `layout_body` (the layout string *without* the `xxxx,` checksum prefix),
/// rotates the 16-bit accumulator right by 1 bit and wraps-adds the byte value.
pub fn tmux_layout_checksum(layout_body: &str) -> u16 {
    let mut csum: u16 = 0;
    for b in layout_body.bytes() {
        csum = csum.rotate_right(1).wrapping_add(u16::from(b));
    }
    csum
}

/// Parses a tmux layout string with an optional leading 4-hex-digit checksum (`xxxx,WxH,...`).
///
/// If a checksum prefix is present, it is verified against [`tmux_layout_checksum`].
pub fn parse_layout(input: &str) -> Result<TmuxLayout, LayoutError> {
    if input.is_empty() {
        return Err(LayoutError::Empty);
    }

    let (checksum, body, base_offset) = match input.find(',') {
        Some(comma_idx) => {
            let head = &input[..comma_idx];
            if head.contains('x') {
                // No checksum prefix; starts directly with `<width>x<height>`.
                (None, input, 0)
            } else {
                let expected = parse_hex_u16_4(head).ok_or(LayoutError::InvalidChecksum {
                    expected: None,
                    actual: None,
                })?;
                let body = &input[comma_idx + 1..];
                if body.is_empty() {
                    return Err(LayoutError::Empty);
                }
                let actual = tmux_layout_checksum(body);
                if actual != expected {
                    return Err(LayoutError::InvalidChecksum {
                        expected: Some(expected),
                        actual: Some(actual),
                    });
                }
                (Some(expected), body, comma_idx + 1)
            }
        }
        None => {
            return Err(LayoutError::UnexpectedToken { pos: input.len() });
        }
    };

    let mut parser = LayoutParser {
        bytes: body.as_bytes(),
        pos: 0,
        base_offset,
        pane_count: 0,
        seen_panes: BTreeSet::new(),
    };
    let root = parser.parse_node(0)?;
    if parser.pos < parser.bytes.len() {
        return Err(LayoutError::TrailingData {
            pos: parser.abs_pos(),
        });
    }
    Ok(TmuxLayout { checksum, root })
}

fn parse_hex_u16_4(s: &str) -> Option<u16> {
    let bytes = s.as_bytes();
    if bytes.len() != 4 {
        return None;
    }
    let mut val: u16 = 0;
    for &b in bytes {
        let nibble = match b {
            b'0'..=b'9' => b - b'0',
            b'a'..=b'f' => b - b'a' + 10,
            b'A'..=b'F' => b - b'A' + 10,
            _ => return None,
        };
        val = (val << 4) | u16::from(nibble);
    }
    Some(val)
}

struct LayoutParser<'a> {
    bytes: &'a [u8],
    pos: usize,
    base_offset: usize,
    pane_count: usize,
    seen_panes: BTreeSet<TmuxPaneId>,
}

impl<'a> LayoutParser<'a> {
    fn abs_pos(&self) -> usize {
        self.base_offset + self.pos
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn consume_byte(&mut self, expected: u8) -> Result<(), LayoutError> {
        match self.peek() {
            Some(b) if b == expected => {
                self.pos += 1;
                Ok(())
            }
            _ => Err(LayoutError::UnexpectedToken {
                pos: self.abs_pos(),
            }),
        }
    }

    fn parse_u16(&mut self, err: LayoutError) -> Result<u16, LayoutError> {
        let start = self.pos;
        let mut acc: u16 = 0;
        while let Some(b) = self.peek() {
            if !b.is_ascii_digit() {
                break;
            }
            self.pos += 1;
            acc = acc
                .checked_mul(10)
                .and_then(|v| v.checked_add(u16::from(b - b'0')))
                .ok_or_else(|| err.clone())?;
        }
        if self.pos == start {
            return Err(err);
        }
        Ok(acc)
    }

    fn parse_u64(&mut self, err: LayoutError) -> Result<u64, LayoutError> {
        let start = self.pos;
        let mut acc: u64 = 0;
        while let Some(b) = self.peek() {
            if !b.is_ascii_digit() {
                break;
            }
            self.pos += 1;
            acc = acc
                .checked_mul(10)
                .and_then(|v| v.checked_add(u64::from(b - b'0')))
                .ok_or_else(|| err.clone())?;
        }
        if self.pos == start {
            return Err(err);
        }
        Ok(acc)
    }

    fn parse_node(&mut self, depth: usize) -> Result<TmuxLayoutNode, LayoutError> {
        let width = self.parse_u16(LayoutError::InvalidDimensions)?;
        self.consume_byte(b'x')?;
        let height = self.parse_u16(LayoutError::InvalidDimensions)?;
        if width == 0 || height == 0 {
            return Err(LayoutError::InvalidDimensions);
        }
        self.consume_byte(b',')?;
        let x = self.parse_u16(LayoutError::InvalidCoordinates)?;
        self.consume_byte(b',')?;
        let y = self.parse_u16(LayoutError::InvalidCoordinates)?;

        match self.peek() {
            Some(b',') => {
                self.pos += 1;
                self.pane_count += 1;
                if self.pane_count > MAX_TMUX_PANES {
                    return Err(LayoutError::PaneLimitExceeded {
                        limit: MAX_TMUX_PANES,
                    });
                }
                let pane_id = TmuxPaneId(self.parse_u64(LayoutError::InvalidPaneId)?);
                if !self.seen_panes.insert(pane_id) {
                    return Err(LayoutError::DuplicatePaneId(pane_id));
                }
                Ok(TmuxLayoutNode::Pane {
                    id: pane_id,
                    width,
                    height,
                    x,
                    y,
                })
            }
            Some(b'{') | Some(b'[') => {
                if depth >= MAX_LAYOUT_DEPTH {
                    return Err(LayoutError::DepthLimitExceeded {
                        limit: MAX_LAYOUT_DEPTH,
                    });
                }
                let open = self.bytes[self.pos];
                self.pos += 1;
                let (axis, close) = if open == b'{' {
                    (TmuxSplitAxis::Horizontal, b'}')
                } else {
                    (TmuxSplitAxis::Vertical, b']')
                };

                if self.peek() == Some(close) {
                    return Err(LayoutError::EmptyContainer);
                }

                let mut children = Vec::new();
                loop {
                    let child = self.parse_node(depth + 1)?;
                    children.push(child);
                    match self.peek() {
                        Some(b',') => {
                            self.pos += 1;
                        }
                        Some(b) if b == close => {
                            self.pos += 1;
                            break;
                        }
                        None => return Err(LayoutError::UnclosedContainer),
                        Some(_) => {
                            return Err(LayoutError::UnexpectedToken {
                                pos: self.abs_pos(),
                            });
                        }
                    }
                }

                Ok(TmuxLayoutNode::Split {
                    axis,
                    width,
                    height,
                    x,
                    y,
                    children,
                })
            }
            _ => Err(LayoutError::UnexpectedToken {
                pos: self.abs_pos(),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_checksum(body: &str) -> String {
        format!("{:04x},{body}", tmux_layout_checksum(body))
    }

    #[test]
    fn checksum_matches_tmux_reference_vectors() {
        // Real tmux layout string produced by tmux `layout-custom.c`.
        assert_eq!(tmux_layout_checksum("80x24,0,0,0"), 0xb25d);

        // Verify against the exact C bit-shift formula from tmux `layout-custom.c`:
        // `csum = (csum >> 1) + ((csum & 1) << 15); csum += (unsigned char)*layout;`
        let nested = "159x48,0,0{79x48,0,0,0,79x48,80,0[79x24,80,0,1,79x23,80,25,2]}";
        let mut expected: u16 = 0;
        for b in nested.bytes() {
            expected = ((expected >> 1) + ((expected & 1) << 15)).wrapping_add(u16::from(b));
        }
        assert_eq!(expected, 0xadc3);
        assert_eq!(tmux_layout_checksum(nested), 0xadc3);
    }

    #[test]
    fn parses_single_pane_with_and_without_checksum() {
        let with_csum = parse_layout("b25d,80x24,0,0,0").expect("valid single pane");
        assert_eq!(with_csum.checksum, Some(0xb25d));
        assert_eq!(
            with_csum.root,
            TmuxLayoutNode::Pane {
                id: TmuxPaneId(0),
                width: 80,
                height: 24,
                x: 0,
                y: 0,
            }
        );
        assert_eq!(with_csum.pane_ids(), vec![TmuxPaneId(0)]);
        assert_eq!(with_csum.pane_count(), 1);
        assert_eq!(with_csum.root.split_ratios(), None);

        let no_csum = parse_layout("80x24,0,0,42").expect("valid without checksum");
        assert_eq!(no_csum.checksum, None);
        assert_eq!(no_csum.pane_ids(), vec![TmuxPaneId(42)]);

        // Uppercase hex checksum is also accepted.
        let upper = parse_layout("B25D,80x24,0,0,0").expect("uppercase checksum");
        assert_eq!(upper.checksum, Some(0xb25d));
    }

    #[test]
    fn parses_nested_horizontal_and_vertical_splits_and_ratios() {
        let layout_str = "adc3,159x48,0,0{79x48,0,0,0,79x48,80,0[79x24,80,0,1,79x23,80,25,2]}";
        let layout = parse_layout(layout_str).expect("valid nested layout");
        assert_eq!(layout.checksum, Some(0xadc3));
        assert_eq!(layout.root.width(), 159);
        assert_eq!(layout.root.height(), 48);
        assert_eq!(layout.root.x(), 0);
        assert_eq!(layout.root.y(), 0);
        assert_eq!(
            layout.pane_ids(),
            vec![TmuxPaneId(0), TmuxPaneId(1), TmuxPaneId(2)]
        );
        assert_eq!(layout.pane_count(), 3);

        let ratios = layout.root.split_ratios().expect("root is split");
        assert_eq!(ratios.len(), 2);
        assert!((ratios[0] - 0.5).abs() < 1e-6);
        assert!((ratios[1] - 0.5).abs() < 1e-6);

        let TmuxLayoutNode::Split { axis, children, .. } = &layout.root else {
            panic!("expected root Split");
        };
        assert_eq!(*axis, TmuxSplitAxis::Horizontal);
        assert_eq!(children.len(), 2);

        let TmuxLayoutNode::Split {
            axis: inner_axis,
            children: inner_children,
            ..
        } = &children[1]
        else {
            panic!("expected nested vertical Split");
        };
        assert_eq!(*inner_axis, TmuxSplitAxis::Vertical);
        assert_eq!(inner_children.len(), 2);

        let inner_ratios = children[1].split_ratios().expect("inner is split");
        assert_eq!(inner_ratios.len(), 2);
        assert!((inner_ratios[0] - (24.0 / 47.0)).abs() < 1e-6);
        assert!((inner_ratios[1] - (23.0 / 47.0)).abs() < 1e-6);
        assert!(((inner_ratios[0] + inner_ratios[1]) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn rejects_bad_checksum() {
        let err = parse_layout("0000,80x24,0,0,0").unwrap_err();
        assert_eq!(
            err,
            LayoutError::InvalidChecksum {
                expected: Some(0x0000),
                actual: Some(0xb25d),
            }
        );

        assert!(matches!(
            parse_layout("zzzz,80x24,0,0,0"),
            Err(LayoutError::InvalidChecksum { expected: None, .. })
        ));
        assert!(matches!(
            parse_layout("abc,80x24,0,0,0"),
            Err(LayoutError::InvalidChecksum { expected: None, .. })
        ));
    }

    #[test]
    fn enforces_max_layout_depth() {
        // Build a nested layout of exact depth `n`.
        fn build_nested(depth: usize) -> String {
            let mut s = String::new();
            for _ in 0..depth {
                s.push_str("80x24,0,0{");
            }
            s.push_str("80x24,0,0,0");
            for _ in 0..depth {
                s.push('}');
            }
            s
        }

        let at_limit = with_checksum(&build_nested(MAX_LAYOUT_DEPTH));
        let parsed = parse_layout(&at_limit).expect("depth == MAX_LAYOUT_DEPTH must succeed");
        assert_eq!(parsed.pane_ids(), vec![TmuxPaneId(0)]);

        let over_limit = with_checksum(&build_nested(MAX_LAYOUT_DEPTH + 1));
        assert_eq!(
            parse_layout(&over_limit),
            Err(LayoutError::DepthLimitExceeded {
                limit: MAX_LAYOUT_DEPTH
            })
        );
    }

    #[test]
    fn enforces_max_pane_count() {
        fn build_panes(count: usize) -> String {
            let mut s = String::from("1000x24,0,0{");
            for i in 0..count {
                if i > 0 {
                    s.push(',');
                }
                s.push_str(&format!("1x24,{i},0,{i}"));
            }
            s.push('}');
            s
        }

        let at_limit = with_checksum(&build_panes(MAX_TMUX_PANES));
        let parsed = parse_layout(&at_limit).expect("panes == MAX_TMUX_PANES must succeed");
        assert_eq!(parsed.pane_count(), MAX_TMUX_PANES);

        let over_limit = with_checksum(&build_panes(MAX_TMUX_PANES + 1));
        assert_eq!(
            parse_layout(&over_limit),
            Err(LayoutError::PaneLimitExceeded {
                limit: MAX_TMUX_PANES
            })
        );
    }

    #[test]
    fn rejects_zero_overflow_trailing_and_malformed_brackets() {
        assert_eq!(parse_layout(""), Err(LayoutError::Empty));
        assert_eq!(
            parse_layout("0x24,0,0,0"),
            Err(LayoutError::InvalidDimensions)
        );
        assert_eq!(
            parse_layout("80x0,0,0,0"),
            Err(LayoutError::InvalidDimensions)
        );
        assert_eq!(
            parse_layout("65536x24,0,0,0"),
            Err(LayoutError::InvalidDimensions)
        );
        assert_eq!(
            parse_layout("80x99999,0,0,0"),
            Err(LayoutError::InvalidDimensions)
        );
        assert_eq!(
            parse_layout("80x24,70000,0,0"),
            Err(LayoutError::InvalidCoordinates)
        );
        assert_eq!(
            parse_layout("80x24,0,70000,0"),
            Err(LayoutError::InvalidCoordinates)
        );
        assert_eq!(
            parse_layout("80x24,0,0,99999999999999999999999999999"),
            Err(LayoutError::InvalidPaneId)
        );
        assert_eq!(
            parse_layout("80x24,0,0{}"),
            Err(LayoutError::EmptyContainer)
        );
        assert_eq!(
            parse_layout("80x24,0,0[]"),
            Err(LayoutError::EmptyContainer)
        );
        assert_eq!(
            parse_layout("80x24,0,0{40x24,0,0,0"),
            Err(LayoutError::UnclosedContainer)
        );
        assert!(matches!(
            parse_layout("80x24,0,0{40x24,0,0,0]"),
            Err(LayoutError::UnexpectedToken { .. })
        ));
        assert!(matches!(
            parse_layout("80x24,0,0,0extra"),
            Err(LayoutError::TrailingData { .. })
        ));
        assert!(matches!(
            parse_layout("80x24,0,0{40x24,0,0,0}extra"),
            Err(LayoutError::TrailingData { .. })
        ));
    }

    #[test]
    fn rejects_duplicate_pane_ids() {
        let dup = with_checksum("80x24,0,0{40x24,0,0,5,39x24,41,0,5}");
        assert_eq!(
            parse_layout(&dup),
            Err(LayoutError::DuplicatePaneId(TmuxPaneId(5)))
        );

        let nested_dup =
            with_checksum("80x24,0,0{40x24,0,0,1,39x24,41,0[39x12,41,0,2,39x11,41,13,1]}");
        assert_eq!(
            parse_layout(&nested_dup),
            Err(LayoutError::DuplicatePaneId(TmuxPaneId(1)))
        );
    }

    mod props;
}

/// Kani proofs (`cargo kani -p nekoterm-core`, nightly CI job `kani`; see specs/README.md).
#[cfg(kani)]
mod proofs {
    use super::*;

    fn pane(id: u64, width: u16, height: u16) -> TmuxLayoutNode {
        TmuxLayoutNode::Pane {
            id: TmuxPaneId(id),
            width,
            height,
            x: 0,
            y: 0,
        }
    }

    /// Two panes whose extents along the split axis are both 0 (any other field): two equal shares of
    /// 0.5. The general branch divides symbolic `f32` values, which ran out of memory in the solver, so
    /// it stays covered by the unit tests only.
    #[kani::proof]
    #[kani::unwind(4)]
    fn split_ratios_of_zero_extents_are_equal_shares() {
        let horizontal: bool = kani::any();
        let (other0, other1): (u16, u16) = (kani::any(), kani::any());
        let (width0, height0, width1, height1) = if horizontal {
            (0, other0, 0, other1)
        } else {
            (other0, 0, other1, 0)
        };
        let node = TmuxLayoutNode::Split {
            axis: if horizontal {
                TmuxSplitAxis::Horizontal
            } else {
                TmuxSplitAxis::Vertical
            },
            width: kani::any(),
            height: kani::any(),
            x: 0,
            y: 0,
            children: vec![pane(0, width0, height0), pane(1, width1, height1)],
        };
        let ratios = node.split_ratios();
        assert_eq!(ratios.as_deref(), Some(&[0.5f32, 0.5][..]));
        std::mem::forget(node);
    }

    /// A single pane has no split ratios.
    #[kani::proof]
    fn leaf_has_no_ratios() {
        assert!(pane(0, kani::any(), kani::any()).split_ratios().is_none());
    }

    /// Four ASCII bytes parse to a value only when all are hex digits, and then to their hex value.
    #[kani::proof]
    #[kani::unwind(6)]
    fn parse_hex_u16_4_matches_hex_digits() {
        let raw: [u8; 4] = kani::any();
        kani::assume(raw.iter().all(|b| b.is_ascii()));
        let s = std::str::from_utf8(&raw).unwrap_or_default();
        let v = parse_hex_u16_4(s);
        let all_hex = raw.iter().all(|b| b.is_ascii_hexdigit());
        assert_eq!(v.is_some(), all_hex);
        if let Some(v) = v {
            for (i, b) in raw.iter().enumerate() {
                let d = (*b as char).to_digit(16).unwrap_or(0);
                assert_eq!(u32::from(v >> (12 - 4 * i as u32)) & 0xf, d);
            }
        }
    }
}
