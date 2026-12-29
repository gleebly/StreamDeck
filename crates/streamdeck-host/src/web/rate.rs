//! The browser stream's bitrate. The Deck comes first: it is the controller and a screen held in the hand, while the
//! TV is watched from across the room. Both streams leave the PC over the same radio, so when the Deck's link
//! backs up or the browser sees loss, sustained RTT inflation or freezes, the browser's encoder gives up part of
//! its rate and takes it back slowly once both have been calm for a while.
//!
//! The browser stream had no congestion control at all before: a fixed rate that, on a link that weakened, took
//! airtime from the Deck until the Deck held back a fifth of its frames.

use super::{protocol::BrowserStats, quality::HostStats};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// A Deck feedback window whose smallest queueing delay is at least this saw a standing queue. On a calm link the
/// worst window minimum in five seconds stays below 10 ms.
const STANDING_QUEUE_US: u32 = 20_000;
/// Share of the Deck's windows with a standing queue that makes the browser give way.
const DECK_CONGESTED: f32 = 0.1;
/// Loss the browser reports (the share of the picture's packets its receiver reports count as lost since the previous
/// statistics) that makes it give way.
const LOSS: f64 = 0.03;
/// Statistics come once a second; older ones say nothing about the link now.
const STATS_STALE: Duration = Duration::from_millis(2_500);
/// A `bitrate` property change costs a keyframe on VA encoders: at most one per this.
const PROPERTY_EVERY: Duration = Duration::from_secs(5);
/// Each cut keeps this share of the rate; no more than one per `CUT_EVERY`, so that a cut is seen before the next.
const CUT: f32 = 0.7;
const CUT_EVERY: Duration = Duration::from_secs(1);
/// Calm needed before the rate starts to come back, then the share of the full rate regained per `RISE_EVERY`.
const CALM_BEFORE_RISE: Duration = Duration::from_secs(3);
const RISE_EVERY: Duration = Duration::from_secs(1);
const RISE_SHARE: u32 = 10;
/// The least the browser keeps: a share of the full rate, but never below what still looks like a picture.
const FLOOR_SHARE: u32 = 5;
const FLOOR_KBPS: u32 = 1_000;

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

/// The browser's loss for each rate tick, from the counters of two consecutive webrtcbin replies.
#[derive(Default)]
pub struct BrowserLoss {
    previous: Option<(Instant, HostStats)>,
}

impl BrowserLoss {
    /// `reply` is the statistics reply that arrived since the last call, if any, with when it came. `None` (no
    /// signal) without a new reply, for a stale one, or for one that follows the previous after a long gap.
    pub fn take(&mut self, now: Instant, reply: Option<(Instant, HostStats)>) -> Option<f64> {
        let (at, host) = reply?;
        let (then, before) = self.previous.replace((at, host))?;
        if now.saturating_duration_since(at) > STATS_STALE || at.saturating_duration_since(then) > STATS_STALE {
            return None;
        }
        host.loss_since(&before)
    }
}

/// A rolling RTT baseline built from the minimum in each of the last four five-second buckets.
#[derive(Default)]
pub struct BrowserRttQueue {
    epoch: Option<Instant>,
    buckets: [Option<(u64, f64)>; 4],
    inflated_last_tick: bool,
}

impl BrowserRttQueue {
    pub fn rtt_ms(now: Instant, reply: Option<(Instant, HostStats)>) -> Option<f64> {
        let (at, stats) = reply?;
        let rtt_ms = stats.rtt_s? * 1_000.0;
        (now.saturating_duration_since(at) <= STATS_STALE && rtt_ms.is_finite() && rtt_ms >= 0.0)
            .then_some(rtt_ms)
    }

    pub fn observe(&mut self, now: Instant, rtt_ms: Option<f64>) -> bool {
        let Some(rtt_ms) = rtt_ms else {
            self.inflated_last_tick = false;
            return false;
        };
        let bucket = now.saturating_duration_since(*self.epoch.get_or_insert(now)).as_secs() / 5;
        let count = self.buckets.len() as u64;
        let slot = &mut self.buckets[(bucket % count) as usize];
        let minimum = slot.filter(|(index, _)| *index == bucket)
            .map_or(rtt_ms, |(_, previous)| previous.min(rtt_ms));
        *slot = Some((bucket, minimum));
        let baseline = self.buckets.iter().flatten()
            .filter(|(index, _)| bucket.saturating_sub(*index) < count)
            .map(|&(_, minimum)| minimum)
            .fold(rtt_ms, f64::min);
        let inflated = rtt_ms - baseline >= 35.0;
        inflated & std::mem::replace(&mut self.inflated_last_tick, inflated)
    }
}

/// Each fresh browser counter report contributes at most one freeze signal.
#[derive(Default)]
pub struct BrowserFreezeTracker {
    previous: Option<BrowserStats>,
}

impl BrowserFreezeTracker {
    pub fn observe(&mut self, stats: Option<BrowserStats>) -> bool {
        let Some(stats) = stats else { return false };
        let Some(previous) = self.previous.replace(stats) else { return false };
        stats.freezes > previous.freezes
            || (stats.dropped.saturating_sub(previous.dropped) >= 4
                && stats.decoded.saturating_sub(previous.decoded) >= 15)
    }
}

/// For encoders that `va_live` cannot retarget: their `bitrate` property, which costs a keyframe, changes at most once
/// per `PROPERTY_EVERY`, to the newest target.
#[derive(Default)]
pub struct PropertyRate {
    target: Option<u32>,
    set_at: Option<Instant>,
}

impl PropertyRate {
    pub fn want(&mut self, kbps: u32) {
        self.target = Some(kbps);
    }

    /// The live path took over: nothing is left to set.
    pub fn cancel(&mut self) {
        self.target = None;
    }

    /// The rate to set now, if one is waiting and the last change is long enough ago.
    pub fn due(&mut self, now: Instant) -> Option<u32> {
        if self.set_at.is_some_and(|at| now.saturating_duration_since(at) < PROPERTY_EVERY) {
            return None;
        }
        let kbps = self.target.take()?;
        self.set_at = Some(now);
        Some(kbps)
    }
}

/// Why the rate went down, for the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pressure {
    Deck,
    Loss,
    RttQueue,
    Freeze,
}

impl Pressure {
    pub fn code(self) -> u8 {
        match self {
            Self::Deck => 1,
            Self::Loss => 2,
            Self::RttQueue => 3,
            Self::Freeze => 4,
        }
    }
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

    pub fn max_kbps(&self) -> u32 {
        self.max_kbps
    }

    /// Updates the user's chosen bitrate ceiling live and resets the floor and calm timer.
    pub fn set_max_kbps(&mut self, max_kbps: u32, now: Instant) -> Option<u32> {
        self.max_kbps = max_kbps;
        self.min_kbps = (max_kbps / FLOOR_SHARE).max(FLOOR_KBPS).min(max_kbps);
        self.calm_since = None;
        self.last_change = Some(now);
        if self.kbps == max_kbps {
            return None;
        }
        self.kbps = max_kbps;
        Some(max_kbps)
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

    pub fn pressure_extended(
        deck_congested: Option<f32>,
        loss: Option<f64>,
        rtt_congested: bool,
        freeze_burst: bool,
    ) -> Option<Pressure> {
        Self::pressure(deck_congested, loss)
            .or(rtt_congested.then_some(Pressure::RttQueue))
            .or(freeze_burst.then_some(Pressure::Freeze))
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
        // Never below a fifth of the full rate.
        assert_eq!(rate.update(secs(t0, 3.0), Some(Pressure::Deck)), Some(4_802));
        assert_eq!(rate.update(secs(t0, 4.0), Some(Pressure::Deck)), Some(4_000));
        // Calm: nothing for three seconds, then a tenth of the full rate a second.
        for s in [5.0, 7.0] {
            assert_eq!(rate.update(secs(t0, s), None), None, "{s}");
        }
        assert_eq!(rate.update(secs(t0, 8.0), None), Some(6_000));
        assert_eq!(rate.update(secs(t0, 8.5), None), None);
        assert_eq!(rate.update(secs(t0, 9.0), None), Some(8_000));
        // Pressure again restarts the calm.
        assert_eq!(rate.update(secs(t0, 10.0), Some(Pressure::Deck)), Some(5_600));
        assert_eq!(rate.update(secs(t0, 11.0), None), None);
        assert_eq!(rate.update(secs(t0, 13.9), None), None);
        assert_eq!(rate.update(secs(t0, 14.0), None), Some(7_600));
        let mut t = 14.0;
        while rate.kbps() < 20_000 {
            t += 1.0;
            rate.update(secs(t0, t), None);
        }
        assert_eq!(rate.update(secs(t0, t + 1.0), None), None, "stays at the full rate");
    }

    #[test]
    fn pressure_needs_a_tenth_of_the_decks_windows_or_real_loss() {
        assert_eq!(BrowserRate::pressure(None, None), None);
        assert_eq!(BrowserRate::pressure(Some(0.05), Some(0.02)), None);
        assert_eq!(BrowserRate::pressure(Some(0.1), None), Some(Pressure::Deck));
        assert_eq!(BrowserRate::pressure(Some(0.0), Some(0.03)), Some(Pressure::Loss));
    }

    #[test]
    fn set_max_kbps_updates_ceiling_floor_and_responds_to_deck_pressure() {
        let t0 = Instant::now();
        let mut rate = BrowserRate::new(20_000);
        assert_eq!(rate.max_kbps(), 20_000);
        assert_eq!(rate.set_max_kbps(20_000, t0), None);
        assert_eq!(rate.set_max_kbps(50_000, secs(t0, 1.0)), Some(50_000));
        assert_eq!((rate.kbps(), rate.max_kbps()), (50_000, 50_000));
        assert_eq!(rate.update(secs(t0, 2.0), Some(Pressure::Deck)), Some(35_000));
        assert_eq!(rate.set_max_kbps(12_000, secs(t0, 3.0)), Some(12_000));
        assert_eq!((rate.kbps(), rate.max_kbps()), (12_000, 12_000));
        // Floor follows the new ceiling (12_000 / 5 = 2_400).
        let mut t = 4.0;
        for _ in 0..8 {
            rate.update(secs(t0, t), Some(Pressure::Deck));
            t += 1.0;
        }
        assert_eq!(rate.kbps(), 2_400);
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

    fn reply(packets: u64, lost: i64) -> HostStats {
        HostStats { media_ssrc: Some(1), media_packets_sent: packets, packets_lost: Some(lost), ..HostStats::default() }
    }

    #[test]
    fn loss_counts_each_receiver_report_once_and_goes_quiet_without_replies() {
        let t0 = Instant::now();
        let mut loss = BrowserLoss::default();
        assert_eq!(loss.take(t0, Some((t0, reply(1_000, 10)))), None, "the first reply only sets the baseline");
        assert_eq!(loss.take(secs(t0, 1.0), Some((secs(t0, 1.0), reply(2_000, 40)))), Some(0.03));
        // The next reply carries the same receiver report: no second cut from it.
        assert_eq!(loss.take(secs(t0, 2.0), Some((secs(t0, 2.0), reply(3_000, 40)))), Some(0.0));
        // No reply this tick, then none for long: no signal, rather than the old loss forever.
        assert_eq!(loss.take(secs(t0, 3.0), None), None);
        assert_eq!(loss.take(secs(t0, 9.0), None), None);
        // A reply after the gap starts over; one that waited too long before it was read says nothing either.
        assert_eq!(loss.take(secs(t0, 10.0), Some((secs(t0, 10.0), reply(9_000, 400)))), None);
        assert_eq!(loss.take(secs(t0, 11.0), Some((secs(t0, 11.0), reply(10_000, 420)))), Some(0.02));
        assert_eq!(loss.take(secs(t0, 15.0), Some((secs(t0, 12.0), reply(11_000, 500)))), None);
        // webrtcbin starting its counters over: no signal, not a huge negative or positive share.
        assert_eq!(loss.take(secs(t0, 13.0), Some((secs(t0, 13.0), reply(12_000, 500)))), Some(0.0));
        assert_eq!(loss.take(secs(t0, 14.0), Some((secs(t0, 14.0), reply(50, 0)))), None);
        assert_eq!(loss.take(secs(t0, 15.0), Some((secs(t0, 15.0), reply(1_050, 30)))), Some(0.03));
    }

    #[test]
    fn property_changes_wait_five_seconds_and_take_the_newest_target() {
        let t0 = Instant::now();
        let mut property = PropertyRate::default();
        assert_eq!(property.due(t0), None, "nothing wanted");
        property.want(14_000);
        assert_eq!(property.due(t0), Some(14_000), "the first change goes at once");
        assert_eq!(property.due(t0), None);
        property.want(9_800);
        assert_eq!(property.due(secs(t0, 1.0)), None);
        property.want(6_860);
        assert_eq!(property.due(secs(t0, 4.9)), None);
        assert_eq!(property.due(secs(t0, 5.0)), Some(6_860));
        property.want(5_000);
        property.cancel();
        assert_eq!(property.due(secs(t0, 20.0)), None, "the live path took over");
    }

    #[test]
    fn small_full_rates_keep_a_floor_that_still_shows_a_picture() {
        let t0 = Instant::now();
        let mut rate = BrowserRate::new(2_000);
        assert_eq!(rate.update(t0, Some(Pressure::Deck)), Some(1_400));
        assert_eq!(rate.update(secs(t0, 1.0), Some(Pressure::Deck)), Some(1_000));
        assert_eq!(rate.update(secs(t0, 2.0), Some(Pressure::Deck)), None);
        let mut tiny = BrowserRate::new(1_000);
        assert_eq!(tiny.update(t0, Some(Pressure::Deck)), None, "the floor never exceeds the full rate");
    }

    #[test]
    fn rtt_queue_needs_two_ticks_and_ages_out_its_baseline() {
        let start = Instant::now();
        let mut queue = BrowserRttQueue::default();
        for (second, ms, congested) in [
            (0.0, Some(10.0), false),
            (1.0, Some(44.0), false),
            (2.0, Some(45.0), false),
            (3.0, None, false),
            (4.0, Some(45.0), false),
            (5.0, Some(46.0), true),
            (19.0, Some(46.0), true),
            (20.0, Some(46.0), false),
        ] {
            assert_eq!(queue.observe(secs(start, second), ms), congested);
        }
        assert_eq!(BrowserRate::pressure_extended(None, None, true, false), Some(Pressure::RttQueue));
    }

    #[test]
    fn freeze_pressure_uses_deltas_and_checks_decoded_frames_for_drops() {
        let mut tracker = BrowserFreezeTracker::default();
        let mut stats = BrowserStats { decoded: 100, dropped: 4, freezes: 1, ..BrowserStats::default() };
        assert!(!tracker.observe(Some(stats)));
        stats.decoded += 14;
        stats.dropped += 4;
        assert!(!tracker.observe(Some(stats)));
        stats.decoded += 15;
        stats.dropped += 4;
        assert!(tracker.observe(Some(stats)));
        assert!(!tracker.observe(Some(stats)));
        stats.freezes += 1;
        assert!(tracker.observe(Some(stats)));
        assert!(!tracker.observe(None));
        assert_eq!(BrowserRate::pressure_extended(None, None, false, true), Some(Pressure::Freeze));
        assert_eq!([Pressure::Deck, Pressure::Loss, Pressure::RttQueue, Pressure::Freeze].map(Pressure::code), [1, 2, 3, 4]);
    }
}
