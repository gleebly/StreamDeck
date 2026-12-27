use crate::abr::LinkClass;
use crate::{MAX_SHARD_PAYLOAD, REMOTE_SHARD_PAYLOAD, VIDEO_SHARD_OVERHEAD};
use std::time::{Duration, Instant};

/// How fast a frame goes out on home Wi-Fi. A frame is only complete with its last packet, so spreading a small one over
/// milliseconds is pure delay. Measured from PC to Deck over two weak hops (-77 dBm, 288 Mbps link rate): next to a
/// fixed 4.8 ms per frame, 200 Mbps delivered 10 packets 4 ms, 30 packets 3 ms and 55 packets 1 ms sooner on average,
/// resends included. 400 Mbps and more gained little and lost up to three times the packets.
const WIFI_PACE_MBPS: u64 = 200;

/// Wi-Fi 6 A-MPDU-aware, zero-spin micro-batch packet pacer.
///
/// Key physics insight for double-hop Wi-Fi (`PC Wi-Fi -> Router -> Steam Deck Wi-Fi`):
/// - Blasting 60 packets in 1ms overflows the router's TX ring, causing 20-40ms bufferbloat & retries.
/// - Sending 1 packet at a time with busy-spin burns 20% CPU and breaks Wi-Fi 6 A-MPDU aggregation.
/// - Micro-batches (4-6 packets via `sendmmsg`) at `WIFI_PACE_MBPS` keep router queues short, suit Wi-Fi 6 hardware
///   aggregation, AND use <0.5% CPU (pure OS hrtimer sleep, zero busy-spinning!). Large frames go faster than that, so
///   that they still take at most 4.8 ms (6.5 ms for keyframes).
pub struct FramePacer {
    frame_interval: Duration,
    next_frame_at: Option<Instant>,
}

#[derive(Debug, Clone, Copy)]
pub struct BatchPlan {
    pub batch_size: usize,
    pub batch_spacing: Duration,
}

impl FramePacer {
    pub fn new(fps: u16) -> Self {
        let fps = fps.max(30) as u64;
        Self {
            frame_interval: Duration::from_micros(1_000_000 / fps),
            next_frame_at: None,
        }
    }

    pub fn plan(&self, shard_count: usize, link: LinkClass) -> BatchPlan {
        self.plan_frame(shard_count, link, false)
    }

    /// Computes an A-MPDU-friendly micro-batch pacing plan using a default remote pacing rate.
    pub fn plan_frame(&self, shard_count: usize, link: LinkClass, is_keyframe: bool) -> BatchPlan {
        self.plan_frame_at_rate(shard_count, link, is_keyframe, 20_000)
    }

    /// Computes an A-MPDU-friendly micro-batch pacing plan scaled to `wire_kbps` on remote links.
    /// Small remote frames go out cleanly at ~2x `wire_kbps` (no 6 ms artificial sleep cliff on 6-shard frames),
    /// while large keyframes stay spread across the frame window so they never burst at 75-150 Mbps into slow uplinks.
    pub fn plan_frame_at_rate(
        &self,
        shard_count: usize,
        link: LinkClass,
        is_keyframe: bool,
        wire_kbps: u32,
    ) -> BatchPlan {
        let interval_us = self.frame_interval.as_micros() as u64;
        match link {
            LinkClass::Wired => {
                if shard_count <= 12 {
                    return BatchPlan {
                        batch_size: shard_count.max(1),
                        batch_spacing: Duration::ZERO,
                    };
                }
                let batch_size = 12;
                let batches = shard_count.div_ceil(batch_size);
                if batches <= 1 {
                    return BatchPlan {
                        batch_size: shard_count.max(1),
                        batch_spacing: Duration::ZERO,
                    };
                }
                let budget_us = (interval_us / 10).min(1_000);
                BatchPlan {
                    batch_size,
                    batch_spacing: Duration::from_micros(budget_us / ((batches - 1) as u64)),
                }
            }
            LinkClass::WifiLan => {
                if shard_count <= 4 {
                    return BatchPlan {
                        batch_size: shard_count.max(1),
                        batch_spacing: Duration::ZERO,
                    };
                }
                // Smaller 4-packet batches for keyframes / 5-6 for P-frames prevent AP TX ring drops
                // through walls where MCS/airtime is tighter.
                let batch_size = if is_keyframe && shard_count > 16 {
                    4
                } else if shard_count > 36 {
                    6
                } else {
                    5
                };
                let batches = shard_count.div_ceil(batch_size);
                if batches <= 1 {
                    return BatchPlan {
                        batch_size: shard_count.max(1),
                        batch_spacing: Duration::ZERO,
                    };
                }
                let frac = if is_keyframe { 0.58 } else { 0.44 };
                let max_cap = if is_keyframe { 6_500 } else { 4_800 };
                let budget_us = ((interval_us as f64) * frac) as u64;
                let budget_us = budget_us.min(max_cap);
                let batch_bits = (batch_size * (MAX_SHARD_PAYLOAD + VIDEO_SHARD_OVERHEAD) * 8) as u64;
                let spacing_us = (budget_us / ((batches - 1) as u64)).min(batch_bits / WIFI_PACE_MBPS);
                BatchPlan { batch_size, batch_spacing: Duration::from_micros(spacing_us) }
            }
            LinkClass::RemoteWan => {
                if shard_count <= 4 {
                    return BatchPlan {
                        batch_size: shard_count.max(1),
                        batch_spacing: Duration::ZERO,
                    };
                }
                let batch_size = if is_keyframe { 4 } else { 5 };
                let batches = shard_count.div_ceil(batch_size);
                if batches <= 1 {
                    return BatchPlan {
                        batch_size: shard_count.max(1),
                        batch_spacing: Duration::ZERO,
                    };
                }
                let frac = if is_keyframe { 0.80 } else { 0.55 };
                let max_cap = if is_keyframe { 10_000 } else { 6_000 };
                let budget_us = (((interval_us as f64) * frac) as u64).min(max_cap);
                let pace_kbps = (u64::from(wire_kbps).saturating_mul(2)).clamp(25_000, 150_000);
                let batch_bits = (batch_size * (REMOTE_SHARD_PAYLOAD + VIDEO_SHARD_OVERHEAD) * 8) as u64;
                let rate_spacing_us = (batch_bits * 1_000) / pace_kbps;
                let spacing_us = (budget_us / ((batches - 1) as u64)).min(rate_spacing_us);
                BatchPlan {
                    batch_size,
                    batch_spacing: Duration::from_micros(spacing_us),
                }
            }
        }
    }

    /// Pace WAN frames and large Wi-Fi bursts, reserving a start slot for the next frame.
    pub fn plan_frame_paced(
        &mut self,
        shard_count: usize,
        link: LinkClass,
        is_keyframe: bool,
        wire_kbps: u32,
        now: Instant,
    ) -> (Instant, BatchPlan) {
        let start = self
            .next_frame_at
            .take()
            .map_or(now, |slot| slot.max(now))
            .min(now + self.frame_interval);
        let interval_us = self.frame_interval.as_micros() as u64;
        let (batch_size, shard_payload, pace_kbps, budget_us) = match link {
            LinkClass::RemoteWan if shard_count > 4 => {
                let batch_size = if is_keyframe { 4 } else { 5 };
                let pace_kbps = (u64::from(wire_kbps) * 3 / 2).clamp(15_000, 120_000);
                let budget_us = if is_keyframe {
                    (interval_us * 5 / 2).min(28_000)
                } else {
                    (interval_us * 55 / 100).min(8_000)
                };
                (batch_size, REMOTE_SHARD_PAYLOAD, pace_kbps, budget_us)
            }
            LinkClass::WifiLan if shard_count > 60 => {
                let batch_size = if is_keyframe { 4 } else { 6 };
                let pace_kbps = (u64::from(wire_kbps) * 2).max(120_000);
                let budget_us = if is_keyframe { 8_500 } else { 6_000 };
                (batch_size, MAX_SHARD_PAYLOAD, pace_kbps, budget_us)
            }
            _ => return (start, self.plan_frame_at_rate(shard_count, link, is_keyframe, wire_kbps)),
        };

        let batch_gaps = shard_count.div_ceil(batch_size).saturating_sub(1);
        let batch_bits = (batch_size * (shard_payload + VIDEO_SHARD_OVERHEAD) * 8) as u64;
        let rate_spacing_us = batch_bits * 1_000 / pace_kbps;
        let spacing_us = rate_spacing_us.min(budget_us.checked_div(batch_gaps as u64).unwrap_or(0));
        let batch_spacing = Duration::from_micros(spacing_us);
        let spread = batch_spacing * batch_gaps as u32;
        if spread > Duration::ZERO {
            self.next_frame_at = Some(start + spread + batch_spacing);
        }
        (start, BatchPlan { batch_size, batch_spacing })
    }

    /// Zero-spin hrtimer sleep (cuts host CPU usage from 20% down to <1%!).
    pub fn sleep_until(target: Instant) {
        let now = Instant::now();
        if target > now {
            let rem = target - now;
            // Only sleep when meaningful (>= 50µs; host sets PR_SET_TIMERSLACK=1) so large keyframes
            // with ~100µs batch spacing still pace evenly without wasting context switches on tiny remainders.
            if rem >= Duration::from_micros(50) {
                std::thread::sleep(rem);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// First to last batch.
    fn spread(shards: usize, fps: u16, link: LinkClass, keyframe: bool) -> Duration {
        let plan = FramePacer::new(fps).plan_frame(shards, link, keyframe);
        plan.batch_spacing * (shards.div_ceil(plan.batch_size) - 1) as u32
    }

    #[test]
    fn a_small_frame_is_not_spread_out_on_wifi() {
        let ms = |shards| spread(shards, 90, LinkClass::WifiLan, false).as_secs_f64() * 1000.0;
        assert!(ms(10) < 0.3, "{}", ms(10));
        assert!(ms(30) < 1.3, "{}", ms(30));
        assert!(ms(55) < 2.8, "{}", ms(55));
    }

    #[test]
    fn a_large_frame_still_goes_out_within_its_share_of_the_interval() {
        for shards in 1..400 {
            for fps in [60, 90, 120] {
                assert!(spread(shards, fps, LinkClass::WifiLan, false) <= Duration::from_micros(4_800));
                assert!(spread(shards, fps, LinkClass::WifiLan, true) <= Duration::from_micros(6_500));
            }
        }
        assert!(spread(200, 90, LinkClass::WifiLan, false) > Duration::from_micros(4_500));
    }

    /// Small remote frames go out promptly without a 6 ms cliff, while large remote frames still pace smoothly.
    #[test]
    fn remote_links_pace_by_rate_without_small_frame_cliff() {
        let small = spread(10, 90, LinkClass::RemoteWan, false);
        assert!(small < Duration::from_micros(1_500), "small remote frame slept too long: {small:?}");
        let large = spread(60, 90, LinkClass::RemoteWan, true);
        assert!(large >= Duration::from_micros(5_000), "large remote keyframe was not paced: {large:?}");
        assert!(large <= Duration::from_micros(10_000), "large remote keyframe exceeded budget: {large:?}");
    }

    #[test]
    fn paced_wan_keyframe_spreads_batches_and_caps_the_next_start() {
        let now = Instant::now();
        let mut pacer = FramePacer::new(90);
        let (start, plan) = pacer.plan_frame_paced(100, LinkClass::RemoteWan, true, 12_000, now);
        assert_eq!(start, now);
        assert_eq!(plan.batch_size, 4);
        assert_eq!(plan.batch_spacing, Duration::from_micros(1_157));
        let spread = plan.batch_spacing * 24;
        let legacy = pacer.plan_frame_at_rate(100, LinkClass::RemoteWan, true, 12_000);
        assert_eq!(legacy.batch_spacing * 24, Duration::from_micros(8_880));
        assert_eq!(spread, Duration::from_micros(27_768));
        assert_eq!(pacer.next_frame_at, Some(now + spread + plan.batch_spacing));

        let next = now + Duration::from_micros(11_111);
        let (start, plan) = pacer.plan_frame_paced(5, LinkClass::RemoteWan, false, 12_000, next);
        assert_eq!(start, next + Duration::from_micros(11_111));
        assert_eq!(plan.batch_size, 5);
        assert_eq!(plan.batch_spacing, Duration::ZERO);
        assert_eq!(pacer.next_frame_at, None);
    }

    #[test]
    fn paced_wifi_preserves_ordinary_spacing_without_reserving_a_slot() {
        let now = Instant::now();
        let mut pacer = FramePacer::new(90);
        for shards in [30, 60] {
            let legacy = pacer.plan_frame_at_rate(shards, LinkClass::WifiLan, false, 12_000);
            let (start, plan) = pacer.plan_frame_paced(shards, LinkClass::WifiLan, false, 12_000, now);
            assert_eq!(start, now);
            assert_eq!(plan.batch_size, legacy.batch_size);
            assert_eq!(plan.batch_spacing, legacy.batch_spacing);
            assert_eq!(pacer.next_frame_at, None);
        }
        let (_, plan) = pacer.plan_frame_paced(30, LinkClass::WifiLan, false, 12_000, now);
        assert_eq!(plan.batch_spacing * 5, Duration::from_micros(1_170));
    }

    #[test]
    fn paced_large_wifi_burst_uses_the_rate_and_spread_limits() {
        let now = Instant::now();
        for (is_keyframe, batch_size, spacing_us) in [(true, 4, 283), (false, 6, 300)] {
            let mut pacer = FramePacer::new(90);
            let (start, plan) = pacer.plan_frame_paced(121, LinkClass::WifiLan, is_keyframe, 12_000, now);
            assert_eq!(start, now);
            assert_eq!(plan.batch_size, batch_size);
            assert_eq!(plan.batch_spacing, Duration::from_micros(spacing_us));
            let reserved = now + plan.batch_spacing * 121_usize.div_ceil(batch_size) as u32;
            let (next, _) = pacer.plan_frame_paced(12, LinkClass::WifiLan, false, 12_000, now);
            assert_eq!(next, reserved);
            assert_eq!(pacer.next_frame_at, None);
        }
        let (_, plan) = FramePacer::new(90).plan_frame_paced(64, LinkClass::WifiLan, true, 90_000, now);
        assert_eq!(plan.batch_spacing, Duration::from_micros(208));
    }
}
