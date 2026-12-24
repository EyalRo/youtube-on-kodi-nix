//! Whether the library can be used yet.
//!
//! The UI is on the screen some seconds before the library: mediad starts only once the NAS is
//! mounted, which waits for the network, and the NAS itself may be off. Until mediad answers, the
//! home screen says so and does not try to open or play anything.

use std::time::{Duration, Instant};

/// How long to call it loading before saying that something is wrong.
const PATIENCE: Duration = Duration::from_secs(45);
/// How long an empty answer counts as "still scanning": a first scan of the library takes a while.
const FIRST_SCAN: Duration = Duration::from_secs(180);

/// Values of `library-state` in app.slint.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum State {
    Ready = 0,
    Loading = 1,
    /// Still nothing after `PATIENCE`.
    Unreachable = 2,
}

/// Follows the library through mediad's answers.
pub struct Library {
    /// Since when it has been unusable; `None` while it is ready.
    waiting: Option<Instant>,
    /// It has been ready before, so an empty answer is no longer a first scan.
    settled: bool,
}

impl Library {
    pub fn new(now: Instant) -> Self {
        Library { waiting: Some(now), settled: false }
    }

    /// Take in one look at mediad: `titles` is whether it listed any, `None` if it did not answer.
    pub fn seen(&mut self, titles: Option<bool>, now: Instant) -> State {
        let waited = now.duration_since(*self.waiting.get_or_insert(now));
        match titles {
            Some(true) => self.ready(),
            // An empty library that stays empty is what there is.
            Some(false) if self.settled || waited >= FIRST_SCAN => self.ready(),
            Some(false) => State::Loading,
            None if waited < PATIENCE => State::Loading,
            None => State::Unreachable,
        }
    }

    fn ready(&mut self) -> State {
        self.waiting = None;
        self.settled = true;
        State::Ready
    }

    /// When to look again: often while the viewer waits, now and then for changes afterwards.
    pub fn next_look(state: State) -> Duration {
        match state {
            State::Ready => Duration::from_secs(10),
            State::Loading => Duration::from_millis(500),
            State::Unreachable => Duration::from_secs(2),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_loads_until_mediad_lists_titles() {
        let t = Instant::now();
        let mut l = Library::new(t);
        assert_eq!(l.seen(None, t), State::Loading);
        assert_eq!(l.seen(None, t + Duration::from_secs(44)), State::Loading);
        assert_eq!(l.seen(None, t + Duration::from_secs(45)), State::Unreachable);
        assert_eq!(l.seen(Some(false), t + Duration::from_secs(50)), State::Loading);
        assert_eq!(l.seen(Some(true), t + Duration::from_secs(60)), State::Ready);
    }

    #[test]
    fn losing_mediad_later_starts_a_new_wait() {
        let t = Instant::now();
        let mut l = Library::new(t);
        assert_eq!(l.seen(Some(true), t), State::Ready);
        let gone = t + Duration::from_secs(3600);
        assert_eq!(l.seen(None, gone), State::Loading);
        assert_eq!(l.seen(None, gone + Duration::from_secs(45)), State::Unreachable);
        assert_eq!(l.seen(Some(true), gone + Duration::from_secs(46)), State::Ready);
    }

    #[test]
    fn a_library_that_stays_empty_is_shown_as_it_is() {
        let t = Instant::now();
        let mut l = Library::new(t);
        assert_eq!(l.seen(Some(false), t + Duration::from_secs(179)), State::Loading);
        assert_eq!(l.seen(Some(false), t + Duration::from_secs(180)), State::Ready);
        assert_eq!(l.seen(Some(false), t + Duration::from_secs(190)), State::Ready);
    }
}
