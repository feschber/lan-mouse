/// Accumulates high-resolution scroll deltas into whole steps (120 units by default).
///
/// A classic mouse wheel emits exactly +/-120 per detent, and several emulation
/// backends assume that: they divide by 120, or emit one whole step per event
/// regardless of its value. High-resolution wheels break the assumption --
/// a Logitech MX Master reports fractions of a detent (16, 24, 32, ...), so every
/// event truncates toward zero and scrolling silently does nothing at all.
///
/// Accumulating the remainder restores one emitted step per 120 units received,
/// which is exactly one detent's worth of scrolling. Backends that can emit
/// fractions of a detent (e.g. lines) use a smaller step, see [`Self::new`].
#[derive(Debug)]
pub(crate) struct Scroll120Accumulator {
    units_per_step: i32,
    vertical: i32,
    horizontal: i32,
}

impl Default for Scroll120Accumulator {
    fn default() -> Self {
        Self::new(120)
    }
}

impl Scroll120Accumulator {
    /// `units_per_step`: how much scroll (120 = one detent) makes up one step
    pub(crate) const fn new(units_per_step: i32) -> Self {
        assert!(units_per_step > 0);
        Self {
            units_per_step,
            vertical: 0,
            horizontal: 0,
        }
    }

    /// Add `value` to the running total for `axis` (0 = vertical, else
    /// horizontal) and return the number of whole steps that should be
    /// emitted now, keeping the sub-step remainder for the next event.
    ///
    /// A change of direction discards the remainder, so reversing responds
    /// immediately instead of first having to cancel out the old direction.
    pub(crate) fn accumulate(&mut self, axis: u8, value: i32) -> i32 {
        let acc = if axis == 0 {
            &mut self.vertical
        } else {
            &mut self.horizontal
        };
        if value.signum() * acc.signum() < 0 {
            *acc = 0;
        }
        *acc += value;
        let steps = *acc / self.units_per_step;
        *acc -= steps * self.units_per_step;
        steps
    }
}

#[cfg(test)]
mod test {
    use super::Scroll120Accumulator;

    #[test]
    fn whole_steps_pass_straight_through() {
        let mut a = Scroll120Accumulator::default();
        assert_eq!(a.accumulate(0, 120), 1);
        assert_eq!(a.accumulate(0, -120), -1);
    }

    #[test]
    fn high_resolution_fractions_accumulate_instead_of_vanishing() {
        let mut a = Scroll120Accumulator::default();
        // An MX Master reports 24 at a time: five of them make one detent.
        for _ in 0..4 {
            assert_eq!(a.accumulate(0, 24), 0);
        }
        assert_eq!(a.accumulate(0, 24), 1);
    }

    #[test]
    fn remainder_is_kept_across_events() {
        let mut a = Scroll120Accumulator::default();
        assert_eq!(a.accumulate(0, 100), 0);
        assert_eq!(a.accumulate(0, 100), 1); // 200 -> 1 step, 80 remains
        assert_eq!(a.accumulate(0, 40), 1); // 120 -> 1 step, 0 remains
        assert_eq!(a.accumulate(0, 119), 0);
    }

    #[test]
    fn smaller_steps_emit_fractions_of_a_detent() {
        let mut a = Scroll120Accumulator::new(40);
        assert_eq!(a.accumulate(0, 120), 3);
        assert_eq!(a.accumulate(0, 40), 1);
        assert_eq!(a.accumulate(0, -24), 0);
        assert_eq!(a.accumulate(0, -24), -1); // -48 -> -1 step, -8 remains
        assert_eq!(a.accumulate(0, -32), -1);
    }

    #[test]
    fn axes_are_independent() {
        let mut a = Scroll120Accumulator::default();
        assert_eq!(a.accumulate(0, 60), 0);
        assert_eq!(a.accumulate(1, 60), 0);
        assert_eq!(a.accumulate(0, 60), 1);
        assert_eq!(a.accumulate(1, 60), 1);
    }

    #[test]
    fn direction_change_discards_remainder() {
        let mut a = Scroll120Accumulator::default();
        assert_eq!(a.accumulate(0, 100), 0);
        // without the reset, this would only cancel out the 100 above
        assert_eq!(a.accumulate(0, -120), -1);
        assert_eq!(a.accumulate(0, -60), 0);
        assert_eq!(a.accumulate(0, 60), 0);
        assert_eq!(a.accumulate(0, 60), 1);
    }

    #[test]
    fn direction_change_resets_each_axis_separately() {
        let mut a = Scroll120Accumulator::default();
        assert_eq!(a.accumulate(0, 100), 0);
        assert_eq!(a.accumulate(1, -100), 0);
        assert_eq!(a.accumulate(0, 20), 1);
        assert_eq!(a.accumulate(1, -20), -1);
    }
}
