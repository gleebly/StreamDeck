//! Evens out network jitter before frames reach the panel.
//!
//! Frames leave the host evenly but arrive in clumps, and a clump shows up as one repeated and one skipped
//! refresh. Holding each frame until a fixed time after it was *sent* restores the rhythm. How long is measured:
//! just enough to cover most of the recent lateness, so a clean link pays next to nothing and a stall is never
//! waited for.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

const HISTORY: usize = 180;
const COVERED: f32 = 0.8;
const MAX_HOLD_US: f32 = 8_000.0;
/// Per frame: lets the baseline follow clock drift and a move to a slower path.
const BASELINE_CREEP_US: i64 = 10;

pub struct Playout {
    epoch: Instant,
    /// Host clock, unwrapped from the 32-bit timestamps.
    host_us: Option<(u32, i64)>,
    /// Local minus host clock for the fastest recent frame.
    baseline: i64,
    late_us: VecDeque<u32>,
    hold_us: f32,
}

impl Playout {
    pub fn new(now: Instant) -> Self {
        Self { epoch: now, host_us: None, baseline: i64::MAX, late_us: VecDeque::with_capacity(HISTORY), hold_us: 0.0 }
    }

    /// When to show a frame that was sent at `send_time_us` and is ready to be drawn at `ready`.
    pub fn due(&mut self, send_time_us: u32, ready: Instant) -> Instant {
        let host = match self.host_us {
            Some((raw, host)) => host + i64::from(send_time_us.wrapping_sub(raw) as i32),
            None => 0,
        };
        self.host_us = Some((send_time_us, host));
        let offset = ready.saturating_duration_since(self.epoch).as_micros() as i64 - host;
        self.baseline = self.baseline.saturating_add(BASELINE_CREEP_US).min(offset);
        let late = (offset - self.baseline).min(1_000_000) as u32;

        if self.late_us.len() == HISTORY {
            self.late_us.pop_front();
        }
        self.late_us.push_back(late);
        let mut sorted: Vec<u32> = self.late_us.iter().copied().collect();
        sorted.sort_unstable();
        let want = (sorted[((sorted.len() - 1) as f32 * COVERED) as usize] as f32).min(MAX_HOLD_US);
        // Widen promptly, narrow slowly: changing the delay is itself a small jolt.
        self.hold_us += (want - self.hold_us) * if want > self.hold_us { 0.2 } else { 0.01 };

        ready + Duration::from_micros((self.hold_us as u64).saturating_sub(u64::from(late)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feeds 90 fps with the given per-frame delays; returns (hold added, display interval) in ms per frame.
    fn play(delay_ms: impl Fn(u64) -> f64, first_send_us: u32) -> Vec<(f64, f64)> {
        let t0 = Instant::now();
        let mut playout = Playout::new(t0);
        let mut last = t0;
        (0..900u64)
            .map(|i| {
                let sent = i * 11_111;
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
    fn stalls_do_not_add_lasting_delay() {
        // One 40 ms stall per second, draining over four frames.
        let shown = play(|i| [40.0, 29.0, 18.0, 7.0].get(i as usize % 90).copied().unwrap_or(0.0), 0);
        assert!(shown[200..].iter().all(|f| f.0 < 0.5));
    }

    #[test]
    fn hold_is_bounded_and_follows_a_slower_path() {
        let shown = play(|i| if i < 300 { 0.0 } else { 30.0 }, 0);
        assert!(shown.iter().all(|f| f.0 <= 8.01));
    }
}
