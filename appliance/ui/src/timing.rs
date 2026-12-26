//! Load times: how long the viewer waits for the first screen, the cards and a page.
//!
//! Every time is taken in this process, from the button press (or the start) until the frame that
//! shows the result has been drawn, so late or lost log shipping cannot change it. One record per
//! wait, all with the message prefix "load time" and the fields `timing` (what was waited for),
//! `ms` and `slow`; a wait over its budget is a warning.

use std::cell::{Cell, RefCell};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// What the viewer waits for, with the time above which it counts as slow.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Wait {
    /// Process start to the first frame, usually with the cards of the last run.
    FirstScreen,
    /// Process start to the first frame with cards fresh from mediad.
    CardsReady,
    /// One (re)load of the home rows, until they are on the screen.
    Cards,
    /// The same (re)load, or a page or season, until its last picture is there; those off the screen are
    /// decoded after the rows or the page are up. `why` tells which.
    Pictures,
    /// Choosing a show or channel until its page is on the screen; its thumbnails follow (`Pictures`).
    Page,
    /// Changing the season tab until its episodes are on the screen.
    Season,
    /// Opening a row or a game group as a full list.
    FullList,
}

impl Wait {
    fn name(self) -> &'static str {
        match self {
            Wait::FirstScreen => "first_screen",
            Wait::CardsReady => "cards_ready",
            Wait::Cards => "cards",
            Wait::Pictures => "pictures",
            Wait::Page => "page",
            Wait::Season => "season",
            Wait::FullList => "full_list",
        }
    }

    fn budget(self) -> Duration {
        Duration::from_millis(match self {
            Wait::FirstScreen => 3_000,
            Wait::CardsReady | Wait::Pictures => 8_000,
            Wait::Cards => 3_000,
            Wait::Page => 1_500,
            Wait::Season | Wait::FullList => 1_000,
        })
    }
}

/// What a load did: the parts of the wait, to tell a slow mediad from slow pictures.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Load {
    /// Why it ran: "start", "library changed", "playback", or the id of the page or list.
    pub why: String,
    /// "mediad", or "cache" for the listing saved by the last run.
    pub source: &'static str,
    /// Rows on the home screen; 1 for a page or list.
    pub rows: usize,
    pub cards: usize,
    /// Waiting for mediad's listings.
    pub data: Duration,
    /// Fetching and decoding pictures.
    pub art: Duration,
    pub art_fetched: usize,
    pub art_from_disk: usize,
    /// Cards that should have a picture and got none.
    pub art_missing: usize,
}

static START: OnceLock<Instant> = OnceLock::new();

thread_local! {
    /// Waits whose result is set but not yet drawn. Only the UI thread loads and draws.
    static UNDRAWN: RefCell<Vec<(Wait, Instant, Load)>> = const { RefCell::new(Vec::new()) };
    static FIRST_SCREEN: Cell<bool> = const { Cell::new(false) };
    static CARDS_READY: Cell<bool> = const { Cell::new(false) };
}

/// Note the start of the process; call it first thing in `main`.
pub fn start() {
    let _ = START.set(Instant::now());
}

/// The result of a wait that began at `since` has been given to the UI; it counts as shown when the
/// next frame is drawn. Home rows also end the two waits that began at the start.
pub fn loaded(wait: Wait, since: Instant, load: Load) {
    UNDRAWN.with_borrow_mut(|u| {
        if wait == Wait::Cards {
            let begin = START.get().copied().unwrap_or(since);
            if !FIRST_SCREEN.replace(true) {
                u.push((Wait::FirstScreen, begin, load.clone()));
            }
            if load.source == "mediad" && load.rows > 0 && !CARDS_READY.replace(true) {
                u.push((Wait::CardsReady, begin, load.clone()));
            }
        }
        u.push((wait, since, load));
    });
}

/// A frame has been drawn: report every wait it ended.
pub fn drawn() {
    for (wait, since, load) in UNDRAWN.take() {
        report(wait, since.elapsed(), &load);
    }
}

fn ms(d: Duration) -> u64 {
    d.as_millis() as u64
}

fn report(wait: Wait, took: Duration, load: &Load) {
    let slow = took > wait.budget();
    let message = message(wait, took, load, slow);
    // How long the box had been up, to see the boot's share of the wait for the first screen.
    let uptime_ms = uptime_ms(&std::fs::read_to_string("/proc/uptime").unwrap_or_default());
    macro_rules! record {
        ($level:ident) => {
            tracing::$level!(
                timing = wait.name(), ms = ms(took), slow, why = %load.why, source = load.source,
                rows = load.rows, cards = load.cards, data_ms = ms(load.data), art_ms = ms(load.art),
                art_fetched = load.art_fetched, art_from_disk = load.art_from_disk, art_missing = load.art_missing,
                uptime_ms, "{message}"
            )
        };
    }
    if slow {
        record!(warn);
    } else {
        record!(info);
    }
}

/// The numbers are in the text too: the log reader shows messages, not fields.
fn message(wait: Wait, took: Duration, load: &Load, slow: bool) -> String {
    format!(
        "load time: {}{} took {} ms ({} cards from {}, {}: data {} ms, pictures {} ms, {} fetched, {} missing)",
        if slow { "slow " } else { "" },
        wait.name(),
        ms(took),
        load.cards,
        load.source,
        load.why,
        ms(load.data),
        ms(load.art),
        load.art_fetched,
        load.art_missing,
    )
}

/// Milliseconds since the kernel started, from the text of `/proc/uptime`; 0 if unreadable.
fn uptime_ms(text: &str) -> u64 {
    text.split_whitespace().next().and_then(|s| s.parse::<f64>().ok()).map_or(0, |s| (s * 1000.0) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn waiting() -> Vec<Wait> {
        UNDRAWN.with_borrow(|u| u.iter().map(|(w, ..)| *w).collect())
    }

    #[test]
    fn the_start_waits_end_once_and_fresh_cards_are_told_from_cached_ones() {
        let load = |source, rows| Load { source, rows, ..Load::default() };
        loaded(Wait::Cards, Instant::now(), load("cache", 3));
        assert_eq!(waiting(), [Wait::FirstScreen, Wait::Cards]);
        drawn();
        assert_eq!(waiting(), []);
        // mediad answered, but with nothing yet: the cards are not ready.
        loaded(Wait::Cards, Instant::now(), load("mediad", 0));
        assert_eq!(waiting(), [Wait::Cards]);
        drawn();
        loaded(Wait::Cards, Instant::now(), load("mediad", 3));
        assert_eq!(waiting(), [Wait::CardsReady, Wait::Cards]);
        drawn();
        loaded(Wait::Cards, Instant::now(), load("mediad", 3));
        assert_eq!(waiting(), [Wait::Cards]);
    }

    #[test]
    fn the_message_carries_the_numbers() {
        let load = Load { why: "start".into(), source: "mediad", cards: 40, data: Duration::from_millis(120), art: Duration::from_millis(900), art_fetched: 7, art_missing: 1, ..Load::default() };
        assert_eq!(
            message(Wait::Cards, Duration::from_millis(3200), &load, true),
            "load time: slow cards took 3200 ms (40 cards from mediad, start: data 120 ms, pictures 900 ms, 7 fetched, 1 missing)"
        );
    }

    #[test]
    fn uptime_is_read_in_milliseconds() {
        assert_eq!(uptime_ms("37.34 120.10\n"), 37340);
        assert_eq!(uptime_ms(""), 0);
    }
}
