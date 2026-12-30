//! Congestion control and FEC budgeting (runs on the host, fed by client feedback every ~20 ms).
//!
//! The one question that matters on Wi-Fi is "is this our fault?". Random loss, jitter and 10-60 ms MAC
//! stalls happen at any bitrate, and cutting quality does not make them go away. What does mean "too fast"
//! is a *standing* queue: one whose minimum delay over ~100 ms never returns to zero. So:
//!
//! - Standing queue: drop just below the rate the link actually delivered while it was saturated.
//! - No standing queue: grow, quickly when far from the last known ceiling and gently near it.
//! - Any queue at all, including after a stall: briefly send less than the budget so it drains quickly.
//!   This is cheap because the encoder retargets without a keyframe.
//! - Radio silence: stop encoding once ~45 ms of video is unacknowledged. Frames skipped before the encoder
//!   cost nothing; frames pushed into an overflowing router queue cost a freeze and a keyframe.
//! - Loss: answered with parity, not with a lower bitrate, unless it is so heavy that nothing else explains
//!   it but a shallow buffer overflowing.

use crate::fec::parity_for;
use crate::packet::FeedbackPayload;
use crate::{MAX_SHARD_PAYLOAD, REMOTE_SHARD_PAYLOAD, VIDEO_SHARD_OVERHEAD};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CongestionState {
    Normal,
    Hold,
    Overusing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkClass {
    /// Wired Ethernet / loopback (< 1.5 ms min RTT)
    Wired,
    /// Home Wi-Fi, possibly two hops (1.5 .. 18 ms min RTT)
    WifiLan,
    /// Remote WAN / cellular / hotel Wi-Fi (> 18 ms min RTT)
    RemoteWan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LinkQualityGrade {
    Excellent,
    Good,
    Fair,
    Poor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BottleneckReason {
    Clean,
    LinkQueue,
    PacketLoss,
    HighLatency,
    RateCap,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LinkQualitySummary {
    pub grade: LinkQualityGrade,
    pub reason: BottleneckReason,
    pub standing_queue_ms: f32,
    pub loss_pct: f32,
    pub rtt_ms: f32,
}

#[derive(Debug, Clone, Copy)]
pub struct AbrDecision {
    /// Encoder target: the wire budget minus parity and packet headers.
    pub target_bitrate_kbps: u32,
    /// Loss rate to protect against (see `fec::parity_for`). Zero means "no parity needed".
    pub protect_loss: f32,
    pub state: CongestionState,
    pub link_class: LinkClass,
}

/// Minimum over a sliding ~20 s window, so the baseline follows you between rooms but a congestion
/// spike can never become the baseline.
#[derive(Debug, Clone)]
struct MinWindow {
    epoch: Instant,
    buckets: [(u64, u32); 4],
}

impl MinWindow {
    fn new(now: Instant) -> Self {
        Self { epoch: now, buckets: [(u64::MAX, u32::MAX); 4] }
    }

    fn observe(&mut self, val: u32, now: Instant) -> u32 {
        let cur = now.saturating_duration_since(self.epoch).as_secs() / 5;
        let slot = &mut self.buckets[(cur % 4) as usize];
        *slot = if slot.0 == cur { (cur, slot.1.min(val)) } else { (cur, val) };
        self.buckets
            .iter()
            .filter(|(idx, _)| *idx != u64::MAX && *idx <= cur && cur - idx < 4)
            .map(|&(_, v)| v)
            .min()
            .unwrap_or(val)
    }
}

/// A queue below this is normal frame serialization and scheduling noise.
const QUEUE_BASE_MS: f32 = 9.0;
/// Share of the measured capacity to settle at: the rest is what drains the queue after a stall.
const SETTLE: f32 = 0.84;
/// Queue at which the encoder would pause altogether; smaller ones throttle it in proportion. Short enough that
/// a stall costs a few softer frames instead of a tail of late ones.
const DRAIN_MS: f32 = 50.0;
const QUEUE_WINDOWS: usize = 5;
const RATE_WINDOWS: usize = 10;
/// Feedback windows hold one or two frames each, so rates need averaging over a few.
const RATE_AVERAGE: usize = 4;
/// Unacknowledged video beyond the round trip, in time at the current budget, before encoding pauses. All of it has to
/// trickle through when the signal fades. Much less, and a busy but healthy link loses frames: an acknowledgement
/// alone can take a feedback interval plus the frame's own transmission.
const MAX_UNACKED_MS: f32 = 45.0;
/// Packets still unacknowledged after this long are lost, not late.
const PRESUMED_LOST: Duration = Duration::from_millis(250);

pub struct AbrController {
    min_kbps: f32,
    max_kbps: f32,
    initial_kbps: f32,
    fps: u64,
    /// Sustained budget for everything on the wire: video, parity and headers.
    wire_kbps: f32,
    /// Delivery rate seen the last time the link was saturated.
    ceiling_kbps: Option<f32>,

    /// Minimum queueing delay (ms) of the last few windows that contained packets, newest last.
    queue_ms: [f32; QUEUE_WINDOWS],
    recv_kbps: [f32; RATE_WINDOWS],
    /// Number of populated feedback samples in `recv_kbps` (avoids zero-padding bias at startup/route change).
    recv_samples: usize,
    sent_kbps: [f32; RATE_WINDOWS],
    /// What the encoder was allowed to send in each of those windows.
    offered_kbps: [f32; RATE_WINDOWS],
    sent_bytes: u64,
    /// (last packet_seq, bytes, when) of each frame the client has not acknowledged yet.
    unacked: VecDeque<(u32, usize, Instant)>,
    /// Raised when repeated cuts do not shrink the queue: it then belongs to someone else's traffic, and
    /// yielding to it forever would starve the stream. Decays back over ~15 s.
    queue_limit_ms: f32,
    /// Since when the queue has been non-trivial without a break.
    queued_since: Option<Instant>,
    /// Since when feedback has shown low loss and no standing queue.
    clean_since: Option<Instant>,
    futile_cuts: u8,
    futile_loss_cuts: u8,
    has_cut: bool,
    last_cut_queue_ms: f32,
    kbps_before_cuts: f32,
    /// Since when something we sent has gone without any sign of arriving. None while there is nothing to wait
    /// for: when the game hitches we are the ones being silent, not the link.
    waiting_since: Option<Instant>,

    min_rtt_win: MinWindow,
    min_rtt_us: u32,
    remote_peer: bool,
    /// Smoothed current RTT (EWMA of real Pong samples), used for flight-window and drain grace periods so
    /// high-RTT or jittery remote links don't trigger false 45 ms stall collapses.
    smoothed_rtt_us: u32,
    loss_fast: f32,
    loss_slow: f32,

    last_feedback_at: Instant,
    last_cut_at: Instant,
    state: CongestionState,
}

impl AbrController {
    pub fn new(initial_kbps: u32, min_kbps: u32, max_kbps: u32, fps: u16) -> Self {
        let now = Instant::now();
        let min = min_kbps.max(2_000) as f32;
        let max = (max_kbps as f32).max(min);
        let initial = (initial_kbps as f32).clamp(min, max);
        Self {
            min_kbps: min,
            max_kbps: max,
            initial_kbps: initial,
            fps: u64::from(fps.max(24)),
            wire_kbps: initial,
            ceiling_kbps: None,
            queue_ms: [0.0; QUEUE_WINDOWS],
            recv_kbps: [0.0; RATE_WINDOWS],
            recv_samples: 0,
            sent_kbps: [0.0; RATE_WINDOWS],
            offered_kbps: [initial; RATE_WINDOWS],
            sent_bytes: 0,
            unacked: VecDeque::new(),
            queue_limit_ms: QUEUE_BASE_MS,
            queued_since: None,
            clean_since: None,
            futile_cuts: 0,
            futile_loss_cuts: 0,
            has_cut: false,
            last_cut_queue_ms: f32::MAX,
            kbps_before_cuts: initial,
            waiting_since: None,
            min_rtt_win: MinWindow::new(now),
            min_rtt_us: u32::MAX,
            remote_peer: false,
            smoothed_rtt_us: u32::MAX,
            loss_fast: 0.0,
            loss_slow: 0.0,
            last_feedback_at: now,
            last_cut_at: now,
            state: CongestionState::Normal,
        }
    }

    /// Marks whether the current peer is on a remote/overlay path (e.g. ZeroTier, Tailscale, or WAN)
    /// so low-RTT local-city WAN links still use `LinkClass::RemoteWan` pacing and congestion rules.
    pub fn set_remote_peer(&mut self, remote: bool) {
        self.remote_peer = remote;
        if remote && self.queue_limit_ms < self.remote_queue_base_ms() {
            self.queue_limit_ms = self.remote_queue_base_ms();
        }
    }

    fn remote_queue_base_ms(&self) -> f32 {
        if self.link_class() == LinkClass::RemoteWan {
            14.0
        } else {
            QUEUE_BASE_MS
        }
    }

    pub fn link_class(&self) -> LinkClass {
        if self.remote_peer {
            return LinkClass::RemoteWan;
        }
        match self.min_rtt_us {
            0..1_500 => LinkClass::Wired,
            1_500..=18_000 | u32::MAX => LinkClass::WifiLan,
            _ => LinkClass::RemoteWan,
        }
    }

    pub fn wire_kbps(&self) -> u32 {
        self.wire_kbps as u32
    }

    fn standing_queue_ms(&self) -> f32 {
        self.queue_ms.iter().copied().fold(f32::MAX, f32::min)
    }

    /// Reports the strongest current impairment, with queueing winning ties over loss and RTT.
    pub fn quality_summary(&self) -> LinkQualitySummary {
        use BottleneckReason::*;
        use LinkQualityGrade::*;

        let standing_queue_ms = self.standing_queue_ms();
        let loss_pct = self.loss_fast * 100.0;
        let rtt_ms = self.current_rtt_ms();
        let classify = |sample: f32, good, fair, poor| {
            if sample >= poor {
                Poor
            } else if sample >= fair {
                Fair
            } else if sample >= good {
                Good
            } else {
                Excellent
            }
        };
        let capped = self.ceiling_kbps.is_some_and(|cap| {
            cap > 0.0 && cap < self.max_kbps && self.wire_kbps >= cap * 0.8
        });
        let mut grade = Excellent;
        let mut reason = Clean;
        let rtt_signal = if self.smoothed_rtt_us == u32::MAX {
            Excellent
        } else {
            classify(rtt_ms, 35.0, 80.0, 150.0)
        };
        for (signal, bottleneck) in [
            (classify(standing_queue_ms, 3.0, 9.0, 20.0), LinkQueue),
            (classify(loss_pct, 0.5, 2.0, 5.0), PacketLoss),
            (rtt_signal, HighLatency),
            (if capped { Good } else { Excellent }, RateCap),
        ] {
            if signal > grade {
                (grade, reason) = (signal, bottleneck);
            }
        }
        LinkQualitySummary { grade, reason, standing_queue_ms, loss_pct, rtt_ms }
    }

    /// Initialize link classification and the flight window from a pre-stream RTT probe.
    pub fn seed_initial_rtt_us(&mut self, rtt_us: u32, now: Instant) {
        let clamped = rtt_us.clamp(500, 500_000);
        self.min_rtt_us = self.min_rtt_win.observe(clamped, now);
        self.smoothed_rtt_us = clamped;
    }

    /// Clear measurements from the old route while keeping the negotiated bitrate limits.
    pub fn on_route_change(&mut self, now: Instant, initial_rtt_us: Option<u32>) {
        self.reset_route(self.remote_peer, now, initial_rtt_us);
    }

    /// Reset route measurements using the new peer's queue thresholds.
    pub fn on_route_change_for(&mut self, remote_peer: bool) {
        self.reset_route(remote_peer, Instant::now(), None);
    }

    fn reset_route(&mut self, remote_peer: bool, now: Instant, initial_rtt_us: Option<u32>) {
        self.remote_peer = remote_peer;
        self.min_rtt_win = MinWindow::new(now);
        self.min_rtt_us = u32::MAX;
        self.smoothed_rtt_us = u32::MAX;
        self.queue_ms = [0.0; QUEUE_WINDOWS];
        self.queue_limit_ms = if self.remote_peer { 14.0 } else { QUEUE_BASE_MS };
        self.queued_since = None;
        self.clean_since = None;
        self.futile_cuts = 0;
        self.futile_loss_cuts = 0;
        self.has_cut = false;
        self.last_cut_queue_ms = f32::MAX;
        self.kbps_before_cuts = self.wire_kbps;
        self.recv_kbps = [0.0; RATE_WINDOWS];
        self.recv_samples = 0;
        self.sent_kbps = [0.0; RATE_WINDOWS];
        self.offered_kbps = [0.0; RATE_WINDOWS];
        self.sent_bytes = 0;
        self.unacked.clear();
        self.waiting_since = None;
        self.loss_fast = 0.0;
        self.loss_slow = 0.0;
        self.last_feedback_at = now;
        self.last_cut_at = now;
        self.ceiling_kbps = None;
        self.state = CongestionState::Normal;
        if let Some(rtt_us) = initial_rtt_us {
            self.seed_initial_rtt_us(rtt_us, now);
            if self.link_class() == LinkClass::RemoteWan {
                self.queue_limit_ms = self.queue_limit_ms.max(self.remote_queue_base_ms());
            }
        }
    }

    /// Current RTT estimate in ms (smoothed current RTT when known, otherwise 80 ms on remote / 20 ms LAN).
    fn current_rtt_ms(&self) -> f32 {
        if self.smoothed_rtt_us == u32::MAX {
            if self.remote_peer { 80.0 } else { 20.0 }
        } else {
            self.smoothed_rtt_us as f32 / 1000.0
        }
    }

    /// A frame was lost beyond what FEC and retransmission could repair. Protect the recovery keyframe and
    /// what follows it; the queue signal alone decides whether the bitrate was at fault.
    pub fn on_keyframe_request(&mut self) {
        self.unacked.clear();
        self.waiting_since = None;
        self.loss_slow = self.loss_slow.max(0.03);
    }

    /// A frame went out; `last_seq` is the packet_seq of its final datagram.
    pub fn on_frame_sent(&mut self, last_seq: u32, bytes: usize, now: Instant) {
        self.sent_bytes += bytes as u64;
        self.unacked.push_back((last_seq, bytes, now));
        self.waiting_since.get_or_insert(now);
    }

    pub fn on_retransmit(&mut self, bytes: usize) {
        self.sent_bytes += bytes as u64;
    }

    /// Whether the next captured frame should be encoded, or skipped because the link has gone quiet.
    pub fn may_encode(&mut self, now: Instant) -> bool {
        let rtt_ms = self.current_rtt_ms();
        let presumed_lost = Duration::from_millis((rtt_ms * 2.5 + 150.0).clamp(PRESUMED_LOST.as_millis() as f32, 650.0) as u64);
        while self.unacked.front().is_some_and(|&(_, _, at)| now.saturating_duration_since(at) > presumed_lost) {
            self.unacked.pop_front();
        }
        if self.unacked.is_empty() {
            self.waiting_since = None;
        }
        let in_flight: usize = self.unacked.iter().map(|&(_, bytes, _)| bytes).sum();
        let slack_ms = (rtt_ms * 0.35 + 30.0).max(MAX_UNACKED_MS);
        let window = self.wire_kbps / 8.0 * (rtt_ms + slack_ms);
        // A handful of frames must always fit, whatever the budget (keyframes exceed the average).
        self.unacked.len() < 4 || (in_flight as f32) < window
    }

    pub fn on_feedback(&mut self, fb: &FeedbackPayload, now: Instant) -> AbrDecision {
        let dt = now.saturating_duration_since(self.last_feedback_at).as_secs_f32().clamp(0.005, 0.2);
        self.last_feedback_at = now;
        if fb.rtt_us > 0 {
            self.min_rtt_us = self.min_rtt_win.observe(fb.rtt_us, now);
            self.smoothed_rtt_us = if self.smoothed_rtt_us == u32::MAX {
                fb.rtt_us
            } else {
                ((self.smoothed_rtt_us as u64 * 3 + fb.rtt_us as u64) / 4) as u32
            };
        }
        let sent = std::mem::take(&mut self.sent_bytes) as f32 / 125.0 / dt;
        let offered = self.wire_kbps * self.drain_factor(now);
        for (history, latest) in [
            (&mut self.recv_kbps, fb.recv_bitrate_kbps as f32),
            (&mut self.sent_kbps, sent),
            (&mut self.offered_kbps, offered),
        ] {
            history.rotate_left(1);
            history[RATE_WINDOWS - 1] = latest;
        }
        self.recv_samples = (self.recv_samples + 1).min(RATE_WINDOWS);

        while self.unacked.front().is_some_and(|f| fb.latest_packet_seq.wrapping_sub(f.0) as i32 >= 0) {
            self.unacked.pop_front();
        }
        if self.unacked.is_empty() {
            self.waiting_since = None;
        }

        let Some(queue_us) = fb.queue_min_us else {
            // Nothing arrived: a stall in progress, or nothing was sent. Neither says anything about capacity;
            // `drain_factor` already throttles the encoder during a stall.
            if self.unacked.is_empty() {
                // Everything sent has arrived, so whatever was queued before has drained with it. A reading from
                // before the lull must not keep throttling the encoder.
                self.queue_ms.rotate_left(1);
                self.queue_ms[QUEUE_WINDOWS - 1] = 0.0;
            }
            self.clean_since = None;
            self.state = CongestionState::Hold;
            return self.decision(now);
        };
        self.waiting_since = (!self.unacked.is_empty()).then_some(now);
        self.queue_ms.rotate_left(1);
        self.queue_ms[QUEUE_WINDOWS - 1] = queue_us as f32 / 1000.0;

        let loss = fb.loss_permille.min(1000) as f32 / 1000.0;
        self.loss_fast += (loss - self.loss_fast) * (dt / 0.12).min(1.0);
        // Back to clean, a single burst (a blackout, a keyframe request) must not keep parity and loss cuts up for long.
        let tau = if loss > self.loss_slow {
            0.8
        } else if loss < 0.005 {
            2.5
        } else {
            5.0
        };
        self.loss_slow += (loss - self.loss_slow) * (dt / tau).min(1.0);

        let prev_queue_ms = self.queue_ms[QUEUE_WINDOWS - 2];
        let latest_queue_ms = self.queue_ms[QUEUE_WINDOWS - 1];
        let standing = self.standing_queue_ms();
        let draining = latest_queue_ms < self.queue_ms[0] * 0.75;
        let queued_for = if standing < self.queue_limit_ms * 0.5 {
            self.queued_since = None;
            self.futile_cuts = 0;
            self.last_cut_queue_ms = f32::MAX;
            Duration::ZERO
        } else {
            now.saturating_duration_since(*self.queued_since.get_or_insert(now))
        };
        // A small queue is tolerable for a moment, a persistent one is simply latency.
        let base_limit = self.remote_queue_base_ms();
        let congested = !draining
            && (standing > self.queue_limit_ms || queued_for > Duration::from_millis(350));
        if standing >= 3.0 || self.loss_fast >= 0.005 || congested {
            self.clean_since = None;
        } else {
            self.clean_since.get_or_insert(now);
        }
        self.queue_limit_ms += (base_limit - self.queue_limit_ms) * dt / 15.0;

        // Best stretch of the recent past on LAN; on RemoteWan (which may be a TCP DERP relay whose bursty
        // deliveries spike individual windows above true capacity), use the median over populated samples only.
        let best = |h: &[f32]| {
            h.windows(RATE_AVERAGE).map(|w| w.iter().sum::<f32>() / RATE_AVERAGE as f32).fold(0.0, f32::max)
        };
        let remote = self.link_class() == LinkClass::RemoteWan;
        let delivered = if remote {
            let valid = &self.recv_kbps[RATE_WINDOWS - self.recv_samples..];
            if valid.is_empty() {
                0.0
            } else if valid.len() < RATE_AVERAGE {
                valid.iter().sum::<f32>() / valid.len() as f32
            } else {
                let mut avgs = [0.0f32; RATE_WINDOWS - RATE_AVERAGE + 1];
                let count = valid.len() - RATE_AVERAGE + 1;
                for (slot, w) in avgs[..count].iter_mut().zip(valid.windows(RATE_AVERAGE)) {
                    *slot = w.iter().sum::<f32>() / RATE_AVERAGE as f32;
                }
                avgs[..count].sort_by(f32::total_cmp);
                avgs[count / 2]
            }
        } else {
            best(&self.recv_kbps)
        };
        // The game simply is not producing enough to say anything about the link.
        let app_limited = best(&self.sent_kbps) < best(&self.offered_kbps) * 0.55;

        // A sharp queue surge can build before the standing queue registers it.
        // Scale threshold and cooldown with RTT on subsequent cuts so one 200 ms WAN burst only cuts once.
        let surge_threshold = (35.0_f32).max(self.current_rtt_ms() * 0.25);
        let surge_cooldown = Duration::from_millis((self.current_rtt_ms() + 80.0).clamp(80.0, 450.0) as u64);
        let surge_ready = !self.has_cut || now.saturating_duration_since(self.last_cut_at) >= surge_cooldown;
        if latest_queue_ms > self.queue_limit_ms * 3.0
            && latest_queue_ms > surge_threshold
            && latest_queue_ms > prev_queue_ms * 1.35
            && !draining
            && !app_limited
            && surge_ready
        {
            self.state = CongestionState::Overusing;
            self.ceiling_kbps = Some(delivered);
            let upper_kbps = (self.wire_kbps * 0.7).max(self.min_kbps);
            self.cut_to(
                (delivered * SETTLE).clamp(self.min_kbps, upper_kbps),
                now,
                standing.max(latest_queue_ms),
                delivered,
            );
            return self.decision(now);
        }

        // Let the previous cut reach the client before judging it.
        let settle_rtt_us = if self.smoothed_rtt_us == u32::MAX { 0 } else { self.smoothed_rtt_us as u64 };
        let settle = Duration::from_secs_f32(0.1 + standing.min(1000.0) / 1000.0)
            + Duration::from_micros(settle_rtt_us);
        let may_cut = now.saturating_duration_since(self.last_cut_at) >= settle;

        let loss_cut_threshold = if remote { 0.08 } else { 0.12 };
        if self.loss_fast.min(self.loss_slow) <= loss_cut_threshold {
            self.futile_loss_cuts = 0;
        }
        if congested {
            self.state = CongestionState::Overusing;
            if may_cut {
                let futile = standing > self.last_cut_queue_ms * 0.8;
                if !futile {
                    self.futile_cuts = 0;
                }
                if self.futile_cuts == 0 {
                    self.kbps_before_cuts = self.wire_kbps;
                }
                self.futile_cuts += 1;
                self.last_cut_queue_ms = standing;
                let max_queue_limit = if remote { 65.0 } else { 60.0 };
                let max_retain = if remote { 0.85 } else { 0.97 };
                let next = if self.futile_cuts > 5 {
                    self.queue_limit_ms = (standing * 2.2).min(max_queue_limit);
                    self.futile_cuts = 0;
                    self.queued_since = None;
                    self.last_cut_queue_ms = f32::MAX;
                    self.ceiling_kbps = None;
                    if remote {
                        self.kbps_before_cuts.max(self.wire_kbps)
                    } else {
                        self.kbps_before_cuts * 0.9
                    }
                } else if app_limited {
                    self.wire_kbps * 0.95
                } else {
                    self.ceiling_kbps = Some(delivered);
                    (delivered * SETTLE).min(self.wire_kbps * max_retain).max(self.wire_kbps * 0.3)
                };
                self.cut_to(next, now, standing, delivered);
            }
        } else if self.loss_fast.min(self.loss_slow) > loss_cut_threshold
            && !app_limited
            && (!remote || self.futile_loss_cuts < 2)
            // Not the echo of an overflow the queue signal already answered.
            && now.saturating_duration_since(self.last_cut_at) > Duration::from_millis(700)
        {
            self.state = CongestionState::Overusing;
            self.ceiling_kbps = Some(delivered);
            if remote {
                self.futile_loss_cuts = self.futile_loss_cuts.saturating_add(1);
            }
            self.cut_to(self.wire_kbps * (1.0 - 0.5 * self.loss_fast).max(0.6), now, standing, delivered);
        } else if standing > self.queue_limit_ms * 0.5 || (app_limited && self.wire_kbps >= self.initial_kbps) {
            self.state = CongestionState::Hold;
        } else {
            self.state = CongestionState::Normal;
            self.futile_cuts = 0;
            self.last_cut_queue_ms = f32::MAX;
            self.wire_kbps =
                (self.wire_kbps * (1.0 + self.growth_per_s(dt) * dt)).clamp(self.min_kbps, self.max_kbps);
        }
        self.decision(now)
    }

    fn cut_to(&mut self, next: f32, now: Instant, standing: f32, delivered: f32) {
        log::debug!(
            "ABR cut {:.0} -> {next:.0} kbps (queue {standing:.1} ms, limit {:.1}, delivered {delivered:.0}, loss {:.1}%)",
            self.wire_kbps,
            self.queue_limit_ms,
            self.loss_fast * 100.0
        );
        self.wire_kbps = next.clamp(self.min_kbps, self.max_kbps);
        self.last_cut_at = now;
        self.has_cut = true;
        self.clean_since = None;
    }

    /// Fraction per second. Fast while far below the last ceiling, gentle around it, then fast again once
    /// the link has evidently improved.
    fn growth_per_s(&mut self, dt: f32) -> f32 {
        const FAST: f32 = 0.8;
        const GENTLE: f32 = 0.06;
        let lerp = |a: f32, b: f32, t: f32| a + (b - a) * t.clamp(0.0, 1.0);
        let Some(ceiling) = self.ceiling_kbps else {
            return if self.link_class() == LinkClass::Wired { 2.0 } else { FAST };
        };
        let x = self.wire_kbps / ceiling.max(1.0);
        if x > 1.25 {
            self.ceiling_kbps = None;
        }
        let base = if x < 0.95 {
            lerp(FAST, GENTLE, (x - 0.65) / 0.2)
        } else {
            lerp(GENTLE, 0.5, (x - 1.03) / 0.2)
        };
        if x < 1.0 && let Some(since) = self.clean_since {
            let clean_s = self.last_feedback_at.saturating_duration_since(since).as_secs_f32();
            let recovery = lerp(GENTLE, 0.25, (clean_s - 3.0) / 4.5);
            // The recovery boost can reach the measured ceiling. The ordinary probe governs crossing it.
            return base.max(recovery.min((ceiling / self.wire_kbps - 1.0) / dt));
        }
        base
    }

    pub fn set_max_bitrate_kbps(&mut self, max_kbps: u32) {
        self.max_kbps = (max_kbps as f32).max(self.min_kbps);
        self.wire_kbps = self.wire_kbps.min(self.max_kbps);
    }

    /// How far below the budget to run right now so that whatever is queued drains quickly.
    fn drain_factor(&self, now: Instant) -> f32 {
        let silent_ms = self.waiting_since.map_or(0.0, |t| now.saturating_duration_since(t).as_secs_f32() * 1000.0);
        // Feedback cannot return faster than one RTT + the 20 ms feedback interval; ramp smoothly past that
        // grace period instead of slamming to 20% at a fixed 45 ms cliff on remote/Tailscale links.
        let grace_ms = (self.current_rtt_ms() + 30.0).max(35.0);
        let stalled_ms = (silent_ms - grace_ms).max(0.0);
        let backlog = self.queue_ms[QUEUE_WINDOWS - 1] + stalled_ms;
        // A queue we have decided to live with must not throttle us either.
        let base = self.remote_queue_base_ms();
        let tolerated = (self.queue_limit_ms - base).max(0.0) + if self.link_class() == LinkClass::RemoteWan { 10.0 } else { 4.0 };
        let drain_ms = if self.link_class() == LinkClass::RemoteWan {
            (DRAIN_MS + self.current_rtt_ms() * 0.25).min(110.0)
        } else {
            DRAIN_MS
        };
        (1.0 - (backlog - tolerated).max(0.0) / drain_ms).clamp(0.2, 1.0)
    }

    /// Largest whole-kbps target whose average P-frame fits, including equal-size FEC padding.
    /// Adding a data shard can *reduce* wire bytes by shrinking every parity shard, so search
    /// shard counts from largest to smallest and solve each fixed layout directly.
    fn encoder_budget(&self, wire_kbps: u32, payload: usize, loss: f32) -> u32 {
        let budget = u64::from(wire_kbps) * 125 / self.fps;
        let payload = payload as u64;
        // encode_frame_with_headroom_and_mtu accepts at most 4096 data shards.
        let max_data = budget.div_ceil(payload).min(4096) as usize;
        for data in (1..=max_data).rev() {
            let total = data + parity_for(data, loss, false);
            let per_shard = (budget / total as u64).saturating_sub(VIDEO_SHARD_OVERHEAD as u64);
            let frame_bytes = per_shard.min(payload) * data as u64;
            let kbps = frame_bytes * self.fps / 125;
            // Rounding down must still leave enough bytes to require this many data shards.
            if kbps * 125 > (data as u64 - 1) * payload * self.fps {
                return kbps as u32;
            }
        }
        0
    }

    pub fn decision(&self, now: Instant) -> AbrDecision {
        let link_class = self.link_class();
        // Even a clean Wi-Fi link loses the odd packet; parity is cheaper than waiting for a retransmission.
        let floor = match link_class {
            LinkClass::Wired => 0.0,
            LinkClass::WifiLan => 0.002,
            LinkClass::RemoteWan => {
                if self.min_rtt_us > 35_000 { 0.01 } else { 0.005 }
            }
        };
        let observed = self.loss_slow.max(self.loss_fast);
        let protect_loss = if observed < 0.0005 { floor } else { observed.max(floor) }.min(0.25);

        let wire = self.wire_kbps * self.drain_factor(now);
        let payload = if link_class == LinkClass::RemoteWan {
            REMOTE_SHARD_PAYLOAD
        } else {
            MAX_SHARD_PAYLOAD
        };
        // Keep the negotiated wire floor. When parity or queue drain makes even half that
        // rate unaffordable for video, temporarily allow the encoder to fall to 400 kbps.
        let encoder = self.encoder_budget(wire as u32, payload, protect_loss);
        AbrDecision {
            target_bitrate_kbps: encoder.max(400),
            protect_loss,
            state: self.state,
            link_class,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_to_lan_route_change_uses_lan_threshold_immediately() {
        let mut abr = AbrController::new(20_000, 5_000, 40_000, 60);
        abr.on_route_change_for(true);
        assert_eq!(abr.queue_limit_ms, 14.0);
        abr.on_route_change_for(false);
        assert!(!abr.remote_peer);
        assert_eq!(abr.queue_limit_ms, 9.0);
    }


    #[test]
    fn link_quality_tracks_grade_reason_and_measurements() {
        use BottleneckReason::*;
        use LinkQualityGrade::*;
        let mut abr = AbrController::new(24_000, 2_500, 120_000, 90);
        let pair = |abr: &AbrController| {
            let summary = abr.quality_summary();
            (summary.grade, summary.reason)
        };
        assert_eq!(abr.quality_summary(), LinkQualitySummary {
            grade: Excellent, reason: Clean, standing_queue_ms: 0.0, loss_pct: 0.0, rtt_ms: 20.0,
        });

        // Unmeasured remote route uses an 80 ms pacing default internally, which must not report HighLatency.
        abr.set_remote_peer(true);
        assert_eq!(abr.link_class(), LinkClass::RemoteWan);
        assert_eq!(abr.quality_summary(), LinkQualitySummary {
            grade: Excellent, reason: Clean, standing_queue_ms: 0.0, loss_pct: 0.0, rtt_ms: 80.0,
        });

        // Queued remote route reports LinkQueue even without an RTT measurement.
        abr.queue_ms = [21.0; QUEUE_WINDOWS];
        assert_eq!(pair(&abr), (Poor, LinkQueue));

        // Wired/LAN route with clean queue and real low RTT stays Clean, then tracks RateCap / HighLatency / PacketLoss / LinkQueue.
        abr.set_remote_peer(false);
        abr.min_rtt_us = 1_000;
        abr.smoothed_rtt_us = 1_000;
        abr.queue_ms = [0.0; QUEUE_WINDOWS];
        assert_eq!(abr.link_class(), LinkClass::Wired);
        assert_eq!(pair(&abr), (Excellent, Clean));

        abr.ceiling_kbps = Some(25_000.0);
        assert_eq!(pair(&abr), (Good, RateCap));
        abr.smoothed_rtt_us = 90_000;
        assert_eq!(pair(&abr), (Fair, HighLatency));
        abr.loss_fast = 0.06;
        assert_eq!(pair(&abr), (Poor, PacketLoss));
        abr.queue_ms = [21.0; QUEUE_WINDOWS];
        abr.queue_ms[0] = 35.0;
        assert_eq!(pair(&abr), (Poor, LinkQueue));
        let summary = abr.quality_summary();
        assert_eq!(summary.standing_queue_ms, 21.0);
        assert!((summary.loss_pct - 6.0).abs() < 0.001);
        assert_eq!(summary.rtt_ms, 90.0);

        // Queued remote route with measured RTT and loss still prioritizes LinkQueue.
        abr.set_remote_peer(true);
        assert_eq!(abr.link_class(), LinkClass::RemoteWan);
        assert_eq!(pair(&abr), (Poor, LinkQueue));
    }

    #[test]
    fn clean_recovery_ramps_up_and_leaves_crossing_the_ceiling_to_the_probe() {
        let mut abr = AbrController::new(24_000, 2_500, 120_000, 90);
        abr.ceiling_kbps = Some(27_500.0);
        let start = abr.last_feedback_at;
        abr.clean_since = Some(start);
        abr.last_feedback_at = start + Duration::from_secs(3);
        assert!((abr.growth_per_s(0.2) - 0.06).abs() < 0.001);
        abr.last_feedback_at = start + Duration::from_secs(5);
        assert!(abr.growth_per_s(0.2) > 0.13);
        abr.last_feedback_at = start + Duration::from_millis(7_500);
        assert!((abr.growth_per_s(0.2) - 0.25).abs() < 0.001);
        abr.wire_kbps = 27_000.0;
        let next = abr.wire_kbps * (1.0 + abr.growth_per_s(0.2) * 0.2);
        assert!((next - 27_500.0).abs() < 0.01);
        let now = abr.last_feedback_at + Duration::from_millis(100);
        let mut fb = FeedbackPayload { queue_min_us: Some(0), loss_permille: 60, ..Default::default() };
        abr.on_feedback(&fb, now);
        assert_eq!(abr.clean_since, None);
        abr.on_route_change(now, None);
        fb.loss_permille = 0;
        let clean = now + Duration::from_millis(20);
        abr.on_feedback(&fb, clean);
        assert_eq!(abr.clean_since, Some(clean));
        abr.cut_to(10_000.0, clean, 0.0, 10_000.0);
        assert_eq!(abr.clean_since, None);
        abr.clean_since = Some(clean);
        abr.on_route_change(clean, None);
        assert_eq!(abr.clean_since, None);
    }

    /// Fluid model of one bottleneck queue, in virtual time.
    struct Sim {
        abr: AbrController,
        t0: Instant,
        ms: u64,
        queue_kbit: f32,
        window: (f32, f32, u32), // received kbit, min queue ms, samples
        seq: u32,
    }

    #[derive(Clone, Copy)]
    struct Conditions {
        capacity_kbps: f32,
        loss: f32,
        /// (every, for) in ms: total radio silence.
        stall: Option<(u64, u64)>,
        /// Fraction of its target the encoder actually produces (menus, dark loading screens).
        activity: f32,
    }

    const CLEAN: Conditions = Conditions { capacity_kbps: 50_000.0, loss: 0.0, stall: None, activity: 1.0 };

    struct Outcome {
        avg_wire_kbps: f32,
        p95_queue_ms: f32,
        video_kbps: f32,
    }

    impl Sim {
        fn new() -> Self {
            let abr = AbrController::new(24_000, 2_500, 120_000, 90);
            let t0 = abr.last_feedback_at;
            Self { abr, t0, ms: 0, queue_kbit: 0.0, window: (0.0, f32::MAX, 0), seq: 0 }
        }

        fn run(&mut self, secs: u64, c: Conditions) -> Outcome {
            let (mut sent, mut video, mut queues) = (0.0f32, 0.0f32, Vec::new());
            for _ in 0..secs * 1000 {
                self.ms += 1;
                let now = self.t0 + Duration::from_millis(self.ms);
                let d = self.abr.decision(now);
                let stalled = c.stall.is_some_and(|(every, len)| self.ms % every < len);
                let wire = self.abr.wire_kbps * self.abr.drain_factor(now) * c.activity;
                video += d.target_bitrate_kbps as f32 * c.activity / 1000.0;
                self.queue_kbit += wire / 1000.0;
                if self.ms.is_multiple_of(11) {
                    self.seq += 1;
                    self.abr.on_frame_sent(self.seq, (wire / 8.0 * 11.0) as usize, now);
                }
                if !stalled {
                    let out = self.queue_kbit.min(c.capacity_kbps / 1000.0);
                    let queue_ms = self.queue_kbit / c.capacity_kbps * 1000.0;
                    self.queue_kbit -= out;
                    sent += out;
                    self.window.0 += out * (1.0 - c.loss);
                    self.window.1 = self.window.1.min(queue_ms);
                    self.window.2 += 1;
                    queues.push(queue_ms);
                }
                if self.ms.is_multiple_of(20) {
                    let (kbit, queue_ms, samples) = std::mem::replace(&mut self.window, (0.0, f32::MAX, 0));
                    self.abr.on_feedback(
                        &FeedbackPayload {
                            latest_packet_seq: self.seq,
                            rtt_us: 5_000,
                            recv_bitrate_kbps: (kbit / 0.020) as u32,
                            loss_permille: (c.loss * 1000.0) as u16,
                            queue_min_us: (samples > 0).then_some((queue_ms * 1000.0) as u32),
                            ..Default::default()
                        },
                        now,
                    );
                }
            }
            queues.sort_by(f32::total_cmp);
            let n = (secs * 1000) as f32;
            Outcome {
                avg_wire_kbps: sent / n * 1000.0,
                p95_queue_ms: queues[queues.len() * 95 / 100],
                video_kbps: video / n * 1000.0,
            }
        }
    }

    #[test]
    fn fills_a_clean_link_without_bufferbloat() {
        let mut sim = Sim::new();
        sim.run(6, CLEAN);
        let o = sim.run(20, CLEAN);
        assert!(o.avg_wire_kbps > 42_000.0, "wasted capacity: {}", o.avg_wire_kbps);
        assert!(o.p95_queue_ms < 14.0, "standing queue: {} ms", o.p95_queue_ms);
    }

    #[test]
    fn interference_loss_does_not_cost_bitrate() {
        // The case that used to collapse a 400 Mbps link to the 2.5 Mbps floor.
        let mut sim = Sim::new();
        let c = Conditions { capacity_kbps: 400_000.0, loss: 0.05, stall: Some((900, 30)), activity: 1.0 };
        sim.run(6, c);
        let o = sim.run(10, c);
        assert!(o.avg_wire_kbps > 80_000.0, "collapsed to {}", o.avg_wire_kbps);
        assert!(sim.abr.decision(sim.t0 + Duration::from_millis(sim.ms)).protect_loss >= 0.045);
    }

    #[test]
    fn radio_stalls_do_not_cost_bitrate() {
        let mut sim = Sim::new();
        let c = Conditions { stall: Some((600, 40)), ..CLEAN };
        sim.run(6, c);
        let o = sim.run(20, c);
        // 40 ms of every 600 are unusable, so ~46.7 Mbps is the physical limit.
        assert!(o.avg_wire_kbps > 34_000.0, "got {}", o.avg_wire_kbps);
    }

    #[test]
    fn capacity_collapse_is_followed_within_half_a_second() {
        let mut sim = Sim::new();
        sim.run(8, CLEAN);
        let slow = Conditions { capacity_kbps: 12_000.0, ..CLEAN };
        sim.run(1, slow);
        let o = sim.run(4, slow);
        assert!(o.p95_queue_ms < 25.0, "queue never drained: {} ms", o.p95_queue_ms);
        assert!(o.avg_wire_kbps > 8_500.0, "over-corrected to {}", o.avg_wire_kbps);
        // ...and the bitrate returns once the link does.
        sim.run(5, CLEAN);
        let back = sim.run(4, CLEAN);
        assert!(back.avg_wire_kbps > 38_000.0, "stuck at {}", back.avg_wire_kbps);
    }

    #[test]
    fn queue_surge_cuts_before_the_standing_queue_settles() {
        let mut abr = AbrController::new(24_000, 2_500, 24_000, 90);
        let t0 = abr.last_feedback_at;
        let mut feedback = |ms, queue_min_us, recv_bitrate_kbps| {
            let now = t0 + Duration::from_millis(ms);
            abr.on_frame_sent(ms as u32, 60_000, now);
            let decision = abr.on_feedback(
                &FeedbackPayload {
                    latest_packet_seq: ms as u32,
                    rtt_us: 140_000,
                    recv_bitrate_kbps,
                    queue_min_us: Some(queue_min_us),
                    ..Default::default()
                },
                now,
            );
            (decision.state, abr.wire_kbps(), abr.last_cut_at)
        };
        for ms in [20, 40, 60] {
            let (state, kbps, cut_at) = feedback(ms, 1_000, 24_000);
            assert_ne!(state, CongestionState::Overusing);
            assert_eq!((kbps, cut_at), (24_000, t0));
        }
        let (state, kbps, cut_at) = feedback(80, 50_000, 12_000);
        assert_eq!(state, CongestionState::Overusing);
        assert_eq!(cut_at, t0 + Duration::from_millis(80));
        assert!(kbps <= 16_800, "surge left the budget at {kbps} kbps");
        assert_eq!(feedback(100, 80_000, 12_000).2, cut_at);
    }

    #[test]
    fn queue_surge_keeps_the_bitrate_floor() {
        let mut abr = AbrController::new(2_500, 2_500, 2_500, 90);
        let t0 = abr.last_feedback_at;
        for seq in 1..=4 {
            let now = t0 + Duration::from_millis(u64::from(seq) * 20);
            abr.on_frame_sent(seq, 6_250, now);
            let fb = FeedbackPayload {
                latest_packet_seq: seq,
                recv_bitrate_kbps: 2_500,
                queue_min_us: Some(if seq == 4 { 50_000 } else { 0 }),
                ..Default::default()
            };
            abr.on_feedback(&fb, now);
        }
        assert_eq!(abr.state, CongestionState::Overusing);
        assert_eq!(abr.wire_kbps(), 2_500);
        assert_eq!(abr.decision(abr.last_feedback_at).target_bitrate_kbps, 400);
    }

    #[test]
    fn severe_wan_loss_budgets_whole_shards_at_the_wire_floor() {
        let mut fec = crate::fec::FecCodecCache::new();
        for (wire, expected) in [(2_000, 477), (2_500, 787)] {
            let mut abr = AbrController::new(wire, wire, wire, 90);
            abr.set_remote_peer(true);
            let now = abr.last_feedback_at + Duration::from_millis(120);
            let decision = abr.on_feedback(
                &FeedbackPayload {
                    rtt_us: 80_000,
                    recv_bitrate_kbps: wire,
                    loss_permille: 250,
                    queue_min_us: Some(0),
                    ..Default::default()
                },
                now,
            );
            assert_eq!(abr.wire_kbps(), wire);
            assert_eq!(decision.target_bitrate_kbps, expected);

            // Verify the estimate against the sender's actual equal-size, padded shards.
            let mut wire_bytes = |kbps: u32| {
                let len = (kbps as usize * 125).div_ceil(90);
                let parity = parity_for(len.div_ceil(REMOTE_SHARD_PAYLOAD), decision.protect_loss, false);
                let (_, _, shards) = fec
                    .encode_frame_with_headroom_and_mtu(
                        &vec![0; len], parity, VIDEO_SHARD_OVERHEAD, REMOTE_SHARD_PAYLOAD,
                    )
                    .unwrap();
                shards.iter().map(Vec::len).sum::<usize>()
            };
            let budget = wire as usize * 125 / 90;
            assert!(wire_bytes(expected) <= budget);
            assert!(wire_bytes(expected + 1) > budget);
            assert!(wire_bytes(wire / 2) > budget);

            abr.on_route_change(now, Some(6_000));
            assert!(abr.decision(now).target_bitrate_kbps >= wire / 2);
        }
    }

    #[test]
    fn quiet_scene_keeps_its_budget_for_the_next_busy_one() {
        let mut sim = Sim::new();
        sim.run(8, CLEAN);
        let before = sim.abr.wire_kbps;
        sim.run(10, Conditions { activity: 0.05, stall: Some((700, 35)), ..CLEAN });
        assert!(sim.abr.wire_kbps > before * 0.8, "{before} -> {}", sim.abr.wire_kbps);
        assert!(sim.abr.wire_kbps < before * 1.3, "grew blind: {before} -> {}", sim.abr.wire_kbps);
    }

    #[test]
    fn parity_and_headers_come_out_of_the_wire_budget() {
        let mut sim = Sim::new();
        let c = Conditions { loss: 0.04, ..CLEAN };
        sim.run(6, c);
        let o = sim.run(5, c);
        assert!(o.video_kbps < o.avg_wire_kbps * 0.93, "parity not budgeted");
        assert!(o.video_kbps > o.avg_wire_kbps * 0.70, "too much parity: {} of {}", o.video_kbps, o.avg_wire_kbps);
    }

    #[test]
    fn user_cap_applies_immediately() {
        let mut sim = Sim::new();
        sim.run(5, CLEAN);
        sim.abr.set_max_bitrate_kbps(10_000);
        let now = sim.t0 + Duration::from_millis(sim.ms);
        assert!(sim.abr.decision(now).target_bitrate_kbps <= 10_000);
    }

    #[test]
    fn foreign_traffic_in_the_same_queue_does_not_starve_the_stream() {
        // Someone else's download keeps 25 ms in the router's queue whatever we do.
        let mut sim = Sim::new();
        let mut now = sim.t0;
        for seq in 0..(30_000 / 20) {
            now += Duration::from_millis(20);
            let kbps = sim.abr.wire_kbps as u32;
            sim.abr.on_frame_sent(seq, (kbps as f32 * 0.020 * 125.0) as usize, now);
            sim.abr.on_feedback(
                &FeedbackPayload {
                    rtt_us: 5_000,
                    recv_bitrate_kbps: kbps,
                    queue_min_us: Some(25_000),
                    ..Default::default()
                },
                now,
            );
        }
        assert!(sim.abr.wire_kbps > 8_000.0, "starved to {}", sim.abr.wire_kbps);
    }

    #[test]
    fn a_hitch_in_the_game_is_not_a_stall_of_the_link() {
        let mut sim = Sim::new();
        sim.run(8, CLEAN);
        let now = sim.t0 + Duration::from_millis(sim.ms);
        let full = sim.abr.decision(now).target_bitrate_kbps;
        let nothing_new =
            FeedbackPayload { latest_packet_seq: sim.seq, rtt_us: 5_000, queue_min_us: None, ..Default::default() };
        // Everything sent has arrived, and for 200 ms there is nothing to send.
        let mut hitch = now;
        for _ in 0..10 {
            hitch += Duration::from_millis(20);
            assert!(sim.abr.on_feedback(&nothing_new, hitch).target_bitrate_kbps > full * 9 / 10);
        }
        // A frame that does not get through is a different matter.
        sim.abr.on_frame_sent(sim.seq + 1, 50_000, hitch);
        let fresh = sim.abr.on_feedback(&nothing_new, hitch + Duration::from_millis(20));
        assert!(fresh.target_bitrate_kbps > full * 9 / 10);
        let stalled = sim.abr.on_feedback(&nothing_new, hitch + Duration::from_millis(80));
        assert!(stalled.target_bitrate_kbps < full / 3, "{full} -> {}", stalled.target_bitrate_kbps);
    }

    #[test]
    fn encoding_pauses_during_an_outage_and_resumes_after_it() {
        let mut abr = AbrController::new(24_000, 2_500, 120_000, 90);
        let frame = 24_000 / 8 * 11; // one frame's share of the budget
        let mut now = Instant::now();
        let mut sent = 0;
        // The client hears nothing for 200 ms.
        for seq in 1..=18 {
            now += Duration::from_millis(11);
            if abr.may_encode(now) {
                abr.on_frame_sent(seq, frame, now);
                sent = seq;
            }
        }
        assert!((6..=10).contains(&sent), "sent {sent} frames into a dead link");
        // Acknowledgement reopens the window at once...
        let ack = FeedbackPayload { latest_packet_seq: sent, queue_min_us: Some(0), ..Default::default() };
        abr.on_feedback(&ack, now);
        assert!(abr.may_encode(now));
        // ...and if everything was lost, so that nothing can ever be acknowledged, time does.
        for seq in 100..130 {
            abr.on_frame_sent(seq, frame, now);
        }
        assert!(!abr.may_encode(now));
        assert!(abr.may_encode(now + Duration::from_millis(260)));
    }

    #[test]
    fn seed_initial_rtt_sets_the_first_frame_flight_window() {
        let mut abr = AbrController::new(24_000, 2_500, 120_000, 90);
        let now = abr.last_feedback_at;
        abr.seed_initial_rtt_us(140_000, now);
        assert_eq!(abr.link_class(), LinkClass::RemoteWan);
        assert_eq!(abr.current_rtt_ms(), 140.0);

        let frame_bytes = 24_000 / 8 * 11;
        for seq in 1..=20 {
            let at = now + Duration::from_millis(u64::from(seq) * 11);
            assert!(abr.may_encode(at), "paused at frame {seq}");
            abr.on_frame_sent(seq, frame_bytes, at);
        }
        let stalled = now + Duration::from_millis(231);
        assert!(!abr.may_encode(stalled));
        abr.on_feedback(&FeedbackPayload { latest_packet_seq: 2, ..Default::default() }, stalled);
        assert!(abr.may_encode(stalled));
    }

    #[test]
    fn route_change_reclassifies_and_clears_path_history() {
        let mut abr = AbrController::new(24_000, 2_500, 120_000, 90);
        let mut now = abr.last_feedback_at;
        abr.seed_initial_rtt_us(1_000, now);
        for (rtt_us, class) in [(140_000, LinkClass::RemoteWan), (1_000, LinkClass::Wired)] {
            abr.queue_ms = [60.0; QUEUE_WINDOWS];
            abr.queue_limit_ms = 35.0;
            abr.queued_since = Some(now);
            abr.futile_cuts = 3;
            abr.last_cut_queue_ms = 30.0;
            abr.recv_kbps = [4_000.0; RATE_WINDOWS];
            abr.sent_kbps = [8_000.0; RATE_WINDOWS];
            abr.offered_kbps = [10_000.0; RATE_WINDOWS];
            abr.loss_fast = 0.12;
            abr.loss_slow = 0.06;
            abr.ceiling_kbps = Some(10_000.0);
            abr.state = CongestionState::Overusing;
            for seq in 1..=4 {
                abr.on_frame_sent(seq, 200_000, now);
            }
            assert!(!abr.may_encode(now));

            now += Duration::from_millis(20);
            abr.on_route_change(now, Some(rtt_us));
            assert_eq!(abr.link_class(), class);
            assert_eq!(abr.min_rtt_us, rtt_us);
            assert_eq!(abr.smoothed_rtt_us, rtt_us);
            assert!(abr.may_encode(now));
            assert!(abr.unacked.is_empty());
            assert_eq!(abr.waiting_since, None);
            assert_eq!(abr.queue_ms, [0.0; QUEUE_WINDOWS]);
            let expected_base = if class == LinkClass::RemoteWan { 14.0 } else { QUEUE_BASE_MS };
            assert_eq!(abr.queue_limit_ms, expected_base);
            assert_eq!(abr.queued_since, None);
            assert_eq!(abr.futile_cuts, 0);
            assert_eq!(abr.last_cut_queue_ms, f32::MAX);
            assert_eq!(abr.recv_kbps, [0.0; RATE_WINDOWS]);
            assert_eq!(abr.sent_kbps, [0.0; RATE_WINDOWS]);
            assert_eq!(abr.offered_kbps, [0.0; RATE_WINDOWS]);
            assert_eq!(abr.sent_bytes, 0);
            assert_eq!((abr.loss_fast, abr.loss_slow), (0.0, 0.0));
            assert_eq!(abr.ceiling_kbps, None);
            assert_eq!(abr.state, CongestionState::Normal);
            assert_eq!(abr.wire_kbps(), 24_000);
        }

        abr.on_route_change(now, None);
        assert_eq!(abr.min_rtt_us, u32::MAX);
        assert_eq!(abr.smoothed_rtt_us, u32::MAX);
        abr.seed_initial_rtt_us(u32::MAX, now);
        assert_eq!((abr.min_rtt_us, abr.smoothed_rtt_us), (500_000, 500_000));
        abr.on_route_change(now, Some(0));
        assert_eq!((abr.min_rtt_us, abr.smoothed_rtt_us), (500, 500));
    }

    /// A stall leaves a 500 ms queue reading behind. Once the client has everything and nothing new is sent, the
    /// queue is gone too, and the encoder must not stay throttled to a fifth of its budget.
    #[test]
    fn stale_queue_clears_when_unacked_drains_during_idle() {
        let mut abr = AbrController::new(40_000, 2_500, 120_000, 90);
        let mut now = Instant::now();
        let full = abr.decision(now).target_bitrate_kbps;
        abr.on_frame_sent(10, 40_000, now);
        now += Duration::from_millis(20);
        let stalled = FeedbackPayload {
            latest_packet_seq: 9,
            rtt_us: 5_000,
            queue_min_us: Some(500_000),
            ..Default::default()
        };
        let d = abr.on_feedback(&stalled, now);
        assert!(d.target_bitrate_kbps < full / 3, "setup: the queue should throttle, got {}", d.target_bitrate_kbps);

        // Frame 10 is acknowledged, then nothing new is sent or received.
        let idle = FeedbackPayload { latest_packet_seq: 10, rtt_us: 5_000, queue_min_us: None, ..Default::default() };
        for _ in 0..3 {
            now += Duration::from_millis(20);
            let d = abr.on_feedback(&idle, now);
            assert!(
                d.target_bitrate_kbps > full * 9 / 10,
                "stale queue kept throttling an idle, fully acknowledged link: {full} -> {}",
                d.target_bitrate_kbps
            );
        }
    }

    #[test]
    fn acknowledged_empty_window_does_not_throttle_idle_game() {
        let mut abr = AbrController::new(40_000, 2_500, 120_000, 90);
        let now = Instant::now();
        abr.on_frame_sent(10, 40_000, now);
        // Client received seq 10 earlier (feedback lost); next feedback has no new packets (queue_min_us = None)
        // but acknowledges seq 10.
        let ack_idle = FeedbackPayload {
            latest_packet_seq: 10,
            rtt_us: 5_000,
            queue_min_us: None,
            ..Default::default()
        };
        let d = abr.on_feedback(&ack_idle, now + Duration::from_millis(120));
        assert!(
            d.target_bitrate_kbps > 35_000,
            "idle game after ack must not be crushed to 20%: got {}",
            d.target_bitrate_kbps
        );
    }

    #[test]
    fn remote_peer_uses_remote_wan_even_at_low_rtt() {
        let mut abr = AbrController::new(12_000, 2_500, 65_000, 90);
        let now = Instant::now();
        abr.seed_initial_rtt_us(6_000, now);
        assert_eq!(abr.link_class(), LinkClass::WifiLan);
        assert!((abr.decision(now).protect_loss - 0.002).abs() < 1e-6);

        abr.set_remote_peer(true);
        assert_eq!(abr.link_class(), LinkClass::RemoteWan);
        assert!((abr.decision(now).protect_loss - 0.005).abs() < 1e-6);

        abr.set_remote_peer(false);
        assert_eq!(abr.link_class(), LinkClass::WifiLan);
        assert!((abr.decision(now).protect_loss - 0.002).abs() < 1e-6);
    }

    #[test]
    fn remote_wan_avoids_zero_padding_collapse_and_scales_surge_cooldown() {
        let mut abr = AbrController::new(20_000, 2_500, 40_000, 60);
        let t0 = abr.last_feedback_at;
        abr.set_remote_peer(true);
        abr.seed_initial_rtt_us(200_000, t0);
        // First feedback reports 20 Mbps and a sudden 80 ms queue spike: should cut once,
        // NOT collapse using zero-padded median (would be ~4 Mbps before fix).
        let now1 = t0 + Duration::from_millis(20);
        abr.on_frame_sent(1, 50_000, now1);
        abr.on_feedback(
            &FeedbackPayload {
                latest_packet_seq: 1,
                rtt_us: 200_000,
                recv_bitrate_kbps: 20_000,
                queue_min_us: Some(80_000),
                ..Default::default()
            },
            now1,
        );
        let after_first = abr.wire_kbps();
        assert!(after_first >= 12_000, "zero-padded median crushed rate to {after_first}");
        // A second spike 100 ms later must wait for the RTT-scaled surge cooldown (280 ms).
        let now2 = now1 + Duration::from_millis(100);
        abr.on_frame_sent(2, 50_000, now2);
        abr.on_feedback(
            &FeedbackPayload {
                latest_packet_seq: 2,
                rtt_us: 200_000,
                recv_bitrate_kbps: 14_000,
                queue_min_us: Some(120_000),
                ..Default::default()
            },
            now2,
        );
        assert_eq!(abr.wire_kbps(), after_first, "must not cut twice within one 200 ms RTT");
    }

    #[test]
    fn remote_wan_random_loss_and_futile_cuts_do_not_collapse() {
        let mut abr = AbrController::new(20_000, 2_500, 40_000, 60);
        let mut now = abr.last_feedback_at;
        abr.set_remote_peer(true);
        abr.seed_initial_rtt_us(150_000, now);
        // 5% non-congestive random loss on WAN must not trigger loss cuts.
        for seq in 1..=200u32 {
            now += Duration::from_millis(20);
            abr.on_frame_sent(seq, 50_000, now);
            abr.on_feedback(
                &FeedbackPayload {
                    latest_packet_seq: seq,
                    rtt_us: 150_000,
                    recv_bitrate_kbps: 19_000,
                    loss_permille: 50,
                    queue_min_us: Some(2_000),
                    ..Default::default()
                },
                now,
            );
        }
        assert!(abr.wire_kbps() >= 18_000, "5% random WAN loss collapsed rate to {}", abr.wire_kbps());

        // Persistent 30 ms external queue across many settle windows must hold/recover, not spiral to floor.
        let mut abr2 = AbrController::new(20_000, 2_500, 40_000, 60);
        let mut t = abr2.last_feedback_at;
        abr2.set_remote_peer(true);
        abr2.seed_initial_rtt_us(150_000, t);
        for seq in 1..=300u32 {
            t += Duration::from_millis(20);
            let kbps = abr2.wire_kbps();
            abr2.on_frame_sent(seq, (kbps as f32 * 0.020 * 125.0) as usize, t);
            abr2.on_feedback(
                &FeedbackPayload {
                    latest_packet_seq: seq,
                    rtt_us: 150_000,
                    recv_bitrate_kbps: kbps,
                    queue_min_us: Some(30_000),
                    ..Default::default()
                },
                t,
            );
        }
        assert!(abr2.wire_kbps() > 5_000, "futile cuts collapsed RemoteWan to {}", abr2.wire_kbps());
    }
}
