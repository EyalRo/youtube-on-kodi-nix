//! When the screen dims: after a while without a press on a menu.
//!
//! The first press then only brings the picture back. A video that stays paused is dimmed by the
//! player, which has the screen then (`pausemenu.lua`, same rule, same variable).

use std::time::{Duration, Instant};

const AFTER: Duration = Duration::from_secs(300);
/// One press can arrive more than once: a remote's Back both as a key the keyboard mapping does not
/// know and straight from the kernel, and a remote is several devices. What follows the press that
/// woke the screen this closely is that press.
const SAME_PRESS: Duration = Duration::from_millis(300);

/// How long to wait, from `DIM_AFTER_SECS`: `None` (for 0) never dims.
fn limit(setting: Option<&str>) -> Option<Duration> {
    let after = setting.and_then(|s| s.trim().parse().ok()).map_or(AFTER, Duration::from_secs);
    (!after.is_zero()).then_some(after)
}

/// Follows the presses on one screen.
pub struct Idle {
    after: Option<Duration>,
    last: Instant,
    dimmed: bool,
    /// When a press last woke the screen.
    woken: Option<Instant>,
}

impl Idle {
    pub fn new(now: Instant) -> Self {
        Self::after(limit(std::env::var("DIM_AFTER_SECS").ok().as_deref()), now)
    }

    fn after(after: Option<Duration>, now: Instant) -> Self {
        Idle { after, last: now, dimmed: false, woken: None }
    }

    /// A button was pressed. Whether it only wakes the screen, and so must do nothing else.
    pub fn pressed(&mut self, now: Instant) -> bool {
        self.last = now;
        if std::mem::take(&mut self.dimmed) {
            self.woken = Some(now);
        }
        self.woken.is_some_and(|t| now.duration_since(t) < SAME_PRESS)
    }

    /// The viewer was busy elsewhere (a video or game was in front): count from now.
    pub fn back(&mut self, now: Instant) {
        self.last = now;
        self.dimmed = false;
    }

    /// Whether the screen is dimmed now.
    pub fn look(&mut self, now: Instant) -> bool {
        self.dimmed |= self.after.is_some_and(|after| now.duration_since(self.last) >= after);
        self.dimmed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn it_dims_after_five_minutes_without_a_press() {
        let t = Instant::now();
        let mut i = Idle::after(limit(None), t);
        assert!(!i.look(t + ms(299_000)));
        assert!(!i.pressed(t + ms(299_000)), "a press on a lit screen does its job");
        assert!(!i.look(t + ms(598_000)));
        assert!(i.look(t + ms(599_000)));
    }

    #[test]
    fn the_press_that_wakes_it_does_nothing_else() {
        let t = Instant::now();
        let mut i = Idle::after(limit(None), t);
        assert!(i.look(t + ms(300_000)));
        assert!(i.pressed(t + ms(400_000)));
        assert!(!i.look(t + ms(400_000)));
        assert!(i.pressed(t + ms(400_020)), "the same press from another device");
        assert!(!i.pressed(t + ms(400_500)), "the next press");
        assert!(i.look(t + ms(700_500)), "and it dims again");
    }

    #[test]
    fn coming_back_from_a_long_video_starts_the_count_over() {
        let t = Instant::now();
        let mut i = Idle::after(limit(None), t);
        let back = t + ms(7_200_000);
        i.back(back);
        assert!(!i.look(back));
        assert!(!i.pressed(back + ms(1_000)));
        assert!(i.look(back + ms(301_000)));
    }

    #[test]
    fn the_time_can_be_set_or_dimming_switched_off() {
        assert_eq!(limit(Some("20")), Some(Duration::from_secs(20)));
        assert_eq!(limit(Some("soon")), Some(AFTER));
        assert_eq!(limit(Some("0")), None);
        let t = Instant::now();
        assert!(!Idle::after(None, t).look(t + ms(86_400_000)));
    }
}
