//! Chooses which captured frames to encode.
//!
//! The capture delivers new pictures at the game's or monitor's pace, and repeats the last one when nothing
//! changed for 11 ms. A plain rate limiter cannot tell the two apart: with a 60 fps game it lets a repeat through
//! and then drops the new frame right behind it.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub struct RateGate {
    period: Duration,
    /// Frames' worth of budget; may go negative so that 90 fps arriving on a 120 Hz grid (8/8/17 ms) all pass.
    credit: f64,
    last_seen: Option<Instant>,
    last_admitted: Option<Instant>,
    /// The newest picture was turned away, so a repeat of it is news.
    owed: bool,
    /// Smoothed spacing of admitted new frames.
    spacing_s: f64,
    /// Arrivals of new pictures within the last second.
    new_pictures: VecDeque<Instant>,
}

impl RateGate {
    pub fn new(fps: u16) -> Self {
        let period = Duration::from_secs_f64(1.0 / f64::from(fps.max(1)));
        Self {
            period,
            credit: 1.0,
            last_seen: None,
            last_admitted: None,
            owed: false,
            spacing_s: period.as_secs_f64(),
            new_pictures: VecDeque::new(),
        }
    }

    pub fn admit(&mut self, now: Instant, is_repeat: bool) -> bool {
        if !is_repeat {
            self.new_pictures.push_back(now);
            self.prune(now);
        }
        let period_s = self.period.as_secs_f64();
        if let Some(last) = self.last_seen.replace(now) {
            self.credit = (self.credit + now.saturating_duration_since(last).as_secs_f64() / period_s).min(1.0);
        }
        let since_admitted = self.last_admitted.map(|t| now.saturating_duration_since(t));
        let admitted = if is_repeat && !self.owed {
            // Only to keep the stream alive, and to let a still picture sharpen up. Just under two periods, because
            // repeats come every 11 ms and would otherwise miss the mark by a hair.
            since_admitted.is_none_or(|t| t >= self.period.mul_f64(1.8))
        } else {
            self.credit > 0.4
        };
        if admitted {
            self.credit -= 1.0;
            self.last_admitted = Some(now);
            if let Some(t) = since_admitted {
                self.spacing_s += (t.as_secs_f64().min(period_s * 2.0) - self.spacing_s) * 0.15;
            }
        }
        self.owed = !admitted && (self.owed || !is_repeat);
        admitted
    }

    fn prune(&mut self, now: Instant) {
        while self
            .new_pictures
            .front()
            .is_some_and(|&t| now.saturating_duration_since(t) > Duration::from_secs(1))
        {
            self.new_pictures.pop_front();
        }
    }

    /// New pictures per second from the game (or desktop), before limiting.
    pub fn game_fps(&mut self, now: Instant) -> u8 {
        self.prune(now);
        self.new_pictures.len().min(u8::MAX as usize) as u8
    }

    /// How much larger than at full frame rate each frame may be for the same bitrate (1.0 to 1.6).
    pub fn bits_per_frame_scale(&self) -> f64 {
        // Slightly cautious: the encoder must not overshoot when the frame rate picks up again.
        let scale = self.spacing_s / self.period.as_secs_f64();
        if scale < 1.1 { 1.0 } else { (scale * 0.97).min(1.6) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Events are (ms, picture id); an id equal to the previous one is a repeat. Returns admitted picture ids.
    fn run(gate: &mut RateGate, events: &[(f64, u32)]) -> Vec<u32> {
        let t0 = Instant::now();
        let mut prev = None;
        let mut out = Vec::new();
        for &(ms, id) in events {
            let repeat = prev.replace(id) == Some(id);
            if gate.admit(t0 + Duration::from_secs_f64(ms / 1000.0), repeat) {
                out.push(id);
            }
        }
        out
    }

    #[test]
    fn three_of_four_frames_from_a_120_hz_game() {
        let events: Vec<_> = (0..1200).map(|i| (i as f64 * 1000.0 / 120.0, i)).collect();
        let n = run(&mut RateGate::new(90), &events).len();
        assert!((895..=905).contains(&n), "{n}");
    }

    #[test]
    fn a_game_capped_at_90_loses_nothing_on_a_120_hz_monitor() {
        let events: Vec<_> = (0..900u32).map(|i| (f64::from(i / 3 * 4 + i % 3) * 1000.0 / 120.0, i)).collect();
        assert_eq!(run(&mut RateGate::new(90), &events).len(), 900);
    }

    #[test]
    fn repeats_never_displace_new_frames() {
        // 60 fps game, each picture repeated 11 ms later.
        let events: Vec<_> =
            (0..600u32).flat_map(|i| [0.0, 11.0].map(|d| (f64::from(i) * 1000.0 / 60.0 + d, i))).collect();
        let mut gate = RateGate::new(90);
        let shown = run(&mut gate, &events);
        assert_eq!(shown, (0..600).collect::<Vec<_>>());
        assert!((59..=61).contains(&gate.game_fps(gate.last_seen.unwrap())));
        assert!((1.4..=1.5).contains(&gate.bits_per_frame_scale()), "{}", gate.bits_per_frame_scale());
    }

    #[test]
    fn a_still_picture_keeps_streaming_and_a_refused_one_is_made_up_for() {
        let still: Vec<_> = (0..100).map(|i| (f64::from(i) * 11.0, 7)).collect();
        assert!((45..=52).contains(&run(&mut RateGate::new(90), &still).len()));
        // A burst ends on a picture that had to be refused; its repeat must still get through.
        let mut burst: Vec<_> = (0..6).map(|i| (f64::from(i) * 4.0, i as u32)).collect();
        burst.push((31.0, 5));
        assert_eq!(run(&mut RateGate::new(90), &burst).last(), Some(&5));
    }

    #[test]
    fn new_pictures_history_stays_bounded_without_polling_game_fps() {
        let mut gate = RateGate::new(90);
        let t0 = Instant::now();
        for i in 0..500u64 {
            gate.admit(t0 + Duration::from_millis(i * 16), false);
        }
        assert!(
            gate.new_pictures.len() <= 65,
            "unpruned len={}",
            gate.new_pictures.len()
        );
    }
}
