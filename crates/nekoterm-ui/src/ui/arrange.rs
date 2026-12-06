//! One-shot arrangement commands for the active tab's panes (tiled + floating).
//!
//! All functions are pure transformations on [`Tab`] and [`Workspace`], preserving every
//! [`Workspace::check`] invariant.

use super::floating::{DEFAULT_FLOAT_H, DEFAULT_FLOAT_W, FloatRect, FloatingPane};
use super::panes::{Axis, Layout, PaneId, Tab, Workspace};
use super::tiles::Rect;

/// One-shot layout arrangement modes (`docs/ui-design.md` Section 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ArrangeMode {
    /// One horizontal n-ary split with equal ratios.
    EvenColumns,
    /// One vertical n-ary split with equal ratios.
    EvenRows,
    /// Balanced rows x cols grid.
    Grid,
    /// One large primary pane on the left (60%) and remaining panes stacked on the right (40%).
    MainStack,
    /// Move all panes into the floating layer, offset diagonally (+4% x/y per pane).
    Cascade,
    /// Dock all floating panes back into a balanced tiled grid.
    Tile,
}

impl ArrangeMode {
    pub const ALL: [ArrangeMode; 6] = [
        ArrangeMode::EvenColumns,
        ArrangeMode::EvenRows,
        ArrangeMode::Grid,
        ArrangeMode::MainStack,
        ArrangeMode::Cascade,
        ArrangeMode::Tile,
    ];
}

/// Build a tiled [`Layout`] for `panes` under `mode` (must not be `Cascade`).
pub fn build_tiled_layout(panes: &[PaneId], mode: ArrangeMode) -> Option<Layout> {
    let n = panes.len();
    if n == 0 {
        return None;
    }
    if n == 1 {
        return Some(Layout::Leaf(panes[0]));
    }
    let mut layout = match mode {
        ArrangeMode::EvenColumns => {
            let ratio = 1.0 / n as f32;
            Layout::Split {
                axis: Axis::Horizontal,
                children: panes.iter().map(|&p| (Layout::Leaf(p), ratio)).collect(),
            }
        }
        ArrangeMode::EvenRows => {
            let ratio = 1.0 / n as f32;
            Layout::Split {
                axis: Axis::Vertical,
                children: panes.iter().map(|&p| (Layout::Leaf(p), ratio)).collect(),
            }
        }
        ArrangeMode::Grid | ArrangeMode::Tile => {
            let cols = (n as f32).sqrt().ceil() as usize;
            let chunks: Vec<&[PaneId]> = panes.chunks(cols).collect();
            if chunks.len() == 1 {
                let ratio = 1.0 / n as f32;
                Layout::Split {
                    axis: Axis::Horizontal,
                    children: chunks[0]
                        .iter()
                        .map(|&p| (Layout::Leaf(p), ratio))
                        .collect(),
                }
            } else {
                let row_ratio = 1.0 / chunks.len() as f32;
                let row_nodes = chunks
                    .into_iter()
                    .map(|row| {
                        let node = if row.len() == 1 {
                            Layout::Leaf(row[0])
                        } else {
                            let col_ratio = 1.0 / row.len() as f32;
                            Layout::Split {
                                axis: Axis::Horizontal,
                                children: row
                                    .iter()
                                    .map(|&p| (Layout::Leaf(p), col_ratio))
                                    .collect(),
                            }
                        };
                        (node, row_ratio)
                    })
                    .collect();
                Layout::Split {
                    axis: Axis::Vertical,
                    children: row_nodes,
                }
            }
        }
        ArrangeMode::MainStack => {
            let stack = if n == 2 {
                Layout::Leaf(panes[1])
            } else {
                let stack_ratio = 1.0 / (n - 1) as f32;
                Layout::Split {
                    axis: Axis::Vertical,
                    children: panes[1..]
                        .iter()
                        .map(|&p| (Layout::Leaf(p), stack_ratio))
                        .collect(),
                }
            };
            Layout::Split {
                axis: Axis::Horizontal,
                children: vec![(Layout::Leaf(panes[0]), 0.6), (stack, 0.4)],
            }
        }
        ArrangeMode::Cascade => return None,
    };
    layout.normalize();
    Some(layout)
}

/// Arrange `panes` into the floating layer as a diagonal cascade (`+4%` x/y per pane), wrapping
/// cleanly when there are many panes so every pane remains inside `0.0..=1.0`. The `active` pane
/// keeps the highest `z` so it sits in the foreground.
pub fn build_cascade(panes: &[PaneId], active: PaneId, area: Rect) -> Vec<FloatingPane> {
    if panes.is_empty() {
        return Vec::new();
    }
    let sample = FloatRect::new(0.0, 0.0, DEFAULT_FLOAT_W, DEFAULT_FLOAT_H).clamp_in(area);
    let (w, h) = (sample.w, sample.h);
    let start = 0.04_f32;
    let step_delta = 0.04_f32;
    let avail_x = (1.0 - w - start).max(0.0);
    let avail_y = (1.0 - h - start).max(0.0);
    let steps_x = (avail_x / step_delta).floor() as usize + 1;
    let steps_y = (avail_y / step_delta).floor() as usize + 1;
    let steps = steps_x.min(steps_y).max(1);

    let mut ordered: Vec<PaneId> = panes.iter().copied().filter(|&p| p != active).collect();
    if panes.contains(&active) {
        ordered.push(active);
    }

    ordered
        .into_iter()
        .enumerate()
        .map(|(i, pane_id)| {
            let s = i % steps;
            let wave = i / steps;
            let wave_shift = 0.02 * (wave % 3) as f32;
            let x = start + step_delta * s as f32 + wave_shift;
            let y = start + step_delta * s as f32;
            FloatingPane {
                pane_id,
                rect: FloatRect::new(x, y, w, h).clamp_in(area),
                z: (i + 1) as u32,
            }
        })
        .collect()
}

/// Arrange every pane of `tab` (tiled + floating) according to `mode`.
pub fn arrange_tab(tab: &mut Tab, mode: ArrangeMode, area: Rect) -> bool {
    let panes = tab.all_panes();
    if panes.is_empty() {
        return false;
    }
    tab.zoomed = None;
    match mode {
        ArrangeMode::Cascade => {
            tab.layout = None;
            tab.floating = build_cascade(&panes, tab.active, area);
            if !tab.contains(tab.active)
                && let Some(top) = tab.top_floating()
            {
                tab.active = top;
            }
        }
        _ => {
            let Some(layout) = build_tiled_layout(&panes, mode) else {
                return false;
            };
            tab.layout = Some(layout);
            tab.floating.clear();
            if !tab.contains(tab.active)
                && let Some(first) = tab.layout.as_ref().and_then(Layout::try_first_leaf)
            {
                tab.active = first;
            }
        }
    }
    true
}

impl<S> Workspace<S> {
    /// Apply a one-shot [`ArrangeMode`] to tab `tab` and verify workspace invariants.
    pub fn arrange_tab(&mut self, tab: usize, mode: ArrangeMode, area: Rect) -> bool {
        let Some(t) = self.tabs.get_mut(tab) else {
            return false;
        };
        let done = arrange_tab(t, mode, area);
        if done {
            self.debug_check();
        }
        done
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::floating::FloatRect;
    use crate::ui::panes::{PaneEntry, Workspace};

    #[derive(Default)]
    struct Fake(String);
    impl PaneEntry for Fake {
        fn pane_title(&self) -> &str {
            &self.0
        }
        fn set_pane_title(&mut self, title: String) {
            self.0 = title;
        }
    }

    fn area() -> Rect {
        Rect::new(0.0, 0.0, 1200.0, 800.0)
    }

    fn workspace_with(n: usize) -> (Workspace<Fake>, Vec<PaneId>) {
        let mut ws = Workspace::default();
        let mut panes = Vec::with_capacity(n);
        let first = PaneId::alloc();
        ws.push_tab(1, "t".into(), first, Fake("p0".into()));
        panes.push(first);
        for i in 1..n {
            let p = PaneId::alloc();
            ws.split_pane(panes[i - 1], Axis::Horizontal, p, Fake(format!("p{i}")));
            panes.push(p);
        }
        (ws, panes)
    }

    #[test]
    fn all_six_modes_preserve_invariants_across_pane_counts() {
        for n in [1usize, 2, 3, 4, 7] {
            for mode in ArrangeMode::ALL {
                let (mut ws, panes) = workspace_with(n);
                // Mix in a floating pane when n >= 2 to verify both layers are arranged.
                if n >= 2 {
                    assert!(ws.float_pane_in(panes[1], area()));
                }
                assert!(ws.arrange_tab(0, mode, area()), "n={n} mode={mode:?}");
                ws.check()
                    .unwrap_or_else(|e| panic!("n={n} mode={mode:?}: {e}"));

                let tab = &ws.tabs[0];
                let mut got = tab.all_panes();
                got.sort();
                let mut want = panes.clone();
                want.sort();
                assert_eq!(got, want, "n={n} mode={mode:?}");

                if mode == ArrangeMode::Cascade {
                    assert!(tab.layout.is_none());
                    assert_eq!(tab.floating.len(), n);
                    for f in &tab.floating {
                        assert!(f.rect.is_valid(), "n={n}: {:?}", f.rect);
                    }
                } else {
                    assert!(tab.floating.is_empty());
                    assert!(tab.layout.is_some());
                }
            }
        }
    }

    #[test]
    fn even_columns_and_rows_create_flat_nary_splits_with_equal_ratios() {
        for n in [2usize, 3, 4, 7] {
            let (mut ws, _) = workspace_with(n);
            ws.arrange_tab(0, ArrangeMode::EvenColumns, area());
            let Some(Layout::Split { axis, children }) = &ws.tabs[0].layout else {
                panic!("expected split for {n}");
            };
            assert_eq!(*axis, Axis::Horizontal);
            assert_eq!(children.len(), n);
            for (_, r) in children {
                assert!((*r - 1.0 / n as f32).abs() < 1e-5);
            }

            ws.arrange_tab(0, ArrangeMode::EvenRows, area());
            let Some(Layout::Split { axis, children }) = &ws.tabs[0].layout else {
                panic!("expected split for {n}");
            };
            assert_eq!(*axis, Axis::Vertical);
            assert_eq!(children.len(), n);
            for (_, r) in children {
                assert!((*r - 1.0 / n as f32).abs() < 1e-5);
            }
        }
    }

    #[test]
    fn main_stack_gives_sixty_forty_split_with_vertical_stack() {
        let (mut ws, panes) = workspace_with(4);
        ws.arrange_tab(0, ArrangeMode::MainStack, area());
        let Some(Layout::Split { axis, children }) = &ws.tabs[0].layout else {
            panic!("expected main+stack split");
        };
        assert_eq!(*axis, Axis::Horizontal);
        assert_eq!(children.len(), 2);
        assert_eq!(children[0].0, Layout::Leaf(panes[0]));
        assert!((children[0].1 - 0.6).abs() < 1e-5);
        assert!((children[1].1 - 0.4).abs() < 1e-5);
        let Layout::Split {
            axis: stack_axis,
            children: stack_kids,
        } = &children[1].0
        else {
            panic!("expected vertical stack on right");
        };
        assert_eq!(*stack_axis, Axis::Vertical);
        assert_eq!(stack_kids.len(), 3);
    }

    #[test]
    fn cascade_wraps_many_panes_inside_bounds_and_keeps_active_on_top() {
        let (mut ws, panes) = workspace_with(20);
        ws.activate_pane(panes[5]);
        assert!(ws.arrange_tab(0, ArrangeMode::Cascade, area()));
        ws.check().expect("valid cascade");
        let tab = &ws.tabs[0];
        assert_eq!(tab.floating.len(), 20);
        for f in &tab.floating {
            assert!(f.rect.is_valid(), "{:?}", f.rect);
            assert!(f.rect.x >= 0.0 && f.rect.y >= 0.0);
            assert!(f.rect.right() <= 1.0 + 1e-5 && f.rect.bottom() <= 1.0 + 1e-5);
        }
        assert_eq!(tab.top_floating(), Some(panes[5]));
        // Tile brings all 20 back into the tiled grid.
        assert!(ws.arrange_tab(0, ArrangeMode::Tile, area()));
        ws.check().expect("valid tile");
        let tab = &ws.tabs[0];
        assert!(tab.floating.is_empty());
        assert_eq!(tab.tiled_count(), 20);

        // Bounds clamping works even on a small area.
        let tiny = Rect::new(0.0, 0.0, 300.0, 200.0);
        assert!(ws.arrange_tab(0, ArrangeMode::Cascade, tiny));
        for f in &ws.tabs[0].floating {
            assert!(f.rect.is_valid(), "{:?}", f.rect);
        }
        let _ = FloatRect::new(0.0, 0.0, 1.0, 1.0);
    }
}
