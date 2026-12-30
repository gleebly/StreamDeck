use crate::abr::LinkClass;
use crate::{MAX_SHARD_PAYLOAD, REMOTE_SHARD_PAYLOAD, VIDEO_SHARD_OVERHEAD};
use std::time::{Duration, Instant};

/// How fast a frame goes out on home Wi-Fi. A frame is only complete with its last packet, so spreading a small one over
/// milliseconds is pure delay. Measured from PC to Deck over two weak hops (-77 dBm, 288 Mbps link rate): next to a
/// fixed 4.8 ms per frame, 200 Mbps delivered 10 packets 4 ms, 30 packets 3 ms and 55 packets 1 ms sooner on average,
/// resends included. 400 Mbps and more gained little and lost up to three times the packets.
const WIFI_PACE_MBPS: u64 = 200;

/// At most one micro-batch may run ahead of the WAN serializer, even after a long idle.
const WAN_BURST_SHARDS: usize = 4;
/// Bound the wait inherited from earlier frames, without shortening the current frame's wire time.
const MAX_WAN_DEBT: Duration = Duration::from_millis(100);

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
    wan_rate_kbps: Option<u32>,
}

#[derive(Debug, Clone, Copy)]
pub struct BatchPlan {
    pub batch_size: usize,
    pub batch_spacing: Duration,
}

/// Compute the next WAN batch deadline after dispatching the current batch.
pub fn rebase_deadline(now: Instant, planned_next: Instant, batch_spacing: Duration) -> Instant {
    planned_next.max(now + batch_spacing)
}

impl FramePacer {
    pub fn new(fps: u16) -> Self {
        let fps = fps.max(30) as u64;
        Self {
            frame_interval: Duration::from_micros(1_000_000 / fps),
            next_frame_at: None,
            wan_rate_kbps: None,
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

    /// Time a new frame would wait at the last planned rate. Drains even while the sender is idle.
    pub fn pacing_debt(&self, now: Instant) -> Duration {
        let limit = if self.wan_rate_kbps.is_some() { MAX_WAN_DEBT } else { self.frame_interval };
        self.next_frame_at.map_or(Duration::ZERO, |at| at.saturating_duration_since(now).min(limit))
    }

    /// Pace WAN frames and large Wi-Fi bursts, reserving a start slot for the next frame.
    /// Plan one frame at a time. The debt cap assumes the sender finishes dispatching each
    /// frame before planning the next, even when a single frame takes longer than the cap.
    pub fn plan_frame_paced(
        &mut self,
        shard_count: usize,
        link: LinkClass,
        is_keyframe: bool,
        wire_kbps: u32,
        now: Instant,
    ) -> (Instant, BatchPlan) {
        if link == LinkClass::RemoteWan {
            let rate = wire_kbps.max(1);
            // Convert outstanding wire time back to bits before applying a changed ABR rate.
            // An idle link gets one immediate batch, never accumulated credit.
            let debt = self.wan_rate_kbps.map_or(Duration::ZERO, |previous| {
                let ns = (self.pacing_debt(now).as_nanos() * u128::from(previous)).div_ceil(u128::from(rate));
                Duration::from_nanos(ns.min(MAX_WAN_DEBT.as_nanos()) as u64)
            });
            let start = now + debt;
            let batch_size = shard_count.clamp(1, WAN_BURST_SHARDS);
            // The API only supplies a shard count. Charge MTU-sized datagrams including headers,
            // rounding up so a deadline or integer truncation can never accelerate a large frame.
            let wire_time = |shards: usize| {
                let bits = (shards * (REMOTE_SHARD_PAYLOAD + VIDEO_SHARD_OVERHEAD) * 8) as u64;
                Duration::from_nanos((bits * 1_000_000).div_ceil(u64::from(rate)))
            };
            let gaps = shard_count.saturating_sub(1) / batch_size;
            let batch_spacing = if gaps == 0 { Duration::ZERO } else { wire_time(batch_size) };
            let last_batch = shard_count - gaps * batch_size;
            self.next_frame_at = Some(start + batch_spacing * gaps as u32 + wire_time(last_batch));
            self.wan_rate_kbps = Some(rate);
            return (start, BatchPlan { batch_size, batch_spacing });
        }

        // A switch back to LAN must not inherit a slow uplink's outstanding reservation.
        if self.wan_rate_kbps.take().is_some() {
            self.next_frame_at = None;
        }
        let start = now + self.pacing_debt(now);
        self.next_frame_at = None;
        if link != LinkClass::WifiLan || shard_count <= 60 {
            return (start, self.plan_frame_at_rate(shard_count, link, is_keyframe, wire_kbps));
        }
        let batch_size = if is_keyframe { 4 } else { 6 };
        let pace_kbps = (u64::from(wire_kbps) * 2).max(120_000);
        let budget_us: u64 = if is_keyframe { 8_500 } else { 6_000 };
        let batch_gaps = shard_count.div_ceil(batch_size).saturating_sub(1);
        let batch_bits = (batch_size * (MAX_SHARD_PAYLOAD + VIDEO_SHARD_OVERHEAD) * 8) as u64;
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

    #[test]
    fn wan_batches_keep_their_spacing_after_oversleep() {
        let start = Instant::now();
        let spacing = Duration::from_millis(2);
        let woke = start + spacing * 5;
        let next = rebase_deadline(woke, start + spacing, spacing);
        assert_eq!(next - woke, spacing);
        assert_eq!(rebase_deadline(next, next + spacing, spacing) - next, spacing);
    }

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
    fn wan_keyframe_at_90_fps_uses_its_full_12_mbps_wire_time() {
        let now = Instant::now();
        let mut pacer = FramePacer::new(90);
        let shards = 98_000_usize.div_ceil(REMOTE_SHARD_PAYLOAD);
        let (start, plan) = pacer.plan_frame_paced(shards, LinkClass::RemoteWan, true, 12_000, now);
        assert_eq!(start, now);
        assert_eq!(plan.batch_size, 4);
        let spread = plan.batch_spacing * (shards.div_ceil(plan.batch_size) - 1) as u32;
        // 98 KB plus 100 headers takes 67.4 ms. Only the final batch may still be on the wire.
        assert_eq!(spread, Duration::from_micros(64_704));
        let wire_time = Duration::from_micros(67_400);
        assert_eq!(pacer.pacing_debt(now), wire_time);
        let next = now + Duration::from_micros(11_111);
        let (start, _) = pacer.plan_frame_paced(1, LinkClass::RemoteWan, false, 12_000, next);
        assert_eq!(start, now + wire_time);
        assert_eq!(pacer.pacing_debt(start), Duration::from_micros(674));
    }

    #[test]
    fn wan_batch_spacing_never_rounds_down_or_shrinks_with_frame_size() {
        let now = Instant::now();
        for rate in [2_501, 11_999, 50_003] {
            for shards in [8, 100, 1_001] {
                let (_, plan) = FramePacer::new(90).plan_frame_paced(shards, LinkClass::RemoteWan, true, rate, now);
                let bits = plan.batch_size * (REMOTE_SHARD_PAYLOAD + VIDEO_SHARD_OVERHEAD) * 8;
                let needed = bits as u128 * 1_000_000;
                let scheduled = plan.batch_spacing.as_nanos() * u128::from(rate);
                assert!(scheduled >= needed && scheduled - needed < u128::from(rate));
            }
        }
    }

    #[test]
    fn wan_debt_charges_partial_batches_and_drains_at_the_updated_rate() {
        let now = Instant::now();
        let mut pacer = FramePacer::new(90);
        assert_eq!(pacer.pacing_debt(now), Duration::ZERO);
        let (_, plan) = pacer.plan_frame_paced(5, LinkClass::RemoteWan, false, 12_000, now);
        assert_eq!(plan.batch_spacing, Duration::from_micros(2_696));
        let last = now + plan.batch_spacing;
        assert_eq!(pacer.pacing_debt(last), Duration::from_micros(674));
        let (next, plan) = pacer.plan_frame_paced(2, LinkClass::RemoteWan, false, 6_000, last);
        assert_eq!(next, last + Duration::from_micros(1_348));
        assert_eq!(plan.batch_spacing, Duration::ZERO);
        assert_eq!(pacer.pacing_debt(next), Duration::from_micros(2_696));
        let idle = next + Duration::from_secs(1);
        assert_eq!(pacer.pacing_debt(idle), Duration::ZERO);
        let (start, plan) = pacer.plan_frame_paced(100, LinkClass::RemoteWan, false, 6_000, idle);
        assert_eq!(start, idle);
        assert_eq!(plan.batch_spacing, Duration::from_micros(5_392));
    }

    #[test]
    fn wan_backlog_is_bounded_and_does_not_delay_a_return_to_lan() {
        let now = Instant::now();
        for link in [LinkClass::WifiLan, LinkClass::Wired] {
            let mut pacer = FramePacer::new(90);
            let (_, plan) = pacer.plan_frame_paced(100, LinkClass::RemoteWan, true, 2_000, now);
            assert!(plan.batch_spacing * 24 > MAX_WAN_DEBT);
            assert_eq!(pacer.pacing_debt(now), MAX_WAN_DEBT);
            let (start, _) = pacer.plan_frame_paced(4, link, false, 2_000, now);
            assert_eq!(start, now);
            assert_eq!(pacer.pacing_debt(now), Duration::ZERO);
        }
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
