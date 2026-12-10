use crate::packet::FeedbackPayload;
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
    /// Home Wi-Fi / Double-hop Wi-Fi (1.5 .. 16 ms min RTT)
    WifiLan,
    /// Remote WAN / Cellular / Hotel Wi-Fi (> 16 ms min RTT)
    RemoteWan,
}

#[derive(Debug, Clone, Copy)]
pub struct AbrDecision {
    pub target_bitrate_kbps: u32,
    pub cpb_size_kb: u32,
    pub fec_ratio: f32,
    pub state: CongestionState,
    pub link_class: LinkClass,
    pub is_lan_like: bool,
}

/// 4-bucket sliding 20-second minimum filter (BBR-style) so `min_rtt_us` adapts cleanly
/// when moving between rooms WITHOUT ever getting poisoned by a momentary congestion spike!
#[derive(Debug, Clone)]
struct MinWindowFilter {
    epoch: Instant,
    bucket_ms: u64,
    buckets: [(u64, u32); 4],
}

impl MinWindowFilter {
    fn new(now: Instant, bucket_ms: u64) -> Self {
        Self {
            epoch: now,
            bucket_ms: bucket_ms.max(1_000),
            buckets: [(u64::MAX, u32::MAX); 4],
        }
    }

    fn observe(&mut self, val: u32, now: Instant) -> u32 {
        if val == 0 {
            return self.current_min(now);
        }
        let b_idx = now.duration_since(self.epoch).as_millis() as u64 / self.bucket_ms;
        let slot = (b_idx % 4) as usize;
        if self.buckets[slot].0 != b_idx {
            self.buckets[slot] = (b_idx, val);
        } else if val < self.buckets[slot].1 {
            self.buckets[slot].1 = val;
        }
        self.current_min(now)
    }

    fn current_min(&self, now: Instant) -> u32 {
        let cur_idx = now.duration_since(self.epoch).as_millis() as u64 / self.bucket_ms;
        let mut best = u32::MAX;
        for &(idx, v) in &self.buckets {
            if idx != u64::MAX && cur_idx.saturating_sub(idx) < 4 && v < best {
                best = v;
            }
        }
        best
    }
}

/// BBR-inspired Queue-Minimizing ABR + Wire-Budgeted Proactive Adaptive FEC controller.
///
/// Hardened for multi-room double-hop Wi-Fi (`PC Wi-Fi -> Router -> Steam Deck Wi-Fi`) AND WAN:
/// - Tracks total **wire bitrate** (`video + FEC`), dividing encoder bitrate by `(1 + fec_ratio)`
///   so ramping up FEC under loss NEVER increases total Wi-Fi wire traffic!
/// - Uses BOTH 3-sample median RTT queueing delay AND per-packet downlink one-way queueing delay
///   (`fb.delay_delta_us`) so downlink Wi-Fi bufferbloat is detected within 35ms even if pings drop
///   or frames are incomplete.
/// - Uses a 4-bucket sliding 20s `MinWindowFilter` so `min_rtt_us` adapts smoothly when walking
///   to another room without ever being poisoned by a congestion spike.
/// - Remembers a BBR-style `soft_ceiling_kbps` after backoff so bitrate locks smoothly right below
///   the room's clean Wi-Fi ceiling instead of oscillating into bufferbloat every 1.5s.
/// - Reacts immediately to unrecovered frame drops (`on_keyframe_loss_pli`) by stepping down wire
///   bitrate and raising FEC protection.
pub struct AbrController {
    min_bitrate_kbps: u32,
    max_bitrate_kbps: u32,
    /// Total UDP wire budget (video + FEC parity).
    wire_bitrate_kbps: f32,
    fec_ratio: f32,

    min_rtt_win: MinWindowFilter,
    min_rtt_us: u32,
    qdelay_hist: [u32; 3],
    qdelay_idx: usize,
    owd_hist: [u32; 3],
    owd_idx: usize,
    ewma_loss: f32,
    overuse_streak: u8,
    clean_streak: u16,

    soft_ceiling: Option<(f32, Instant)>,
    last_decrease_at: Instant,
    last_increase_at: Instant,
    last_pli_backoff_at: Instant,
    probe_cooldown_until: Instant,
    state: CongestionState,
}

fn median3(a: u32, b: u32, c: u32) -> u32 {
    let mut v = [a, b, c];
    v.sort_unstable();
    v[1]
}

impl AbrController {
    pub fn new(initial_kbps: u32, min_kbps: u32, max_kbps: u32) -> Self {
        let now = Instant::now();
        let min_b = min_kbps.max(2_000);
        let max_b = max_kbps.max(min_b);
        Self {
            min_bitrate_kbps: min_b,
            max_bitrate_kbps: max_b,
            wire_bitrate_kbps: initial_kbps.clamp(min_b, max_b) as f32,
            fec_ratio: 0.10,
            min_rtt_win: MinWindowFilter::new(now, 5_000),
            min_rtt_us: u32::MAX,
            qdelay_hist: [0; 3],
            qdelay_idx: 0,
            owd_hist: [0; 3],
            owd_idx: 0,
            ewma_loss: 0.0,
            overuse_streak: 0,
            clean_streak: 0,
            soft_ceiling: None,
            last_decrease_at: now - Duration::from_secs(2),
            last_increase_at: now,
            last_pli_backoff_at: now - Duration::from_secs(2),
            probe_cooldown_until: now,
            state: CongestionState::Normal,
        }
    }

    pub fn link_class(&self) -> LinkClass {
        if self.min_rtt_us < 1_500 {
            LinkClass::Wired
        } else if self.min_rtt_us <= 18_000 || self.min_rtt_us == u32::MAX {
            LinkClass::WifiLan
        } else {
            LinkClass::RemoteWan
        }
    }

    /// Called when the client requests an emergency keyframe (PLI) after a dropped frame failed both
    /// FEC and NACK. Steps down wire bitrate decisively and boosts FEC so the recovery keyframe lands cleanly!
    pub fn on_keyframe_loss_pli(&mut self, now: Instant) -> AbrDecision {
        if now.duration_since(self.last_pli_backoff_at) >= Duration::from_millis(600) {
            self.last_pli_backoff_at = now;
            self.state = CongestionState::Overusing;
            self.clean_streak = 0;
            let prev = self.wire_bitrate_kbps;
            self.soft_ceiling = Some((
                (prev * 0.85).max(self.min_bitrate_kbps as f32),
                now + Duration::from_secs(12),
            ));
            self.wire_bitrate_kbps = (prev * 0.82)
                .clamp(self.min_bitrate_kbps as f32, self.max_bitrate_kbps as f32);
            self.fec_ratio = self.fec_ratio.max(0.18).min(0.35);
            self.last_decrease_at = now;
            self.last_increase_at = now;
            self.probe_cooldown_until = now + Duration::from_secs(3);
        }
        self.current_decision()
    }

    pub fn on_feedback(&mut self, fb: &FeedbackPayload, now: Instant) -> AbrDecision {
        if fb.rtt_us > 0 {
            self.min_rtt_us = self.min_rtt_win.observe(fb.rtt_us, now);
        }

        let raw_qdelay = if self.min_rtt_us < u32::MAX && fb.rtt_us >= self.min_rtt_us {
            fb.rtt_us - self.min_rtt_us
        } else {
            0
        };
        self.qdelay_hist[self.qdelay_idx] = raw_qdelay;
        self.qdelay_idx = (self.qdelay_idx + 1) % 3;
        let med_qdelay_us = median3(self.qdelay_hist[0], self.qdelay_hist[1], self.qdelay_hist[2]);

        // Downlink one-way queueing delay (measured on every received video shard, immune to ping loss!)
        let raw_owd_q = fb.delay_delta_us.max(0) as u32;
        self.owd_hist[self.owd_idx] = raw_owd_q;
        self.owd_idx = (self.owd_idx + 1) % 3;
        let med_owd_us = median3(self.owd_hist[0], self.owd_hist[1], self.owd_hist[2]);

        let effective_qdelay_us = med_qdelay_us.max(med_owd_us);

        let loss = (fb.loss_permille as f32) / 1000.0;
        // Fast attack on sudden loss bursts, smooth decay on clean intervals
        self.ewma_loss = if loss > self.ewma_loss {
            0.55 * self.ewma_loss + 0.45 * loss
        } else {
            0.80 * self.ewma_loss + 0.20 * loss
        };

        // Distinguish real Wi-Fi congestion (queue buildup or heavy >=6% tail-drop) from mild
        // random RF/wall interference (1-4% loss with <12ms queue):
        // - Real congestion: cut wire bitrate decisively!
        // - Mild RF loss without queue buildup: HOLD wire bitrate & ramp FEC armor (FEC + NACK heal it
        //   at full sharpness instead of needlessly crushing bitrate down to 2.5 Mbps!).
        let severe_loss = loss >= 0.060
            || (loss >= 0.020 && effective_qdelay_us > 12_000)
            || (loss >= 0.045 && self.ewma_loss >= 0.035);
        let heavy_queue = effective_qdelay_us > 35_000;
        let delay_overuse = effective_qdelay_us > 16_000;
        let mild_queue = effective_qdelay_us > 8_000
            || loss > 0.004
            || self.ewma_loss >= 0.012
            || fb.fec_recovered >= 2;

        if severe_loss || delay_overuse {
            self.overuse_streak = self.overuse_streak.saturating_add(1);
            self.clean_streak = 0;
        } else {
            self.overuse_streak = 0;
            if loss == 0.0 && fb.fec_recovered == 0 && effective_qdelay_us < 8_000 {
                self.clean_streak = self.clean_streak.saturating_add(1);
            } else {
                self.clean_streak = 0;
            }
        }

        if severe_loss || heavy_queue || self.overuse_streak >= 2 {
            self.state = CongestionState::Overusing;
            if now.duration_since(self.last_decrease_at) >= Duration::from_millis(180) {
                let prev = self.wire_bitrate_kbps;
                let factor = if severe_loss {
                    (1.0 - 0.85 * loss.max(self.ewma_loss)).clamp(0.68, 0.86)
                } else if heavy_queue {
                    0.78
                } else {
                    0.86
                };
                let mut next = prev * factor;
                // App-limited guard (BBR-style): only treat `recv_bitrate_kbps` as a link ceiling
                // when the encoder was actually sending substantial traffic (>=45% of wire budget),
                // otherwise a single jitter spike on a quiet menu/desktop screen would crush bitrate to floor!
                if fb.recv_bitrate_kbps > 0
                    && (severe_loss || heavy_queue)
                    && (fb.recv_bitrate_kbps as f32) >= prev * 0.45
                {
                    let cap = ((fb.recv_bitrate_kbps as f32) * 0.92).max(prev * 0.65);
                    if cap < next {
                        next = cap;
                    }
                }
                self.soft_ceiling = Some((
                    (prev * 0.88).max(self.min_bitrate_kbps as f32),
                    now + Duration::from_secs(12),
                ));
                self.wire_bitrate_kbps =
                    next.clamp(self.min_bitrate_kbps as f32, self.max_bitrate_kbps as f32);
                log::debug!(
                    "ABR cut {:.0}->{:.0} kbps [{}] rtt={}us min_rtt={}us med_q={}us med_owd={}us loss={:.1}% ewma_loss={:.1}% recv={}kbps",
                    prev,
                    self.wire_bitrate_kbps,
                    if severe_loss { "loss" } else if heavy_queue { "heavy_queue" } else { "delay_streak" },
                    fb.rtt_us,
                    self.min_rtt_us,
                    med_qdelay_us,
                    med_owd_us,
                    loss * 100.0,
                    self.ewma_loss * 100.0,
                    fb.recv_bitrate_kbps
                );
                self.last_decrease_at = now;
                self.last_increase_at = now;
                let cooldown_ms = if severe_loss || heavy_queue { 2800 } else { 2000 };
                self.probe_cooldown_until = now + Duration::from_millis(cooldown_ms);
            }
        } else if mild_queue {
            self.state = CongestionState::Hold;
        } else {
            self.state = CongestionState::Normal;
            let active_ceiling = self
                .soft_ceiling
                .and_then(|(c, exp)| if now < exp { Some(c) } else { None });
            let above_ceiling = active_ceiling.is_some_and(|c| self.wire_bitrate_kbps >= c);
            let min_inc_gap = if above_ceiling {
                Duration::from_millis(600)
            } else {
                match self.link_class() {
                    LinkClass::Wired => Duration::from_millis(180),
                    LinkClass::WifiLan => Duration::from_millis(220),
                    LinkClass::RemoteWan => Duration::from_millis(260),
                }
            };

            if now >= self.probe_cooldown_until
                && now.duration_since(self.last_increase_at) >= min_inc_gap
            {
                let next = if above_ceiling {
                    // Gently probe above recent Wi-Fi cliff without triggering another bufferbloat spike
                    self.wire_bitrate_kbps * 1.025 + 250.0
                } else {
                    match self.link_class() {
                        LinkClass::Wired => self.wire_bitrate_kbps * 1.15 + 2_500.0,
                        LinkClass::WifiLan => self.wire_bitrate_kbps * 1.08 + 800.0,
                        LinkClass::RemoteWan => self.wire_bitrate_kbps * 1.05 + 500.0,
                    }
                };
                self.wire_bitrate_kbps =
                    next.clamp(self.min_bitrate_kbps as f32, self.max_bitrate_kbps as f32);
                self.last_increase_at = now;
            }
        }

        // Proactive Wi-Fi FEC Shield:
        // - Wired/loopback (<1.5ms RTT & 0% loss): 0% FEC
        // - Home Wi-Fi (1.5..18ms RTT): 10% initially, slimming to 6% after ~6s of 0% loss & 0 FEC heals
        // - Remote WAN (>18ms RTT): 12% baseline, dynamically scaling up to 35% on heavy loss
        let baseline_fec: f32 = match self.link_class() {
            LinkClass::Wired => 0.0,
            LinkClass::WifiLan => {
                if self.clean_streak > 170 {
                    0.06
                } else {
                    0.10
                }
            }
            LinkClass::RemoteWan => 0.12,
        };
        let loss_fec = if self.ewma_loss > 0.002 || loss > 0.003 || fb.fec_recovered > 0 {
            let base = if fb.fec_recovered > 0 { 0.12 } else { 0.10 };
            (self.ewma_loss.max(loss) * 2.8 + base).clamp(base, 0.35)
        } else {
            0.0
        };
        let target_fec = baseline_fec.max(loss_fec);

        if target_fec > self.fec_ratio {
            self.fec_ratio = target_fec;
        } else {
            self.fec_ratio = self.fec_ratio * 0.96 + target_fec * 0.04;
            if self.fec_ratio < 0.01 {
                self.fec_ratio = 0.0;
            }
        }

        self.current_decision()
    }

    pub fn set_max_bitrate_kbps(&mut self, max_kbps: u32) {
        self.max_bitrate_kbps = max_kbps.max(self.min_bitrate_kbps);
        if self.wire_bitrate_kbps > self.max_bitrate_kbps as f32 {
            self.wire_bitrate_kbps = self.max_bitrate_kbps as f32;
        }
    }

    pub fn current_decision(&self) -> AbrDecision {
        // CRITICAL: Subtract FEC parity overhead from the video encoder target so that
        // `encoder_bitrate * (1 + fec_ratio) <= wire_bitrate_kbps`!
        let enc_kbps = (self.wire_bitrate_kbps / (1.0 + self.fec_ratio))
            .round()
            .clamp(self.min_bitrate_kbps as f32, self.max_bitrate_kbps as f32) as u32;
        let cpb_size_kb = ((enc_kbps as f64 * 0.045).round() as u32).clamp(600, 1_500);
        let link_class = self.link_class();
        let is_lan_like = link_class != LinkClass::RemoteWan && self.ewma_loss < 0.005;
        AbrDecision {
            target_bitrate_kbps: enc_kbps,
            cpb_size_kb,
            fec_ratio: self.fec_ratio,
            state: self.state,
            link_class,
            is_lan_like,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abr_ignores_isolated_wifi_spike_but_backs_off_on_sustained_queue() {
        let mut abr = AbrController::new(40_000, 6_000, 100_000);
        let t0 = Instant::now();

        let clean = FeedbackPayload {
            rtt_us: 4_000,
            delay_delta_us: 1_000,
            loss_permille: 0,
            recv_bitrate_kbps: 40_000,
            ..Default::default()
        };
        let d0 = abr.on_feedback(&clean, t0);
        assert_eq!(d0.state, CongestionState::Normal);
        assert_eq!(d0.link_class, LinkClass::WifiLan);
        assert!(d0.fec_ratio >= 0.06);

        // Single isolated Wi-Fi beacon spike (+35ms) -> median filter ignores it!
        let spike = FeedbackPayload {
            rtt_us: 39_000,
            delay_delta_us: 4_000,
            loss_permille: 0,
            recv_bitrate_kbps: 40_000,
            ..Default::default()
        };
        let d_spike = abr.on_feedback(&spike, t0 + Duration::from_millis(50));
        assert_ne!(d_spike.state, CongestionState::Overusing);

        // Real sustained congestion (+30ms queue + 5% loss)
        let congested = FeedbackPayload {
            rtt_us: 34_000,
            delay_delta_us: 14_000,
            loss_permille: 50,
            recv_bitrate_kbps: 24_000,
            ..Default::default()
        };
        let _ = abr.on_feedback(&congested, t0 + Duration::from_millis(200));
        let d1 = abr.on_feedback(&congested, t0 + Duration::from_millis(240));
        assert_eq!(d1.state, CongestionState::Overusing);
        assert!(d1.target_bitrate_kbps < 35_000);
        assert!(d1.fec_ratio >= 0.18);

        // After cooldown, link recovers cleanly and ramps back up
        let mut t = t0 + Duration::from_millis(3200);
        let mut last = d1;
        for _ in 0..16 {
            last = abr.on_feedback(&clean, t);
            t += Duration::from_millis(250);
        }
        assert_eq!(last.state, CongestionState::Normal);
        assert!(last.target_bitrate_kbps > d1.target_bitrate_kbps);
    }

    #[test]
    fn abr_subtracts_fec_from_encoder_budget() {
        let mut abr = AbrController::new(25_000, 2_500, 65_000);
        let t0 = Instant::now();
        let d_clean = abr.on_feedback(
            &FeedbackPayload {
                rtt_us: 6_000,
                recv_bitrate_kbps: 25_000,
                ..Default::default()
            },
            t0,
        );
        // Encoder bitrate * (1 + fec_ratio) must never exceed wire budget (~25 Mbps)
        let wire_est = (d_clean.target_bitrate_kbps as f32) * (1.0 + d_clean.fec_ratio);
        assert!(wire_est <= 25_500.0, "wire_est={wire_est}");

        // Under 8% loss, FEC ramps up AND total wire traffic strictly drops!
        let d_loss = abr.on_feedback(
            &FeedbackPayload {
                rtt_us: 12_000,
                loss_permille: 80,
                recv_bitrate_kbps: 20_000,
                ..Default::default()
            },
            t0 + Duration::from_millis(220),
        );
        assert!(d_loss.fec_ratio >= 0.25);
        let wire_after = (d_loss.target_bitrate_kbps as f32) * (1.0 + d_loss.fec_ratio);
        assert!(
            wire_after < wire_est * 0.85,
            "adding FEC must reduce net wire traffic: before={wire_est}, after={wire_after}"
        );
    }

    #[test]
    fn abr_reacts_to_downlink_owd_queue_even_with_flat_rtt() {
        let mut abr = AbrController::new(40_000, 2_500, 65_000);
        let t0 = Instant::now();
        let base = abr.on_feedback(
            &FeedbackPayload {
                rtt_us: 8_000,
                delay_delta_us: 1_000,
                recv_bitrate_kbps: 40_000,
                ..Default::default()
            },
            t0,
        );
        // Ping RTT stays flat (e.g. ping dropped!), but per-packet OWD queue jumps to 45ms!
        let bloated = FeedbackPayload {
            rtt_us: 8_000,
            delay_delta_us: 45_000,
            recv_bitrate_kbps: 22_000,
            ..Default::default()
        };
        let _ = abr.on_feedback(&bloated, t0 + Duration::from_millis(50));
        let d = abr.on_feedback(&bloated, t0 + Duration::from_millis(220));
        assert_eq!(d.state, CongestionState::Overusing);
        assert!(d.target_bitrate_kbps < base.target_bitrate_kbps);
    }

    #[test]
    fn abr_min_rtt_window_never_poisoned_by_congestion_spike() {
        let mut abr = AbrController::new(30_000, 2_500, 65_000);
        let t0 = Instant::now();
        // Clean baseline at 5ms RTT across 0..18s
        for s in (0..18).step_by(3) {
            let _ = abr.on_feedback(
                &FeedbackPayload {
                    rtt_us: 5_000,
                    recv_bitrate_kbps: 30_000,
                    ..Default::default()
                },
                t0 + Duration::from_secs(s),
            );
        }
        // At t=26s (past old 25s hard reset!), hit 55ms RTT congestion -> min_rtt still remembers 5ms from t=15s!
        let _ = abr.on_feedback(
            &FeedbackPayload {
                rtt_us: 55_000,
                recv_bitrate_kbps: 20_000,
                ..Default::default()
            },
            t0 + Duration::from_secs(26),
        );
        let d = abr.on_feedback(
            &FeedbackPayload {
                rtt_us: 55_000,
                recv_bitrate_kbps: 20_000,
                ..Default::default()
            },
            t0 + Duration::from_secs(26) + Duration::from_millis(220),
        );
        assert_eq!(d.state, CongestionState::Overusing);
    }

    #[test]
    fn abr_pli_steps_down_bitrate_and_boosts_fec() {
        let mut abr = AbrController::new(35_000, 2_500, 65_000);
        let t0 = Instant::now();
        let before = abr.current_decision();
        let after = abr.on_keyframe_loss_pli(t0 + Duration::from_secs(2));
        assert_eq!(after.state, CongestionState::Overusing);
        assert!(after.fec_ratio >= 0.18);
        assert!(after.target_bitrate_kbps < before.target_bitrate_kbps);
    }

    #[test]
    fn abr_holds_bitrate_and_boosts_fec_on_mild_rf_loss_without_queue() {
        let mut abr = AbrController::new(24_000, 2_500, 65_000);
        let t0 = Instant::now();
        // Establish 8ms baseline RTT
        let _ = abr.on_feedback(
            &FeedbackPayload {
                rtt_us: 8_000,
                delay_delta_us: 1_000,
                recv_bitrate_kbps: 24_000,
                ..Default::default()
            },
            t0,
        );
        // 3% random RF loss through a wall, but NO queueing delay (RTT still 10ms, OWD queue 2ms)
        let mut last = abr.current_decision();
        for i in 1..=6 {
            last = abr.on_feedback(
                &FeedbackPayload {
                    rtt_us: 10_000,
                    delay_delta_us: 2_000,
                    loss_permille: 30,
                    fec_recovered: 2,
                    recv_bitrate_kbps: 23_000,
                    ..Default::default()
                },
                t0 + Duration::from_millis(i * 220),
            );
        }
        // Should HOLD wire bitrate (not crash to floor!) while ramping FEC >= 18%
        assert_eq!(last.state, CongestionState::Hold);
        assert!(last.fec_ratio >= 0.18, "fec={}", last.fec_ratio);
        assert!(
            last.target_bitrate_kbps >= 18_000,
            "mild RF loss without queue shouldn't crush bitrate: got {}",
            last.target_bitrate_kbps
        );
    }
}
