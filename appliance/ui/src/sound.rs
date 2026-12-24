//! The tick that sounds when the focus moves.
//!
//! A TV takes a second or so to unmute when an HDMI sound stream starts, so a stream opened for each
//! 30 ms tick lost the first ones. The home screen therefore keeps one stream open and sends
//! (near) silence between ticks. The device can only be opened once, so it is let go before a player
//! starts (`release`) and taken again afterwards (`resume`).

use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::mpsc::{Receiver, RecvTimeoutError, sync_channel};
use std::time::{Duration, Instant};

const RATE: u32 = 44_100;
/// How much sound is queued at most: the delay between a press and its tick.
const BUFFER_US: u32 = 60_000;
const PERIOD_US: u32 = 15_000;
/// How long to wait before trying a device again that could not be opened or failed; doubled at each
/// failure up to the second value (ALSA prints several lines about each).
const RETRY: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(60);

/// A player has, or is about to get, the sound device.
static RELEASED: AtomicBool = AtomicBool::new(false);
/// The open stream belongs to this process.
static HELD: AtomicBool = AtomicBool::new(false);

/// Let go of the sound device; returns once it is closed (or after half a second, with a warning).
pub fn release() {
    RELEASED.store(true, SeqCst);
    let asked = Instant::now();
    while HELD.load(SeqCst) {
        if asked.elapsed() > Duration::from_millis(500) {
            tracing::warn!("the sound device is still open; the player may have no sound");
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The player is done with the sound device.
pub fn resume() {
    RELEASED.store(false, SeqCst);
}

/// A 30 ms decaying 1.8 kHz blip as 16-bit mono samples, so there is no sound asset to ship.
fn tick_samples() -> Vec<i16> {
    let n = RATE as usize * 30 / 1000;
    (0..n)
        .map(|i| {
            let t = i as f32 / RATE as f32;
            let s = (t * 1800.0 * std::f32::consts::TAU).sin() * (-t * 150.0).exp() * 0.2;
            (s * i16::MAX as f32) as i16
        })
        .collect()
}

/// What the stream carries: a tick when one is due, silence otherwise.
struct Mix {
    tick: Vec<i16>,
    /// The next sample of the tick being played; `tick.len()` when none is.
    at: usize,
    odd: bool,
}

impl Mix {
    fn new() -> Self {
        let tick = tick_samples();
        Mix { at: tick.len(), tick, odd: false }
    }

    /// Start a tick, unless one is still playing: holding a direction cannot pile them up.
    fn start(&mut self) {
        if self.at >= self.tick.len() {
            self.at = 0;
        }
    }

    fn fill(&mut self, out: &mut [i16]) {
        for s in out {
            *s = match self.tick.get(self.at) {
                Some(&t) => {
                    self.at += 1;
                    t
                }
                // The smallest step there is, far below hearing: some sets mute on pure zeros.
                None => {
                    self.odd = !self.odd;
                    self.odd as i16
                }
            };
        }
    }
}

/// Opens the device; returns it with its period in frames.
fn open(device: &str, buffered: bool) -> Result<(alsa::PCM, usize), alsa::Error> {
    use alsa::pcm::{Access, Format, HwParams};
    let pcm = alsa::PCM::new(device, alsa::Direction::Playback, false)?;
    let period = {
        let hw = HwParams::any(&pcm)?;
        hw.set_channels(1)?;
        hw.set_rate(RATE, alsa::ValueOr::Nearest)?;
        hw.set_format(Format::s16())?;
        hw.set_access(Access::RWInterleaved)?;
        if buffered {
            hw.set_buffer_time_near(BUFFER_US, alsa::ValueOr::Nearest)?;
            hw.set_period_time_near(PERIOD_US, alsa::ValueOr::Nearest)?;
        }
        pcm.hw_params(&hw)?;
        hw.get_period_size()?
    };
    Ok((pcm, period.max(1) as usize))
}

/// Plays the tick straight to ALSA (`UI_TICK_DEVICE`, default "default") from a thread of its own;
/// `UI_TICK=off` silences it. With `keep_open` the stream stays open between ticks; without, it is
/// opened for each one, for a screen shown over a running player.
pub fn tick_player(keep_open: bool) -> Option<impl FnMut()> {
    if std::env::var("UI_TICK").is_ok_and(|v| v == "off") {
        return None;
    }
    let device = std::env::var("UI_TICK_DEVICE").unwrap_or_else(|_| "default".into());
    let (tx, rx) = sync_channel::<()>(1);
    std::thread::spawn(move || if keep_open { stream(&device, &rx) } else { one_by_one(&device, &rx) });
    Some(move || {
        let _ = tx.try_send(());
    })
}

/// Warn about a failure once, not at every try.
fn warn_once(warned: &mut bool, device: &str, e: &alsa::Error) {
    if !std::mem::replace(warned, true) {
        tracing::warn!(%device, error = %e, "cannot use the sound device for the tick");
    }
}

fn stream(device: &str, ticks: &Receiver<()>) {
    let mut warned = false;
    let mut retry = RETRY;
    loop {
        // HELD first, then RELEASED: `release` sets RELEASED first, so one of the two sees the other.
        HELD.store(true, SeqCst);
        if !RELEASED.load(SeqCst) {
            match play_until_released(device, ticks, &mut warned) {
                Ok(()) => {
                    tracing::info!("sound device released");
                    retry = RETRY;
                }
                Err(e) => {
                    warn_once(&mut warned, device, &e);
                    retry = (retry * 2).min(RETRY_MAX);
                }
            }
        }
        HELD.store(false, SeqCst);
        // Ticks nobody can hear are dropped, not saved up.
        let again = Instant::now() + if RELEASED.load(SeqCst) { Duration::from_millis(50) } else { retry };
        while let Some(left) = again.checked_duration_since(Instant::now()) {
            if let Err(RecvTimeoutError::Disconnected) = ticks.recv_timeout(left) {
                return;
            }
        }
    }
}

fn play_until_released(device: &str, ticks: &Receiver<()>, warned: &mut bool) -> Result<(), alsa::Error> {
    let (pcm, period) = open(device, true)?;
    let io = pcm.io_i16()?;
    tracing::info!(%device, period, "sound device open");
    *warned = false;
    let (mut mix, mut chunk) = (Mix::new(), vec![0i16; period]);
    while !RELEASED.load(SeqCst) {
        if ticks.try_recv().is_ok() {
            mix.start();
        }
        mix.fill(&mut chunk);
        let mut rest = &chunk[..];
        while !rest.is_empty() {
            match io.writei(rest) {
                Ok(n) => rest = &rest[n..],
                // The machine was busy and the stream ran dry: go on.
                Err(e) => pcm.try_recover(e, true)?,
            }
        }
    }
    // Dropping what is queued closes the device at once.
    pcm.drop()
}

fn one_by_one(device: &str, ticks: &Receiver<()>) {
    let samples = tick_samples();
    let mut warned = false;
    for () in ticks {
        let played = open(device, false).and_then(|(pcm, _)| {
            pcm.io_i16()?.writei(&samples)?;
            pcm.drain()
        });
        if let Err(e) = played {
            warn_once(&mut warned, device, &e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loud(s: &[i16]) -> bool {
        s.iter().any(|v| v.abs() > 100)
    }

    #[test]
    fn silence_until_a_tick_and_after_it() {
        let (mut mix, mut buf) = (Mix::new(), vec![0; 661]);
        mix.fill(&mut buf);
        assert!(!loud(&buf) && buf.iter().any(|v| *v != 0));
        mix.start();
        mix.fill(&mut buf);
        assert!(loud(&buf));
        // A press during the tick does not start it over: it ends after its 30 ms.
        mix.start();
        mix.fill(&mut buf);
        mix.fill(&mut buf);
        mix.fill(&mut buf);
        assert!(!loud(&buf));
        mix.start();
        mix.fill(&mut buf);
        assert!(loud(&buf));
    }

    // "null" is ALSA's built-in sink, so this runs without a sound card.
    #[test]
    fn the_device_is_let_go_for_a_player_and_taken_again() {
        let wait = |want: bool| {
            let t = Instant::now();
            while HELD.load(SeqCst) != want {
                assert!(t.elapsed() < Duration::from_secs(5), "HELD never became {want}");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let (_tx, rx) = sync_channel::<()>(1);
        std::thread::spawn(move || stream("null", &rx));
        wait(true);
        release();
        assert!(!HELD.load(SeqCst));
        std::thread::sleep(Duration::from_millis(200));
        assert!(!HELD.load(SeqCst));
        resume();
        wait(true);
        release();
    }
}
