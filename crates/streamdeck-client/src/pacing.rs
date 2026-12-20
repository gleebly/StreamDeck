//! Shows frames at an even pace.
//!
//! Two things disturb it, and either turns into a refresh that repeats a frame followed by one that skips one:
//!
//! - The host's rhythm. A 120 Hz monitor streamed at 90 fps yields frames 8, 8 and 17 ms apart, every time.
//!   That is predictable, so it is fully absorbed by scheduling against an evenly ticking copy of the send times.
//! - Network jitter. Covering all of it would mean waiting for every stall, so only most of the recent lateness
//!   is. A clean link pays next to nothing.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

const HISTORY: usize = 180;
/// Per frame: lets the clock baseline follow drift and a move to a slower path.
const BASELINE_CREEP_US: f64 = 10.0;
/// How strongly the even timeline is pulled towards the actual send times.
const GRID_GAIN: f64 = 0.02;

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
        let want = nth.clamp(0.0, self.max_us);
        // Widen promptly, narrow slowly: changing the delay is itself a small jolt.
        self.us += (want - self.us) * if want > self.us { 0.2 } else { 0.01 };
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
            rhythm: Hold::new(0.96, 7_000.0),
            jitter: Hold::new(0.8, 8_000.0),
        }
    }

    /// When to show a frame that was sent at `send_time_us` and is ready to be drawn at `ready`.
    pub fn due(&mut self, send_time_us: u32, ready: Instant) -> Instant {
        let (sent, even) = match self.last {
            None => (0.0, 0.0),
            Some((raw, sent, even)) => {
                let sent = sent + f64::from(send_time_us.wrapping_sub(raw) as i32);
                if (sent - even).abs() > 60_000.0 {
                    (sent, sent) // a pause; start over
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
        let wait_us = (even + self.baseline + hold - ready_us).clamp(0.0, 25_000.0);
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
            reference.us += (want - reference.us) * if want > reference.us { 0.2 } else { 0.01 };
            assert_eq!(hold.update(late).to_bits(), reference.us.to_bits(), "frame {i}");
        }
    }

    #[test]
    fn hold_is_bounded_and_follows_a_slower_path() {
        let shown = play(|i| if i < 300 { 0.0 } else { 30.0 }, 0);
        assert!(shown.iter().all(|f| f.0 <= 8.1));
    }
}
