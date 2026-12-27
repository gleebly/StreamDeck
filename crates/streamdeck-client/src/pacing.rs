//! Shows frames at an even pace.
//!
//! Two things disturb it, and either turns into a refresh that repeats a frame followed by one that skips one:
//!
//! - The host's rhythm. A 120 Hz monitor streamed at 90 fps yields frames 8, 8 and 17 ms apart, every time.
//!   That is predictable, so it is fully absorbed by scheduling against an evenly ticking copy of the send times.
//!   A game slower than the stream needs none of this: its frames are too far apart to share a refresh, and holding
//!   them for the ticks of a faster clock makes them late and less even.
//! - Network jitter. Covering all of it would mean waiting for every stall, so only most of the recent lateness
//!   is. A clean link pays next to nothing.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

const HISTORY: usize = 90;
/// Per frame: lets the clock baseline follow drift and a move to a slower path quickly.
const BASELINE_CREEP_US: f64 = 25.0;
/// How strongly the even timeline is pulled towards the actual send times.
const GRID_GAIN: f64 = 0.02;
/// Per frame: how fast the share of crowded frames (closer together than a refresh) and the spacing follow the game.
const CROWDED_GAIN: f64 = 0.02;
/// The even timeline starts when more than this share is crowded, or when frames come less than `FULL_RATE_ON` periods
/// apart on average, as from a game at the full rate. It stops below both of the other values.
const CROWDED_ON: f64 = 0.1;
const CROWDED_OFF: f64 = 0.05;
const FULL_RATE_ON: f64 = 1.08;
const FULL_RATE_OFF: f64 = 1.2;

/// A delay that covers a given share of recent lateness.
struct Hold {
    recent: VecDeque<f64>,
    covered: f64,
    max_us: f64,
    us: f64,
}

impl Hold {
    fn new(covered: f64, max_us: f64) -> Self {
        Self { recent: VecDeque::with_capacity(HISTORY), covered, max_us, us: 0.0 }
    }

    fn update(&mut self, late_us: f64) -> f64 {
        if self.recent.len() == HISTORY {
            self.recent.pop_front();
        }
        self.recent.push_back(late_us);
        // Only one order statistic is needed: select it on the stack instead of sorting a fresh copy every frame.
        let mut buf = [0.0f64; HISTORY];
        let n = self.recent.len();
        for (slot, &v) in buf.iter_mut().zip(&self.recent) {
            *slot = v;
        }
        let idx = ((n - 1) as f64 * self.covered) as usize;
        let (_, &mut nth, _) = buf[..n].select_nth_unstable_by(idx, f64::total_cmp);
        let max_us = if self.max_us == 5_000.0 && nth > 5_000.0 {
            16_000.0
        } else {
            self.max_us
        };
        let want = nth.clamp(0.0, max_us);
        // Widen promptly, narrow briskly enough that transient spikes clear in ~1 s instead of lingering 5+ s.
        self.us += (want - self.us) * if want > self.us { 0.2 } else { 0.05 };
        self.us
    }
}

pub struct Playout {
    epoch: Instant,
    period_us: f64,
    /// Last raw 32-bit host timestamp, the same unwrapped, and its place on the even timeline.
    last: Option<(u32, f64, f64)>,
    /// Local minus host clock for the fastest recent frame.
    baseline: f64,
    /// Smoothed share of frames sent less than a period after the one before.
    crowded: f64,
    /// Smoothed time between frames, in periods.
    spacing: f64,
    /// Frames are shown on the even timeline rather than as they were sent.
    even_pace: bool,
    rhythm: Hold,
    jitter: Hold,
}

impl Playout {
    pub fn new(now: Instant, fps: u16) -> Self {
        Self {
            epoch: now,
            period_us: 1e6 / f64::from(fps.max(24)),
            last: None,
            baseline: f64::MAX,
            crowded: 0.0,
            spacing: FULL_RATE_OFF,
            even_pace: false,
            rhythm: Hold::new(0.96, 7_000.0),
            jitter: Hold::new(0.8, 5_000.0),
        }
    }

    /// When to show a frame that was sent at `send_time_us` and is ready to be drawn at `ready`.
    pub fn due(&mut self, send_time_us: u32, ready: Instant) -> Instant {
        let (sent, even) = match self.last {
            None => (0.0, 0.0),
            Some((raw, sent, even)) => {
                let gap = f64::from(send_time_us.wrapping_sub(raw) as i32);
                let sent = sent + gap;
                let crowded = if gap < self.period_us * 0.9 { 1.0 } else { 0.0 };
                self.crowded += (crowded - self.crowded) * CROWDED_GAIN;
                self.spacing += ((gap / self.period_us).clamp(0.0, 3.0) - self.spacing) * CROWDED_GAIN;
                self.even_pace = if self.even_pace {
                    self.crowded > CROWDED_OFF || self.spacing < FULL_RATE_OFF
                } else {
                    self.crowded > CROWDED_ON || self.spacing < FULL_RATE_ON
                };
                if !self.even_pace || (sent - even).abs() > 60_000.0 {
                    (sent, sent) // slow enough as it is, or a pause: start over
                } else {
                    let tick = even + self.period_us * ((sent - even) / self.period_us).round().max(1.0);
                    (sent, tick + GRID_GAIN * (sent - tick))
                }
            }
        };
        self.last = Some((send_time_us, sent, even));

        let ready_us = ready.saturating_duration_since(self.epoch).as_secs_f64() * 1e6;
        self.baseline = (self.baseline + BASELINE_CREEP_US).min(ready_us - sent);
        let hold = self.rhythm.update(sent - even) + self.jitter.update(ready_us - sent - self.baseline);
        let max_wait_us = if self.jitter.us > 5_000.0 { 24_000.0 } else { 14_000.0 };
        let wait_us = (even + self.baseline + hold - ready_us).clamp(0.0, max_wait_us);
        ready + Duration::from_micros(wait_us as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn play(delay_ms: impl Fn(u64) -> f64, first_send_us: u32) -> Vec<(f64, f64)> {
        play_from(|i| i * 11_111, delay_ms, first_send_us)
    }

    /// Feeds frames with the given send times and delays; returns (hold added, display interval) in ms per frame.
    fn play_from(
        sent_us: impl Fn(u64) -> u64,
        delay_ms: impl Fn(u64) -> f64,
        first_send_us: u32,
    ) -> Vec<(f64, f64)> {
        let t0 = Instant::now();
        let mut playout = Playout::new(t0, 90);
        let mut last = t0;
        (0..900u64)
            .map(|i| {
                let sent = sent_us(i);
                let ready = t0 + Duration::from_micros(sent + 5_000 + (delay_ms(i) * 1000.0) as u64);
                let due = playout.due(first_send_us.wrapping_add(sent as u32), ready);
                let interval = (due - last).as_secs_f64() * 1000.0;
                last = due;
                ((due - ready).as_secs_f64() * 1000.0, interval)
            })
            .collect()
    }

    #[test]
    fn steady_stream_is_not_delayed() {
        assert!(play(|_| 0.0, 0).iter().all(|f| f.0 < 0.05));
    }

    #[test]
    fn jitter_is_evened_out() {
        // Every other frame 4 ms late: 7/15 ms intervals on arrival.
        let shown = play(|i| if i % 2 == 0 { 4.0 } else { 0.0 }, u32::MAX - 2_000_000);
        assert!(shown[200..].iter().all(|f| (f.1 - 11.111).abs() < 0.3), "{:?}", &shown[200..204]);
    }

    #[test]
    fn a_120_hz_monitor_streams_evenly_at_90() {
        // Three of every four refreshes: 8.3 / 8.3 / 16.7 ms apart.
        let shown = play_from(|i| (i / 3 * 4 + i % 3) * 25_000 / 3, |_| 0.0, 0);
        assert!(shown[300..].iter().all(|f| (f.1 - 11.111).abs() < 0.4), "{:?}", &shown[300..306]);
        assert!(shown[300..].iter().all(|f| f.0 < 6.0));
    }

    #[test]
    fn stalls_do_not_add_lasting_delay() {
        // One 40 ms stall per second, draining over four frames.
        let shown = play(|i| [40.0, 29.0, 18.0, 7.0].get(i as usize % 90).copied().unwrap_or(0.0), 0);
        assert!(shown[200..].iter().all(|f| f.0 < 0.5));
    }

    /// The selected percentile is the one a full sort of the window gives, including before the window fills.
    #[test]
    fn hold_picks_the_same_percentile_as_a_sort() {
        let mut hold = Hold::new(0.96, f64::MAX);
        let mut reference = Hold::new(0.96, f64::MAX);
        let mut seed = 0x2545_f491_u64;
        for i in 0..(HISTORY * 3) {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            // Negative values and repeats included.
            let late = (seed >> 40) as f64 % 20_000.0 - 5_000.0 + if i % 7 == 0 { 0.0 } else { 0.5 };
            let late = if i % 11 == 0 { 1_234.0 } else { late };
            if reference.recent.len() == HISTORY {
                reference.recent.pop_front();
            }
            reference.recent.push_back(late);
            let mut sorted: Vec<f64> = reference.recent.iter().copied().collect();
            sorted.sort_unstable_by(f64::total_cmp);
            let want = sorted[((sorted.len() - 1) as f64 * reference.covered) as usize].clamp(0.0, reference.max_us);
            reference.us += (want - reference.us) * if want > reference.us { 0.2 } else { 0.05 };
            assert_eq!(hold.update(late).to_bits(), reference.us.to_bits(), "frame {i}");
        }
    }

    #[test]
    fn hold_is_bounded_and_follows_a_slower_path() {
        let shown = play(|i| if i < 300 { 0.0 } else { 30.0 }, 0);
        assert!(shown.iter().all(|f| f.0 <= 8.1));
    }

    /// Send times of a game at `fps` on a 120 Hz monitor: each picture goes out on the next refresh.
    fn game_on_120_hz(fps: f64) -> impl Fn(u64) -> u64 {
        move |i| ((i as f64 * 120.0 / fps - 1e-6).ceil() * 25_000.0 / 3.0) as u64
    }

    /// Frames further apart than a refresh never share one, so holding them would only add delay.
    #[test]
    fn a_game_slower_than_the_stream_is_not_held() {
        for fps in [60.0, 55.0, 50.0, 47.0, 40.0, 30.0] {
            let shown = play_from(game_on_120_hz(fps), |_| 0.0, 0);
            let most = shown[300..].iter().map(|f| f.0).fold(0.0, f64::max);
            assert!(most < 0.05, "{fps} fps: held {most:.1} ms");
        }
    }

    /// A single hitch brings two frames close together; that is no reason to hold the ones after it.
    #[test]
    fn one_hitch_does_not_start_the_even_pace() {
        let steady = game_on_120_hz(60.0);
        let shown = play_from(|i| steady(i) + if i % 90 == 0 { 25_000 / 3 } else { 0 }, |_| 0.0, 0);
        assert!(shown[300..].iter().all(|f| f.0 < 0.05));
    }

    /// A game at the stream's full rate keeps the even pace although only few of its frames are late.
    #[test]
    fn a_full_rate_game_with_a_few_late_frames_stays_even() {
        for late_every in [20u64, 14, 11] {
            let sent = move |i: u64| i * 11_111 + if i.is_multiple_of(late_every) { 5_000 } else { 0 };
            let shown = play_from(sent, |_| 0.0, 0);
            // Two frames closer together than a refresh can share it, and then one is never seen.
            let close = shown[300..].iter().filter(|f| f.1 < 8.0).count();
            assert_eq!(close, 0, "1 in {late_every} late: {close} frames bunched up");
        }
    }

    #[test]
    fn the_even_pace_returns_when_the_game_speeds_up() {
        let (slow, fast) = (game_on_120_hz(60.0), |i: u64| (i / 3 * 4 + i % 3) * 25_000 / 3);
        let shown = play_from(|i| if i < 400 { slow(i) } else { slow(400) + fast(i - 400) }, |_| 0.0, 0);
        assert!(shown[600..].iter().all(|f| (f.1 - 11.111).abs() < 0.4), "{:?}", &shown[600..606]);
    }
}
