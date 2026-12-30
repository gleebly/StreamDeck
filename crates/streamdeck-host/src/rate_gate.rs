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
    last_motion: Option<Instant>,
    last_admitted: Option<Instant>,
    /// The newest picture was turned away, so a repeat of it is news.
    owed: bool,
    /// Smoothed spacing of admitted new frames.
    spacing_s: f64,
    /// Arrivals of new pictures within the last second.
    new_pictures: VecDeque<Instant>,
    /// The link held frames back since the last admitted one, so the gap to the next says nothing about the game.
    held_back: bool,
}

impl RateGate {
    pub fn new(fps: u16) -> Self {
        let period = Duration::from_secs_f64(1.0 / f64::from(fps.max(1)));
        Self {
            period,
            credit: 1.0,
            last_seen: None,
            last_motion: None,
            last_admitted: None,
            owed: false,
            spacing_s: period.as_secs_f64(),
            new_pictures: VecDeque::new(),
            held_back: false,
        }
    }

    /// Whether a keepalive repeat frame is wanted right now. While a game is actively producing new pictures
    /// (even slower than the stream's refresh rate, e.g. 45-55 fps at 90 Hz), suppress short keepalive repeats so
    /// they do not collide with the next real frame and trip encoder backpressure.
    pub fn wants_repeat(&mut self, now: Instant) -> bool {
        self.prune(now);
        if self.owed {
            return true;
        }
        let active_motion = self.new_pictures.len() >= 3
            && self
                .new_pictures
                .back()
                .is_some_and(|&t| now.saturating_duration_since(t) <= Duration::from_millis(80));
        let min_gap = if active_motion {
            Duration::from_millis(60).max(self.period.mul_f64(1.8))
        } else {
            self.period.mul_f64(1.8)
        };
        self.last_admitted
            .is_none_or(|t| now.saturating_duration_since(t) >= min_gap)
    }

    pub fn admit(&mut self, now: Instant, is_repeat: bool) -> bool {
        if !is_repeat {
            self.new_pictures.push_back(now);
            self.prune(now);
        }
        // Keepalives pace only other keepalives. The first frame after idle starts a new sample.
        if is_repeat && !self.owed {
            if !self.wants_repeat(now) {
                return false;
            }
            self.last_admitted = Some(now);
            self.last_motion = None;
            return true;
        }
        let period_s = self.period.as_secs_f64();
        if let Some(last) = self.last_seen.replace(now) {
            self.credit = (self.credit + now.saturating_duration_since(last).as_secs_f64() / period_s).min(1.0);
        }
        let admitted = self.credit > 0.4;
        if admitted {
            self.credit -= 1.0;
            self.last_admitted = Some(now);
            let since_admitted = self.last_motion.replace(now).map(|t| now.saturating_duration_since(t));
            if let Some(t) = since_admitted.filter(|_| !self.held_back) {
                self.spacing_s += (t.as_secs_f64().min(period_s * 2.0) - self.spacing_s) * 0.15;
            }
            self.held_back = false;
        }
        self.owed = !admitted && (self.owed || !is_repeat);
        admitted
    }

    /// A frame was skipped before reaching the gate because the link is backed up. A new picture still counts
    /// towards the game's frame rate, and is owed: its repeat is the first thing to send once the link recovers.
    /// Spends no credit, since nothing was encoded, and keeps the stall out of the frame spacing.
    pub fn note_held_back(&mut self, now: Instant, is_repeat: bool) {
        self.held_back = true;
        if !is_repeat {
            self.new_pictures.push_back(now);
            self.prune(now);
            self.owed = true;
        }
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

    /// The link held back a new picture. When it recovers, the repeat of that picture is news and goes out at
    /// once, instead of waiting out the slow keep-alive spacing for repeats.
    #[test]
    fn held_back_new_frame_is_owed_on_recovery() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut gate = RateGate::new(90);
        assert!(gate.admit(at(0), false));
        gate.note_held_back(at(5), false);
        // Well inside the 1.8-period spacing that an ordinary repeat has to wait for.
        assert!(gate.admit(at(16), true), "the held-back picture's repeat was refused on recovery");
        assert_eq!(gate.game_fps(at(16)), 2, "a held-back picture is still one the game produced");
        // Once sent, it is no longer owed: the next repeat waits as usual.
        assert!(!gate.admit(at(27), true));

        // A held-back repeat owes nothing.
        let mut gate = RateGate::new(90);
        assert!(gate.admit(at(0), false));
        gate.note_held_back(at(5), true);
        assert!(!gate.admit(at(16), true));
        assert_eq!(gate.game_fps(at(16)), 1);
    }

    #[test]
    fn slow_game_at_48_fps_never_admits_spurious_repeats() {
        let t0 = Instant::now();
        let mut gate = RateGate::new(90);
        let frame_ms = 1000.0 / 48.0;
        let mut events: Vec<(f64, bool)> = Vec::new();
        for i in 0..48 {
            let start = i as f64 * frame_ms;
            events.push((start, false));
            let repeat = start + 11.0;
            if repeat < (i + 1) as f64 * frame_ms - 0.5 {
                events.push((repeat, true));
            }
        }
        // Plus one repeat right past 20 ms while the game is still active around 48 fps.
        let mut real_admitted = 0usize;
        let mut real_total = 0usize;
        let mut repeat_admitted = 0usize;
        for (idx, (ms, is_repeat)) in events.into_iter().enumerate() {
            let now = t0 + Duration::from_secs_f64(ms / 1000.0);
            let ok = gate.admit(now, is_repeat);
            if is_repeat {
                if idx > 8 && ok {
                    repeat_admitted += 1;
                }
            } else {
                real_total += 1;
                if ok {
                    real_admitted += 1;
                }
            }
        }
        // Check a repeat arriving at +21 ms during active 48 fps motion is suppressed.
        let extra_repeat = t0 + Duration::from_secs_f64((47.0 * frame_ms + 21.0) / 1000.0);
        assert!(!gate.wants_repeat(extra_repeat));
        assert_eq!(real_admitted, real_total);
        assert_eq!(repeat_admitted, 0);
    }

    /// A stall on the link is not the game slowing down: the gap it leaves before the next admitted frame must not
    /// count as frame spacing, or the encoder is told to make bigger frames in the middle of congestion.
    #[test]
    fn hold_backs_do_not_inflate_bits_per_frame_scale() {
        // Feeds `count` pictures `period_ms` apart, each repeated `repeat_ms` later if given. Within every `cycle`
        // pictures, those from `held_from` on are held back by the link along with their repeats.
        fn feed(gate: &mut RateGate, t0: Instant, period_ms: f64, repeat_ms: Option<f64>, held_from: u32) {
            let at = |ms: f64| t0 + Duration::from_secs_f64(ms / 1000.0);
            let cycle = 8;
            for i in 0..900u32 {
                let held = i % cycle >= held_from;
                let ms = f64::from(i) * period_ms;
                let mut send = |ms: f64, is_repeat: bool| {
                    if held {
                        gate.note_held_back(at(ms), is_repeat);
                    } else {
                        gate.admit(at(ms), is_repeat);
                    }
                };
                send(ms, false);
                if let Some(d) = repeat_ms {
                    send(ms + d, true);
                }
            }
        }
        let t0 = Instant::now();

        // 90 fps game; three of every eight pictures held back (a 44 ms gap per stall).
        let mut gate = RateGate::new(90);
        feed(&mut gate, t0, 1000.0 / 90.0, None, 5);
        assert_eq!(gate.bits_per_frame_scale(), 1.0, "spacing {} ms", gate.spacing_s * 1000.0);

        // 60 fps game on a 90 fps stream, repeats 11 ms after each picture: ~1.45x before, during and after stalls.
        let mut gate = RateGate::new(90);
        feed(&mut gate, t0, 1000.0 / 60.0, Some(11.0), 8);
        let before = gate.bits_per_frame_scale();
        assert!((1.4..=1.5).contains(&before), "{before}");
        let mut gate = RateGate::new(90);
        feed(&mut gate, t0, 1000.0 / 60.0, Some(11.0), 6);
        let scale = gate.bits_per_frame_scale();
        assert!((1.4..=1.5).contains(&scale), "{scale}");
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

    #[test]
    fn idle_repeat_leaves_fresh_credit() {
        let mut gate = RateGate::new(90);
        let now = Instant::now();
        assert!(gate.admit(now, false));
        assert!(gate.admit(now + Duration::from_millis(22), true));
        assert!(gate.admit(now + Duration::from_millis(23), false));
    }

    #[test]
    fn idle_to_full_rate_preserves_scale() {
        let mut gate = RateGate::new(90);
        let now = Instant::now();
        assert!(gate.admit(now, false));
        for i in 1..=100 {
            assert!(gate.admit(now + Duration::from_millis(i * 22), true));
            assert_eq!(gate.bits_per_frame_scale(), 1.0);
        }
        for i in 0..90 {
            assert!(gate.admit(now + Duration::from_millis(2201) + gate.period * i, false));
            assert_eq!(gate.bits_per_frame_scale(), 1.0);
        }
    }
}
