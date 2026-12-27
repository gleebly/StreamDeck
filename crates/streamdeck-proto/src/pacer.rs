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
}
