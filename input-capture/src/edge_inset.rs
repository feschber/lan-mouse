//! Platform independent math for moving the cursor away from a client edge
//! after a release, unit tested on every target. Used by the Windows capture
//! thread (windows/event_thread.rs).
//!
//! After a handover the cursor can rest a few pixels inside the edge, not only
//! on the edge itself, and a small jittery move back towards that edge then
//! crosses the barrier again. Keeping the cursor 48 px inside leaves room for
//! that jitter.

/// distance the cursor is kept away from a client edge after a release
pub(crate) const RELEASE_INSET: i32 = 48;

/// a display rectangle, right and bottom exclusive (like RECT)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Rect {
    pub(crate) left: i32,
    pub(crate) top: i32,
    pub(crate) right: i32,
    pub(crate) bottom: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

/// Where the cursor at (x, y) on display `d` should go so it is at least
/// `inset` px away from every edge in `client_edges` for which
/// `is_outer(edge)` is true (no other display continues past it). The inset
/// is capped at a third of the display so small displays still work. Returns
/// None when the cursor does not need to move.
pub(crate) fn inset_target(
    (x, y): (i32, i32),
    d: Rect,
    client_edges: &[Edge],
    is_outer: impl Fn(Edge) -> bool,
    inset: i32,
) -> Option<(i32, i32)> {
    let inset_x = inset.min((d.right - d.left) / 3).max(0);
    let inset_y = inset.min((d.bottom - d.top) / 3).max(0);
    let (mut nx, mut ny) = (x, y);
    for &edge in client_edges {
        if !is_outer(edge) {
            continue;
        }
        match edge {
            Edge::Left if x - d.left < inset_x => nx = d.left + inset_x,
            Edge::Right if d.right - 1 - x < inset_x => nx = d.right - 1 - inset_x,
            Edge::Top if y - d.top < inset_y => ny = d.top + inset_y,
            Edge::Bottom if d.bottom - 1 - y < inset_y => ny = d.bottom - 1 - inset_y,
            _ => {}
        }
    }
    ((nx, ny) != (x, y)).then_some((nx, ny))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// a 2560x1600 display at the origin
    const DISPLAY: Rect = Rect {
        left: 0,
        top: 0,
        right: 2560,
        bottom: 1600,
    };

    #[test]
    fn cursor_resting_near_the_edge_moves_48_px_in() {
        for x in [0, 1, 15, 17, 47] {
            assert_eq!(
                inset_target((x, 976), DISPLAY, &[Edge::Left], |_| true, RELEASE_INSET),
                Some((48, 976)),
                "x = {x}"
            );
        }
    }

    #[test]
    fn cursor_already_far_enough_stays() {
        assert_eq!(
            inset_target((48, 976), DISPLAY, &[Edge::Left], |_| true, RELEASE_INSET),
            None
        );
        assert_eq!(
            inset_target(
                (1280, 800),
                DISPLAY,
                &[Edge::Left, Edge::Right],
                |_| true,
                RELEASE_INSET
            ),
            None
        );
    }

    #[test]
    fn right_and_bottom_edges_are_exclusive() {
        assert_eq!(
            inset_target((2559, 10), DISPLAY, &[Edge::Right], |_| true, RELEASE_INSET),
            Some((2559 - 48, 10))
        );
        assert_eq!(
            inset_target(
                (10, 1599),
                DISPLAY,
                &[Edge::Bottom, Edge::Top],
                |_| true,
                RELEASE_INSET
            ),
            Some((10, 1599 - 48))
        );
        assert_eq!(
            inset_target((100, 0), DISPLAY, &[Edge::Top], |_| true, RELEASE_INSET),
            Some((100, 48))
        );
    }

    #[test]
    fn edges_without_a_client_or_with_a_neighbour_display_are_ignored() {
        assert_eq!(
            inset_target((2, 976), DISPLAY, &[Edge::Right], |_| true, RELEASE_INSET),
            None
        );
        assert_eq!(
            inset_target((2, 976), DISPLAY, &[Edge::Left], |_| false, RELEASE_INSET),
            None
        );
    }

    #[test]
    fn corner_moves_on_both_axes_and_second_monitor_offsets_work() {
        let second = Rect {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1080,
        };
        assert_eq!(
            inset_target(
                (-1920, 1079),
                second,
                &[Edge::Left, Edge::Bottom],
                |_| true,
                RELEASE_INSET
            ),
            Some((-1920 + 48, 1079 - 48))
        );
    }

    #[test]
    fn tiny_display_caps_the_inset() {
        let tiny = Rect {
            left: 0,
            top: 0,
            right: 90,
            bottom: 60,
        };
        assert_eq!(
            inset_target((0, 30), tiny, &[Edge::Left], |_| true, RELEASE_INSET),
            Some((30, 30))
        );
    }
}
