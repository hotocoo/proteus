//! The mouse wheel as a finger: Android has no wheel without a mouse of its own, so a turn drags a
//! finger from the pointer the way a thumb scrolls a list, and lifts it once the wheel rests.
//!
//! The finger goes down first and moves only on a later step: a move that reaches Android with its
//! down (within the same few microseconds) is taken as part of a tap, so the list never scrolls and
//! the row under the pointer opens instead. It then glides towards where the wheel sent it, a step
//! each `WHEEL_STEP`, so apps see a drag, not a jump.

use std::time::Instant;

use crate::config::{
    WHEEL_LIFT_AFTER, WHEEL_MIN_DRAG, WHEEL_PIXELS_PER_LINE, WHEEL_STEP, WHEEL_STEP_PIXELS,
};

/// How far the wheel turned, in guest pixels to drag.
pub fn drag_pixels(scroll: crate::keymap::Scroll, guest_per_point: f64) -> f64 {
    match scroll {
        crate::keymap::Scroll::Turns(lines) => lines * WHEEL_PIXELS_PER_LINE,
        crate::keymap::Scroll::Pixels(points) => points * guest_per_point,
    }
}

/// A finger the wheel has down.
#[derive(Debug)]
struct Down {
    x: f64,
    /// Where the finger is, and where the wheel has sent it.
    y: f64,
    target: f64,
    /// When the finger last moved (or went down).
    moved: Instant,
}

#[derive(Debug, Default)]
pub struct WheelDrag {
    down: Option<Down>,
    /// Turns too small to drag yet, and when the last came: a finger lifted before it has moved
    /// past Android's touch slop is a tap, so it does not go down for less than `WHEEL_MIN_DRAG`.
    gathered: f64,
    gathered_at: Option<Instant>,
}

impl WheelDrag {
    /// The wheel turned by `dy` guest pixels (positive: the content moves down) with the pointer at
    /// `at`. Returns where a finger goes down, if none was. `height` is the picture's, so the finger
    /// stays on it.
    pub fn turn(
        &mut self,
        at: (u32, u32),
        dy: f64,
        height: u32,
        now: Instant,
    ) -> Option<(u32, u32)> {
        let bottom = f64::from(height.saturating_sub(1));
        match &mut self.down {
            Some(down) => {
                down.target = (down.target + dy).clamp(0.0, bottom);
                None
            }
            None => {
                // A pause lets small turns go, as the lift would a drag.
                if self
                    .gathered_at
                    .is_some_and(|at| now >= at + WHEEL_LIFT_AFTER)
                {
                    self.gathered = 0.0;
                }
                self.gathered += dy;
                self.gathered_at = Some(now);
                // Near the top or bottom there may be no room for the drag below the pointer: the
                // finger then starts further in, in the same column, so the whole turn scrolls.
                let dy = self.gathered.clamp(-bottom, bottom);
                let x = f64::from(at.0);
                let y = f64::from(at.1).clamp((-dy).max(0.0), bottom - dy.max(0.0));
                let target = y + dy;
                if (target - y).abs() < WHEEL_MIN_DRAG {
                    return None;
                }
                self.gathered = 0.0;
                self.gathered_at = None;
                self.down = Some(Down {
                    x,
                    y,
                    target,
                    moved: now,
                });
                Some((at.0, y as u32))
            }
        }
    }

    /// When `step` next has something to do.
    pub fn next_step(&self) -> Option<Instant> {
        self.down.as_ref().map(|down| {
            if down.y == down.target {
                down.moved + WHEEL_LIFT_AFTER
            } else {
                down.moved + WHEEL_STEP
            }
        })
    }

    /// What the finger does by `now`: moves a step towards its target, or lifts once it has rested
    /// there for `WHEEL_LIFT_AFTER` (long enough that Android takes it as stopped and does not
    /// fling).
    pub fn step(&mut self, now: Instant) -> Step {
        let Some(down) = self.down.as_mut() else {
            return Step::Nothing;
        };
        if down.y == down.target {
            if now >= down.moved + WHEEL_LIFT_AFTER {
                self.down = None;
                return Step::Lift;
            }
            return Step::Nothing;
        }
        if now < down.moved + WHEEL_STEP {
            return Step::Nothing;
        }
        let left = down.target - down.y;
        down.y += left.clamp(-WHEEL_STEP_PIXELS, WHEEL_STEP_PIXELS);
        down.moved = now;
        Step::Move(down.x as u32, down.y as u32)
    }

    /// Takes the finger up now; true if it was down.
    pub fn lift(&mut self) -> bool {
        self.down.take().is_some()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    Nothing,
    Move(u32, u32),
    Lift,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_finger_goes_down_then_glides_and_lifts_once_the_wheel_rests() {
        let t0 = Instant::now();
        let mut wheel = WheelDrag::default();
        let dy = 2.0 * WHEEL_STEP_PIXELS;
        assert_eq!(wheel.turn((500, 1000), dy, 2400, t0), Some((500, 1000)));
        // Never a move with the down: Android would take both as a tap.
        assert_eq!(wheel.step(t0), Step::Nothing);
        assert_eq!(wheel.next_step(), Some(t0 + WHEEL_STEP));
        let t1 = t0 + WHEEL_STEP;
        let y1 = (1000.0 + WHEEL_STEP_PIXELS) as u32;
        assert_eq!(wheel.step(t1), Step::Move(500, y1));
        // A second turn while down adds to the target; the pointer has no say any more.
        assert_eq!(wheel.turn((10, 10), -dy, 2400, t1), None);
        let t2 = t1 + WHEEL_STEP;
        assert_eq!(wheel.step(t2), Step::Move(500, 1000));
        assert_eq!(wheel.next_step(), Some(t2 + WHEEL_LIFT_AFTER));
        assert_eq!(wheel.step(t2 + WHEEL_STEP), Step::Nothing);
        assert_eq!(wheel.step(t2 + WHEEL_LIFT_AFTER), Step::Lift);
        assert_eq!(wheel.next_step(), None);
    }

    #[test]
    fn turns_too_small_to_scroll_never_tap() {
        let t0 = Instant::now();
        let mut wheel = WheelDrag::default();
        let small = WHEEL_MIN_DRAG / 2.0;
        assert_eq!(wheel.turn((500, 1000), 0.0, 2400, t0), None);
        assert_eq!(wheel.turn((500, 1000), small, 2400, t0), None);
        assert_eq!(wheel.next_step(), None, "no finger, nothing to lift");
        // Small turns that add up do drag, from where the pointer is then.
        assert_eq!(wheel.turn((500, 1000), small, 2400, t0), Some((500, 1000)));
        assert!(wheel.lift());
        // After a pause the small turns before it are forgotten.
        wheel.turn((500, 1000), small, 2400, t0);
        assert_eq!(
            wheel.turn((500, 1000), small, 2400, t0 + WHEEL_LIFT_AFTER),
            None
        );
        // At the picture's bottom edge, a drag down starts further up so it fits.
        let mut wheel = WheelDrag::default();
        assert_eq!(wheel.turn((500, 2399), 500.0, 2400, t0), Some((500, 1899)));
        assert!(wheel.lift());
        // And one up from the top starts further down.
        assert_eq!(wheel.turn((500, 0), -500.0, 2400, t0), Some((500, 500)));
    }

    #[test]
    fn a_turn_near_the_bottom_drags_its_whole_length_on_the_picture() {
        let t0 = Instant::now();
        let mut wheel = WheelDrag::default();
        assert_eq!(wheel.turn((500, 2390), 500.0, 2400, t0), Some((500, 1899)));
        let mut at = t0;
        let mut last = Step::Nothing;
        while let Step::Move(x, y) = {
            at += WHEEL_STEP;
            wheel.step(at)
        } {
            last = Step::Move(x, y);
        }
        assert_eq!(last, Step::Move(500, 2399));
        assert!(wheel.lift());
        assert!(!wheel.lift());
    }

    #[test]
    fn a_wheel_line_and_trackpad_points_become_guest_pixels() {
        use crate::keymap::Scroll;
        assert_eq!(
            drag_pixels(Scroll::Turns(2.0), 3.0),
            2.0 * WHEEL_PIXELS_PER_LINE
        );
        assert_eq!(drag_pixels(Scroll::Pixels(10.0), 3.0), 30.0);
    }
}
