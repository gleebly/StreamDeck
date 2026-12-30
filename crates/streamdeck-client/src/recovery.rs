//! Decides which packets to ask the host for again.
//!
//! Over Wi-Fi a missing packet is far more often queued than lost, and asking for a queued packet makes the
//! queue longer. Later packets give evidence of loss. A short, liveness-gated timeout covers a missing
//! tail when the sender has paused.

use streamdeck_proto::fec::compute_stripes;
use streamdeck_proto::packet::EFFECTIVE_NACK_SHARDS;
use std::time::{Duration, Instant};

/// A host retransmits at most [`EFFECTIVE_NACK_SHARDS`] shards from one NACK.
pub fn nack_limit() -> usize {
    EFFECTIVE_NACK_SHARDS
}

/// The host resends from another thread than it streams from, so allow some disorder.
const RESEND_SLACK_US: u32 = 4_000;

/// An outstanding request.
#[derive(Debug, Clone, Copy)]
pub struct Ask {
    /// Host clock by which the copy will have left.
    resent_by_us: u32,
    at: Instant,
}

/// What has arrived so far, as of a couple of milliseconds ago so that slight reordering is not mistaken for loss.
#[derive(Debug, Clone, Copy)]
pub struct Evidence {
    pub now: Instant,
    /// Highest `packet_seq` received, and the host's clock when it sent that packet.
    pub highest_seq: u32,
    pub newest_send_us: u32,
    /// Host clock when a request sent now gets there.
    pub request_lands_us: u32,
    /// Assume a copy is lost after this long even if nothing newer arrives (the host may have paused).
    pub patience: Duration,
    /// Extra host-side disorder allowance scaled to WAN jitter (`4 ms` floor on LAN).
    pub resend_slack_us: u32,
}

impl Evidence {
    pub fn ask(&self) -> Ask {
        let slack = if self.resend_slack_us == 0 {
            RESEND_SLACK_US
        } else {
            self.resend_slack_us
        };
        Ask { resent_by_us: self.request_lands_us.wrapping_add(slack), at: self.now }
    }

    pub fn is_overdue(&self, ask: &Ask) -> bool {
        self.newest_send_us.wrapping_sub(ask.resent_by_us) as i32 >= 0
            || self.now.saturating_duration_since(ask.at) > self.patience
    }

    fn passed_by(&self, seq: u32) -> bool {
        self.highest_seq.wrapping_sub(seq) as i32 > 0
    }
}

/// How much of one silence counts toward the general recovery budget.
/// Streams with audio usually receive a packet every 10 ms.
const COUNTED_SILENCE: Duration = Duration::from_millis(20);
/// One streaming ping interval plus room for the receiver's normal packet gap.
const TAIL_PONG_FRESHNESS: Duration = Duration::from_millis(80);

/// Time during which the link could have delivered something.
///
/// A router that looks at other channels goes quiet for about 0.2 s, several times in a row, and then delivers what
/// it held back. Giving up on a frame in that time throws away packets that are about to arrive, and the keyframe
/// requested instead has to get through the next silence.
pub struct LinkClock {
    start: Instant,
    heard_at: Instant,
    silence: Duration,
}

impl LinkClock {
    pub fn new(now: Instant) -> Self {
        Self { start: now, heard_at: now, silence: Duration::ZERO }
    }

    /// A packet arrived.
    pub fn heard(&mut self, now: Instant) {
        self.silence += self.uncounted(now);
        self.heard_at = now;
    }

    pub fn is_silent(&self, now: Instant) -> bool {
        self.uncounted(now) > Duration::ZERO
    }

    pub fn at(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.start).saturating_sub(self.silence + self.uncounted(now))
    }

    pub fn tail_stale(
        &self,
        now: Instant,
        last_shard_at: Instant,
        wait: Duration,
        last_pong_at: Option<Instant>,
    ) -> bool {
        now.saturating_duration_since(last_shard_at) >= wait
            && (!self.is_silent(now)
                || last_pong_at.is_some_and(|pong| now.saturating_duration_since(pong) <= TAIL_PONG_FRESHNESS))
    }

    fn uncounted(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.heard_at).saturating_sub(COUNTED_SILENCE)
    }
}

/// Picks the shards without which the frame cannot be completed by what is still on its way, plus a spare.
///
/// `base_seq` is the `packet_seq` of shard 0; `present` marks the shards that arrived; `asked` remembers requests per
/// shard between calls.
#[cfg(test)]
pub fn shards_to_request(
    seen: &Evidence,
    data_shards: usize,
    parity_shards: usize,
    base_seq: u32,
    present: &[bool],
    asked: &mut [Option<Ask>],
) -> Vec<u16> {
    shards_to_request_with_tail(seen, data_shards, parity_shards, base_seq, present, asked, false)
}

/// Like `shards_to_request`, also marking un-asked shards lost when `tail_stale` is true (the frame has
/// received no new shard for longer than the pacer spread while the link is live — breaks the tail-shard
/// deadlock when the host's flight window pauses encoding).
pub fn shards_to_request_with_tail(
    seen: &Evidence,
    data_shards: usize,
    parity_shards: usize,
    base_seq: u32,
    present: &[bool],
    asked: &mut [Option<Ask>],
    tail_stale: bool,
) -> Vec<u16> {
    let mut wanted = Vec::new();
    for st in compute_stripes(data_shards, parity_shards) {
        let mut lost = Vec::new();
        let mut usable = 0;
        let parity = st.parity_offset..st.parity_offset + st.parity_count;
        for i in (st.data_offset..st.data_offset + st.data_count).chain(parity) {
            let coming = match &asked[i] {
                Some(ask) => !seen.is_overdue(ask),
                None => !tail_stale && !seen.passed_by(base_seq.wrapping_add(i as u32)),
            };
            if present[i] || coming {
                usable += 1;
            } else {
                lost.push(i);
            }
        }
        let needed = st.data_count.saturating_sub(usable);
        if needed > 0 {
            wanted.extend(lost.into_iter().take(needed + 1 + needed / 8));
        }
    }
    wanted.truncate(nack_limit());
    for &i in &wanted {
        asked[i] = Some(seen.ask());
    }
    wanted.into_iter().map(|i| i as u16).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: u32 = 1_000;

    fn evidence(highest_shard: u32, newest_send_us: u32) -> Evidence {
        Evidence {
            now: Instant::now(),
            highest_seq: BASE + highest_shard,
            newest_send_us,
            request_lands_us: newest_send_us.wrapping_add(10_000),
            patience: Duration::from_millis(80),
            resend_slack_us: RESEND_SLACK_US,
        }
    }

    /// A 10+2 frame of which only `present` has arrived.
    fn frame(present: &[usize]) -> (Vec<bool>, Vec<Option<Ask>>) {
        let shards = (0..12).map(|i| present.contains(&i)).collect();
        (shards, vec![None; 12])
    }

    #[test]
    fn only_requested_shards_are_marked_outstanding() {
        let mut asked = vec![None; 110];
        let wanted = shards_to_request(&evidence(110, 0), 100, 10, BASE, &[false; 110], &mut asked);
        assert_eq!(wanted, (0..48).collect::<Vec<_>>());
        assert!(asked[..48].iter().all(Option::is_some));
        assert!(asked[48..].iter().all(Option::is_none));
    }

    #[test]
    fn queued_is_not_lost() {
        let (shards, mut asked) = frame(&[0, 1, 2]);
        // The rest of the frame simply has not got here yet, however long that takes.
        assert!(shards_to_request(&evidence(2, 0), 10, 2, BASE, &shards, &mut asked).is_empty());
        // Once the frame's tail has gone quiet past the pacer spread, missing tail shards are NACKed immediately.
        let wanted = shards_to_request_with_tail(&evidence(2, 0), 10, 2, BASE, &shards, &mut asked, true);
        assert!(!wanted.is_empty());
    }

    #[test]
    fn paused_video_without_audio_can_request_a_missing_tail_before_the_next_ping() {
        let t0 = Instant::now();
        let last_shard = t0 + Duration::from_millis(5);
        let mut link = LinkClock::new(t0);
        link.heard(last_shard);
        let wait = Duration::from_millis(22);
        let now = last_shard + wait;
        assert!(link.is_silent(now));
        assert!(link.at(now) - link.at(last_shard) < wait);
        assert!(!link.tail_stale(now, last_shard, wait, None));
        assert!(!link.tail_stale(now - Duration::from_millis(1), last_shard, wait, Some(t0)));
        let stale = link.tail_stale(now, last_shard, wait, Some(t0));
        let mut asked = [None; 3];
        let seen = Evidence { now, ..evidence(1, 0) };
        assert_eq!(shards_to_request_with_tail(&seen, 3, 0, BASE, &[true, true, false], &mut asked, stale), [2]);
        assert!(!link.tail_stale(t0 + Duration::from_millis(81), last_shard, wait, Some(t0)));
    }

    #[test]
    fn parity_still_on_its_way_is_given_a_chance() {
        let (shards, mut asked) = frame(&[0, 1, 4, 5, 6, 7, 8, 9]);
        assert!(shards_to_request(&evidence(9, 0), 10, 2, BASE, &shards, &mut asked).is_empty());
        // Parity went missing as well: now two shards are needed, and one more is requested to be safe.
        assert_eq!(shards_to_request(&evidence(20, 0), 10, 2, BASE, &shards, &mut asked), [2, 3, 10]);
    }

    #[test]
    fn asks_once_until_the_copy_is_provably_lost() {
        let (shards, mut asked) = frame(&[0, 1, 2, 3, 4, 5, 6, 7]);
        let first = evidence(20, 50_000);
        assert_eq!(shards_to_request(&first, 10, 2, BASE, &shards, &mut asked), [8, 9, 10]);
        // Packets keep arriving that were sent before the host can have answered: a queue, not a loss.
        let queued = Evidence { highest_seq: BASE + 60, newest_send_us: 63_000, ..first };
        assert!(shards_to_request(&queued, 10, 2, BASE, &shards, &mut asked).is_empty());
        // Something sent after the answer overtook it.
        let overtaken = Evidence { newest_send_us: 64_500, request_lands_us: 74_500, ..queued };
        assert_eq!(shards_to_request(&overtaken, 10, 2, BASE, &shards, &mut asked), [8, 9, 10]);
    }

    #[test]
    fn a_paused_stream_still_retries() {
        let (shards, mut asked) = frame(&[0, 1, 2, 3, 4, 5, 6, 7]);
        let first = evidence(20, 50_000);
        shards_to_request(&first, 10, 2, BASE, &shards, &mut asked);
        let later = Evidence { now: first.now + Duration::from_millis(81), ..first };
        assert_eq!(shards_to_request(&later, 10, 2, BASE, &shards, &mut asked).len(), 3);
    }

    #[test]
    fn sequence_and_clock_wraparound() {
        let base = u32::MAX - 3;
        let (shards, mut asked) = frame(&[0, 1, 2, 3, 4, 5, 6, 7]);
        let seen = Evidence { highest_seq: 20, ..evidence(0, u32::MAX - 100) };
        let seen = Evidence { request_lands_us: 9_900, ..seen };
        assert_eq!(shards_to_request(&seen, 10, 2, base, &shards, &mut asked), [8, 9, 10]);
        assert!(shards_to_request(&seen, 10, 2, base, &shards, &mut asked).is_empty());
    }

    #[test]
    fn link_clock_stands_still_while_nothing_arrives() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut link = LinkClock::new(t0);
        for t in (0..=100).step_by(10) {
            link.heard(t0 + ms(t));
        }
        assert_eq!(link.at(t0 + ms(110)), ms(110));
        assert!(!link.is_silent(t0 + ms(110)));
        assert!(link.is_silent(t0 + ms(200)));
        assert_eq!(link.at(t0 + ms(200)), ms(120));
        link.heard(t0 + ms(310));
        assert!(!link.is_silent(t0 + ms(310)));
        assert_eq!(link.at(t0 + ms(315)), ms(125));
    }
}
