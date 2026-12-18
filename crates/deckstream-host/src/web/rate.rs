//! The browser stream's bitrate. The Deck comes first: it is the controller and a screen held in the hand, while the
//! TV is watched from across the room. Both streams leave the PC over the same radio, so when the Deck's link
//! backs up (a standing queue its own congestion control cannot cut away) or the browser reports loss, the browser's
//! encoder gives up part of its rate, and takes it back slowly once both have been calm for a while.
//!
//! The browser stream had no congestion control at all before: a fixed rate that, on a link that weakened, took
//! airtime from the Deck until the Deck held back a fifth of its frames.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// A Deck feedback window whose smallest queueing delay is at least this saw a standing queue. On a calm link the
/// worst window minimum in five seconds stays below 10 ms.
const STANDING_QUEUE_US: u32 = 20_000;
/// Share of the Deck's windows with a standing queue that makes the browser give way.
const DECK_CONGESTED: f32 = 0.1;
/// Loss the browser reports (receiver reports' fraction lost) that makes it give way.
const LOSS: f64 = 0.02;
/// Each cut keeps this share of the rate; no more than one per `CUT_EVERY`, so that a cut is seen before the next.
const CUT: f32 = 0.7;
const CUT_EVERY: Duration = Duration::from_secs(1);
/// Calm needed before the rate starts to come back, then the share of the full rate regained per `RISE_EVERY`.
const CALM_BEFORE_RISE: Duration = Duration::from_secs(5);
const RISE_EVERY: Duration = Duration::from_secs(1);
const RISE_SHARE: u32 = 16;
/// The least the browser keeps: a share of the full rate, but never below what still looks like a picture.
const FLOOR_SHARE: u32 = 4;
const FLOOR_KBPS: u32 = 1_500;

static DECK_WINDOWS: AtomicU64 = AtomicU64::new(0);
static DECK_QUEUED: AtomicU64 = AtomicU64::new(0);

/// Called for every feedback window from the Deck. `None` (nothing arrived) says nothing about the queue.
pub fn note_deck_feedback(queue_min_us: Option<u32>) {
    if let Some(q) = queue_min_us {
        DECK_WINDOWS.fetch_add(1, Ordering::Relaxed);
        if q >= STANDING_QUEUE_US {
            DECK_QUEUED.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Reads the Deck's windows since the previous read, so that each browser stream keeps its own place.
pub struct DeckLink {
    windows: u64,
    queued: u64,
}

impl DeckLink {
    pub fn new() -> Self {
        Self { windows: DECK_WINDOWS.load(Ordering::Relaxed), queued: DECK_QUEUED.load(Ordering::Relaxed) }
    }

    /// Share of the Deck's windows since the last call that saw a standing queue; `None` without a Deck stream.
    pub fn congested_share(&mut self) -> Option<f32> {
        let (windows, queued) = (DECK_WINDOWS.load(Ordering::Relaxed), DECK_QUEUED.load(Ordering::Relaxed));
        let share = Self::share(windows - self.windows, queued - self.queued);
        (self.windows, self.queued) = (windows, queued);
        share
    }

    fn share(windows: u64, queued: u64) -> Option<f32> {
        (windows > 0).then(|| queued as f32 / windows as f32)
    }
}

/// Why the rate went down, for the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pressure {
    Deck,
    Loss,
}

pub struct BrowserRate {
    max_kbps: u32,
    min_kbps: u32,
    kbps: u32,
    calm_since: Option<Instant>,
    last_change: Option<Instant>,
}

impl BrowserRate {
    pub fn new(max_kbps: u32) -> Self {
        let min_kbps = (max_kbps / FLOOR_SHARE).max(FLOOR_KBPS).min(max_kbps);
        Self { max_kbps, min_kbps, kbps: max_kbps, calm_since: None, last_change: None }
    }

    pub fn kbps(&self) -> u32 {
        self.kbps
    }

    /// What pushes the rate down now, if anything.
    pub fn pressure(deck_congested: Option<f32>, loss: Option<f64>) -> Option<Pressure> {
        if deck_congested.is_some_and(|s| s >= DECK_CONGESTED) {
            Some(Pressure::Deck)
        } else if loss.is_some_and(|l| l >= LOSS) {
            Some(Pressure::Loss)
        } else {
            None
        }
    }

    /// Takes the latest signals; returns the new rate when it changes.
    pub fn update(&mut self, now: Instant, pressure: Option<Pressure>) -> Option<u32> {
        let since_change = self.last_change.map_or(Duration::MAX, |t| now.saturating_duration_since(t));
        let next = if pressure.is_some() {
            self.calm_since = None;
            if since_change < CUT_EVERY {
                return None;
            }
            ((self.kbps as f32 * CUT) as u32).max(self.min_kbps)
        } else {
            let calm = now.saturating_duration_since(*self.calm_since.get_or_insert(now));
            if calm < CALM_BEFORE_RISE || since_change < RISE_EVERY {
                return None;
            }
            (self.kbps + self.max_kbps / RISE_SHARE).min(self.max_kbps)
        };
        if next == self.kbps {
            return None;
        }
        self.kbps = next;
        self.last_change = Some(now);
        Some(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(start: Instant, s: f32) -> Instant {
        start + Duration::from_secs_f32(s)
    }

    #[test]
    fn a_backed_up_deck_takes_rate_from_the_browser_and_calm_gives_it_back() {
        let t0 = Instant::now();
        let mut rate = BrowserRate::new(20_000);
        assert_eq!(rate.update(t0, Some(Pressure::Deck)), Some(14_000));
        // One cut per second: the effect of the last one has to show first.
        assert_eq!(rate.update(secs(t0, 0.5), Some(Pressure::Deck)), None);
        assert_eq!(rate.update(secs(t0, 1.0), Some(Pressure::Deck)), Some(9_800));
        assert_eq!(rate.update(secs(t0, 2.0), Some(Pressure::Loss)), Some(6_860));
        // Never below a quarter of the full rate.
        assert_eq!(rate.update(secs(t0, 3.0), Some(Pressure::Deck)), Some(5_000));
        assert_eq!(rate.update(secs(t0, 4.0), Some(Pressure::Deck)), None);
        // Calm: nothing for five seconds, then a sixteenth of the full rate a second.
        for s in [5.0, 7.0, 9.0] {
            assert_eq!(rate.update(secs(t0, s), None), None, "{s}");
        }
        assert_eq!(rate.update(secs(t0, 10.0), None), Some(6_250));
        assert_eq!(rate.update(secs(t0, 10.5), None), None);
        assert_eq!(rate.update(secs(t0, 11.0), None), Some(7_500));
        // Pressure again restarts the calm.
        assert_eq!(rate.update(secs(t0, 12.0), Some(Pressure::Deck)), Some(5_250));
        assert_eq!(rate.update(secs(t0, 13.0), None), None);
        assert_eq!(rate.update(secs(t0, 17.9), None), None);
        assert_eq!(rate.update(secs(t0, 18.0), None), Some(6_500));
        let mut t = 18.0;
        while rate.kbps() < 20_000 {
            t += 1.0;
            rate.update(secs(t0, t), None);
        }
        assert_eq!(rate.update(secs(t0, t + 1.0), None), None, "stays at the full rate");
    }

    #[test]
    fn pressure_needs_a_tenth_of_the_decks_windows_or_real_loss() {
        assert_eq!(BrowserRate::pressure(None, None), None);
        assert_eq!(BrowserRate::pressure(Some(0.05), Some(0.01)), None);
        assert_eq!(BrowserRate::pressure(Some(0.1), None), Some(Pressure::Deck));
        assert_eq!(BrowserRate::pressure(Some(0.0), Some(0.03)), Some(Pressure::Loss));
    }

    #[test]
    fn deck_windows_count_from_when_the_reader_was_made() {
        // Other tests may feed the counters at the same time; only the share between two reads is checked.
        assert_eq!(DeckLink::share(0, 0), None);
        assert_eq!(DeckLink::share(50, 5), Some(0.1));
        note_deck_feedback(Some(STANDING_QUEUE_US));
        let mut deck = DeckLink::new();
        note_deck_feedback(Some(STANDING_QUEUE_US));
        note_deck_feedback(Some(1_000));
        note_deck_feedback(None);
        assert_eq!(deck.congested_share(), Some(0.5));
        assert_eq!(deck.congested_share(), None);
    }

    #[test]
    fn small_full_rates_keep_a_floor_that_still_shows_a_picture() {
        let t0 = Instant::now();
        let mut rate = BrowserRate::new(2_000);
        assert_eq!(rate.update(t0, Some(Pressure::Deck)), Some(1_500));
        assert_eq!(rate.update(secs(t0, 1.0), Some(Pressure::Deck)), None);
        let mut tiny = BrowserRate::new(1_000);
        assert_eq!(tiny.update(t0, Some(Pressure::Deck)), None, "the floor never exceeds the full rate");
    }
}
