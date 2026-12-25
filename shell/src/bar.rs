//! Where panels go (shell.json's `panels`) and where their widgets go in
//! them. Pure; panel.rs makes the windows and draws them.
//!
//! Panels are laid out in the order they're configured, each against the
//! edge of what the ones before it left, as Plasma stacks them: two bottom
//! panels sit one above the other, and a left one after a bottom one stops
//! at it. What's left after the last is where windows tile.

use crate::settings::Edge;
use crate::geometry::Rect;

/// How thick an autohidden panel is while hidden, and what it keeps free
/// of tiles: COSMIC's autohide `handle_size`, in pixels at 100% scale.
pub const HANDLE: i32 = 4;

/// One panel on one monitor, in screen pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Strip {
    pub edge: Edge,
    pub thickness: i32,
    /// What it keeps free of tiles: its thickness, or an autohidden one's
    /// handle.
    pub reserved: i32,
}

/// Where each strip goes on `monitor`, and the area left for tiles.
pub fn lay_out(monitor: Rect, strips: &[Strip]) -> (Vec<Rect>, Rect) {
    let mut left = monitor;
    let placed = strips
        .iter()
        .map(|s| {
            let at = along(left, s.edge, s.thickness);
            left = cut(left, s.edge, s.reserved);
            at
        })
        .collect();
    (placed, left)
}

/// The `thickness` of `area` along its `edge`, never more than there is.
pub fn along(area: Rect, edge: Edge, thickness: i32) -> Rect {
    let t = thickness.clamp(0, if edge.horizontal() { area.height() } else { area.width() });
    match edge {
        Edge::Top => Rect { bottom: area.top + t, ..area },
        Edge::Bottom => Rect { top: area.bottom - t, ..area },
        Edge::Left => Rect { right: area.left + t, ..area },
        Edge::Right => Rect { left: area.right - t, ..area },
    }
}

/// `area` without `px` along its `edge`.
fn cut(area: Rect, edge: Edge, px: i32) -> Rect {
    let taken = along(area, edge, px);
    match edge {
        Edge::Top => Rect { top: taken.bottom, ..area },
        Edge::Bottom => Rect { bottom: taken.top, ..area },
        Edge::Left => Rect { left: taken.right, ..area },
        Edge::Right => Rect { right: taken.left, ..area },
    }
}

/// How long a widget is along the bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Length {
    /// As long as what it shows.
    Fixed(i32),
    /// An equal share of what the fixed ones leave.
    Fill,
}

/// Each widget's rect in `bar`, in order, left to right on a horizontal
/// bar and top to bottom on a vertical one. Fixed widgets that don't fit
/// are cut off at the bar's end; fillers then get nothing.
pub fn widgets(bar: Rect, horizontal: bool, lengths: &[Length]) -> Vec<Rect> {
    let total = if horizontal { bar.width() } else { bar.height() };
    let fixed: i32 = lengths.iter().map(|l| if let Length::Fixed(n) = l { (*n).max(0) } else { 0 }).sum();
    let fills = lengths.iter().filter(|l| **l == Length::Fill).count() as i32;
    let spare = (total - fixed).max(0);
    let mut extra = if fills > 0 { spare % fills } else { 0 };
    let mut at = if horizontal { bar.left } else { bar.top };
    let end = if horizontal { bar.right } else { bar.bottom };
    lengths
        .iter()
        .map(|l| {
            let n = match *l {
                Length::Fixed(n) => n.max(0),
                Length::Fill => {
                    // The remainder goes one pixel each to the first fillers.
                    let one = i32::from(extra > 0);
                    extra -= one;
                    spare / fills + one
                }
            };
            let from = at.min(end);
            at += n;
            let to = at.min(end);
            if horizontal { Rect { left: from, right: to, ..bar } } else { Rect { top: from, bottom: to, ..bar } }
        })
        .collect()
}

/// `n` equal parts of `r` along the bar, for the buttons of a task list or
/// the media controls, each at most `max` long; packed from the start.
pub fn split(r: Rect, horizontal: bool, n: usize, max: i32) -> Vec<Rect> {
    if n == 0 {
        return Vec::new();
    }
    let total = if horizontal { r.width() } else { r.height() };
    let each = (total / n as i32).min(max).max(0);
    let start = if horizontal { r.left } else { r.top };
    (0..n as i32)
        .map(|i| {
            let from = start + i * each;
            if horizontal { Rect { left: from, right: from + each, ..r } } else { Rect { top: from, bottom: from + each, ..r } }
        })
        .collect()
}

/// `order` updated to hold just `now`: windows it had stay where they
/// were, new ones go at the end, as a taskbar's buttons don't move about
/// when focus does.
pub fn keep_order<W: Copy + PartialEq>(order: &mut Vec<W>, now: &[W]) {
    order.retain(|w| now.contains(w));
    for &w in now {
        if !order.contains(&w) {
            order.push(w);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: Rect = Rect { left: 0, top: 0, right: 2560, bottom: 1440 };

    fn strip(edge: Edge, thickness: i32) -> Strip {
        Strip { edge, thickness, reserved: thickness }
    }

    #[test]
    fn nothing_configured_leaves_the_whole_monitor() {
        assert_eq!(lay_out(SCREEN, &[]), (vec![], SCREEN));
    }

    #[test]
    fn a_bottom_panel_takes_its_strip_from_the_tiles() {
        let (at, left) = lay_out(SCREEN, &[strip(Edge::Bottom, 36)]);
        assert_eq!(at, vec![Rect { left: 0, top: 1404, right: 2560, bottom: 1440 }]);
        assert_eq!(left, Rect { bottom: 1404, ..SCREEN });
    }

    #[test]
    fn panels_stack_in_the_order_given() {
        let (at, left) = lay_out(SCREEN, &[strip(Edge::Bottom, 36), strip(Edge::Bottom, 20), strip(Edge::Left, 40), strip(Edge::Top, 10)]);
        assert_eq!(at[1], Rect { left: 0, top: 1384, right: 2560, bottom: 1404 });
        // Stops at the two bottom ones, and the top one stops at it.
        assert_eq!(at[2], Rect { left: 0, top: 0, right: 40, bottom: 1384 });
        assert_eq!(at[3], Rect { left: 40, top: 0, right: 2560, bottom: 10 });
        assert_eq!(left, Rect { left: 40, top: 10, right: 2560, bottom: 1384 });
    }

    #[test]
    fn autohidden_panels_keep_only_their_handle_free() {
        let (at, left) = lay_out(SCREEN, &[Strip { edge: Edge::Right, thickness: 48, reserved: 4 }]);
        assert_eq!(at, vec![Rect { left: 2512, ..SCREEN }]);
        assert_eq!(left, Rect { right: 2556, ..SCREEN });
    }

    #[test]
    fn panels_never_take_more_than_there_is() {
        let tiny = Rect { left: 0, top: 0, right: 100, bottom: 30 };
        let (at, left) = lay_out(tiny, &[strip(Edge::Top, 20), strip(Edge::Bottom, 20)]);
        assert_eq!(at[1], Rect { left: 0, top: 20, right: 100, bottom: 30 });
        assert_eq!(left.height(), 0);
    }

    #[test]
    fn fillers_share_what_fixed_widgets_leave() {
        let bar = Rect { left: 100, top: 1404, right: 1101, bottom: 1440 };
        let got = widgets(bar, true, &[Length::Fixed(200), Length::Fill, Length::Fixed(100), Length::Fill]);
        let spans: Vec<(i32, i32)> = got.iter().map(|r| (r.left, r.right)).collect();
        // 701 left over: 351 and 350.
        assert_eq!(spans, vec![(100, 300), (300, 651), (651, 751), (751, 1101)]);
        assert!(got.iter().all(|r| r.top == 1404 && r.bottom == 1440));
    }

    #[test]
    fn vertical_bars_go_top_to_bottom() {
        let bar = Rect { left: 0, top: 0, right: 40, bottom: 500 };
        let got = widgets(bar, false, &[Length::Fixed(100), Length::Fill]);
        assert_eq!(got, vec![Rect { bottom: 100, ..bar }, Rect { top: 100, ..bar }]);
    }

    #[test]
    fn what_doesnt_fit_is_cut_off_at_the_end() {
        let bar = Rect { left: 0, top: 0, right: 300, bottom: 30 };
        let got = widgets(bar, true, &[Length::Fixed(200), Length::Fill, Length::Fixed(200)]);
        let spans: Vec<(i32, i32)> = got.iter().map(|r| (r.left, r.right)).collect();
        assert_eq!(spans, vec![(0, 200), (200, 200), (200, 300)]);
    }

    #[test]
    fn task_buttons_share_the_list_up_to_a_maximum() {
        let r = Rect { left: 0, top: 0, right: 1000, bottom: 30 };
        assert_eq!(split(r, true, 2, 240).iter().map(|b| (b.left, b.right)).collect::<Vec<_>>(), vec![(0, 240), (240, 480)]);
        assert_eq!(split(r, true, 8, 240).iter().map(|b| b.width()).collect::<Vec<_>>(), vec![125; 8]);
        assert!(split(r, true, 0, 240).is_empty());
    }

    #[test]
    fn task_list_order_survives_focus_changes() {
        let mut order = vec![1, 2, 3];
        keep_order(&mut order, &[3, 1, 4]);
        assert_eq!(order, vec![1, 3, 4]);
    }
}
