//! Keeps the sound smooth and close to live.
//!
//! Every packet has a place on a timeline that advances with the clock, a certain delay behind the fastest recent
//! packet. The delay follows the lateness of all but a few packets in a thousand, and is reached by shortening or
//! lengthening the sound a few milliseconds at a time where the waveform repeats itself, which is not audible.
//! What arrives later than that is bridged by the decoder's concealment and then left out, so that a stall
//! neither clicks nor leaves the sound behind the picture.

use std::collections::{BTreeMap, VecDeque};

pub const CHANNELS: usize = 2;
const SAMPLES_PER_MS: f64 = 48.0;
/// Packets, i.e. 4 s (recovers 2.5x faster after transient jitter bursts than a 10 s window).
const HISTORY: usize = 400;
const COVERED: f64 = 0.992;
/// Tighter bounds: 6 ms floor keeps LAN crisp; 42 ms ceiling prevents remote/Tailscale audio from lagging 65+ ms behind video.
const JITTER_MS: std::ops::RangeInclusive<f64> = 6.0..=42.0;
/// No delay worth having covers a stall longer than this, so it should not raise the delay either.
const HOPELESS_MS: f64 = 90.0;
/// Until something is known about the link.
const INITIAL_JITTER_MS: f64 = 10.0;
/// Scheduling of the sound card's thread.
const MARGIN_MS: f64 = 2.0;
/// A delay this close to the wanted one is left alone.
const TOLERANCE_MS: f64 = 4.0;
/// Beyond this, skip instead of splicing (the device had stopped, or the route changed).
const SKIP_MS: f64 = 80.0;
const SPLICE_EVERY_MS: f64 = 80.0;
/// Range of one splice, and the crossfade that hides it, in samples per channel.
const SPLICE: std::ops::Range<usize> = 96..480;
const FADE: usize = 240;
/// Without sound for this long the timeline means nothing any more.
const FORGET_MS: f64 = 500.0;

pub trait FrameDecoder {
    /// Appends one frame of interleaved stereo. `None` continues the sound where a packet is missing.
    fn decode(&mut self, packet: Option<&[u8]>, out: &mut Vec<i16>);
}

pub struct AudioPacket {
    pub seq: u32,
    /// Host clock when it was sent.
    pub sent_us: u32,
    pub cur: Vec<u8>,
    /// The packet before, again.
    pub prev: Option<Vec<u8>>,
}

/// Minimum over the last 4 to 6 s: follows clock drift and a change of route twice as fast.
struct RecentMin([(i64, f64); 3]);

impl RecentMin {
    const NEW: Self = Self([(i64::MIN, f64::MAX); 3]);

    fn observe(&mut self, value: f64, now_ms: f64) -> f64 {
        let cur = (now_ms / 2000.0) as i64;
        let slot = &mut self.0[cur.rem_euclid(3) as usize];
        *slot = if slot.0 == cur { (cur, slot.1.min(value)) } else { (cur, value) };
        self.0.iter().filter(|(at, _)| *at > cur - 3).fold(f64::MAX, |min, &(_, v)| min.min(v))
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct Report {
    pub delay_ms: f64,
    pub concealed_ms: f64,
}

pub struct AudioBuffer<D> {
    decoder: D,
    /// Received but not decoded.
    waiting: BTreeMap<u32, Vec<u8>>,
    /// Next packet to decode; None while there is nothing to play.
    next: Option<u32>,
    newest: u32,
    /// Decoded but not played.
    pcm: Vec<i16>,
    frame_ms: f64,

    /// Arrival time of packet 0 had it been as fast as the fastest recent one.
    base_ms: f64,
    fastest: RecentMin,
    lateness: VecDeque<f64>,
    /// Room to pick the percentile of `lateness` in, so the sound card's thread never allocates for it.
    scratch: Vec<f64>,
    /// Reusable splice buffers so the real-time audio callback thread never heap-allocates during splicing.
    fade_scratch: Vec<i16>,
    splice_scratch: Vec<i16>,
    lag_scratch: Vec<(usize, f32)>,
    /// Receiving what a hopeless stall held back.
    catching_up: bool,
    catching_up_pkts: u32,
    jitter_ms: f64,
    /// The same against the host's clock, which tells a late packet from one that was recorded late.
    sent: Option<(u32, f64)>,
    fastest_transit: RecentMin,

    delay_ms: f64,
    last_splice_ms: f64,
    /// Length of the current gap.
    gap_ms: f64,
    concealed_ms: f64,
}

impl<D: FrameDecoder> AudioBuffer<D> {
    pub fn new(decoder: D) -> Self {
        Self {
            decoder,
            waiting: BTreeMap::new(),
            next: None,
            newest: 0,
            pcm: Vec::new(),
            frame_ms: 10.0,
            base_ms: 0.0,
            fastest: RecentMin::NEW,
            lateness: VecDeque::with_capacity(HISTORY),
            scratch: Vec::with_capacity(HISTORY),
            fade_scratch: Vec::with_capacity(FADE * CHANNELS),
            splice_scratch: Vec::with_capacity((SPLICE.end + FADE) * CHANNELS * 2),
            lag_scratch: Vec::with_capacity((SPLICE.end - SPLICE.start) / 2 + 1),
            catching_up: false,
            catching_up_pkts: 0,
            jitter_ms: INITIAL_JITTER_MS,
            sent: None,
            fastest_transit: RecentMin::NEW,
            delay_ms: 0.0,
            last_splice_ms: 0.0,
            gap_ms: 0.0,
            concealed_ms: 0.0,
        }
    }

    /// Delay now, and what had to be made up since the last call.
    pub fn report(&mut self) -> Report {
        Report { delay_ms: self.delay_ms, concealed_ms: std::mem::take(&mut self.concealed_ms) }
    }

    pub fn push(&mut self, pkt: AudioPacket, now_ms: f64) {
        if pkt.cur.is_empty() || (pkt.seq <= self.newest && self.waiting.contains_key(&pkt.seq)) {
            return;
        }
        // Already played (e.g., delayed original arriving after RFC-2198 recovery): do not pollute jitter.
        if pkt.seq <= self.newest && self.next.is_some_and(|next| pkt.seq < next) {
            return;
        }
        let sent_ms = match self.sent {
            Some((raw, ms)) => ms + f64::from(pkt.sent_us.wrapping_sub(raw) as i32) / 1000.0,
            None => 0.0,
        };
        self.sent = Some((pkt.sent_us, sent_ms));
        let transit = now_ms - sent_ms;
        let fresh = transit - self.fastest_transit.observe(transit, now_ms) < 10.0;

        // Recorded late rather than delivered late: the host's sound had a gap, so the timeline moved.
        if fresh && pkt.seq > self.newest && self.next.is_some_and(|next| pkt.seq < next) {
            self.next = Some(pkt.seq);
            self.forget_timing();
        }
        let prev_newest = self.newest;
        let recovers_previous = pkt.prev.is_some() && prev_newest != 0 && pkt.seq > prev_newest + 1;
        self.newest = prev_newest.max(pkt.seq);

        let offset = now_ms - f64::from(pkt.seq) * self.frame_ms;
        self.base_ms = self.fastest.observe(offset, now_ms);
        if recovers_previous {
            self.note_lateness(offset + self.frame_ms - self.base_ms);
        }
        self.note_lateness(offset - self.base_ms);
        if pkt.seq.is_multiple_of(10) && self.lateness.len() >= 50 {
            self.update_jitter();
        }

        // After a long silence (`self.next == None`), never re-insert a pre-silence `pkt.prev`
        // that was already seen/played (`<= prev_newest`).
        let first_useful = self.next.unwrap_or_else(|| {
            if prev_newest > 0 {
                prev_newest.saturating_add(1)
            } else {
                0
            }
        });
        if let Some(prev) = pkt.prev
            && pkt.seq > first_useful
        {
            self.waiting.entry(pkt.seq - 1).or_insert(prev);
        }
        if pkt.seq >= first_useful {
            self.waiting.insert(pkt.seq, pkt.cur);
        }
    }

    /// Sets the jitter to cover all but the latest `1 - COVERED` of `lateness` (which must not be empty).
    fn update_jitter(&mut self) {
        self.scratch.clear();
        self.scratch.extend(self.lateness.iter().copied());
        let idx = ((self.scratch.len() - 1) as f64 * COVERED) as usize;
        let (_, &mut nth, _) = self.scratch.select_nth_unstable_by(idx, f64::total_cmp);
        self.jitter_ms = nth.clamp(*JITTER_MS.start(), *JITTER_MS.end());
    }

    fn note_lateness(&mut self, ms: f64) {
        if ms > HOPELESS_MS {
            self.catching_up = true;
            self.catching_up_pkts = 0;
            return;
        }
        if self.catching_up {
            self.catching_up_pkts = self.catching_up_pkts.saturating_add(1);
            let release_threshold = (self.jitter_ms * 1.25).max(16.0);
            if ms <= release_threshold || self.catching_up_pkts >= 100 {
                self.catching_up = false;
                self.catching_up_pkts = 0;
            } else {
                return;
            }
        }
        if self.lateness.len() == HISTORY {
            self.lateness.pop_front();
        }
        self.lateness.push_back(ms);
    }

    /// Writes the next `out.len()` samples (interleaved).
    pub fn fill(&mut self, out: &mut [i16], now_ms: f64) {
        let period_ms = (out.len() / CHANNELS) as f64 / SAMPLES_PER_MS;
        let wanted = self.jitter_ms + period_ms + MARGIN_MS;
        if self.next.is_none() && !self.start(wanted, now_ms) {
            out.fill(0);
            return;
        }

        let delay = self.delay(now_ms);
        if (delay - self.delay_ms).abs() > SKIP_MS {
            self.delay_ms = delay;
        }
        // The card asks in bursts, so a single reading says little.
        self.delay_ms += (delay - self.delay_ms) * (period_ms / 300.0).min(1.0);
        let excess = self.delay_ms - wanted;
        if excess > SKIP_MS {
            self.skip(excess);
        } else if excess.abs() > TOLERANCE_MS
            && now_ms - self.last_splice_ms >= SPLICE_EVERY_MS
            && self.gap_ms == 0.0
            && self.splice(excess)
        {
            self.last_splice_ms = now_ms;
        }

        while self.pcm.len() < out.len() {
            self.decode_next(excess);
            if self.next.is_none() {
                self.pcm.resize(out.len().max(self.pcm.len()), 0);
            }
        }
        out.copy_from_slice(&self.pcm[..out.len()]);
        self.pcm.drain(..out.len());
    }

    /// How far the sample about to be played is behind the fastest recent packet.
    fn delay(&self, now_ms: f64) -> f64 {
        let decoded_ms = (self.pcm.len() / CHANNELS) as f64 / SAMPLES_PER_MS;
        now_ms - self.base_ms - (f64::from(self.next.unwrap_or(0)) * self.frame_ms - decoded_ms)
    }

    fn start(&mut self, wanted: f64, now_ms: f64) -> bool {
        let Some((&first, _)) = self.waiting.first_key_value() else { return false };
        let due = ((now_ms - self.base_ms - wanted) / self.frame_ms).floor();
        if due < f64::from(first) {
            return false;
        }
        self.next = Some((due as u32).min(self.newest));
        self.discard_played();
        self.delay_ms = self.delay(now_ms);
        self.gap_ms = 0.0;
        true
    }

    fn skip(&mut self, excess: f64) {
        let Some(next) = self.next else { return };
        let advance = (excess / self.frame_ms).max(0.0) as u32;
        let target = next.saturating_add(advance).min(self.newest);
        self.delay_ms -= f64::from(target.saturating_sub(next)) * self.frame_ms;
        self.next = Some(target.max(next));
        self.discard_played();
    }

    fn discard_played(&mut self) {
        if let Some(next) = self.next {
            self.waiting = self.waiting.split_off(&next);
        }
    }

    fn forget_timing(&mut self) {
        self.fastest = RecentMin::NEW;
        self.lateness.clear();
    }

    fn decode_next(&mut self, excess: f64) {
        let Some(next) = self.next else { return };
        let before = self.pcm.len();
        if let Some(packet) = self.waiting.remove(&next) {
            self.decoder.decode(Some(&packet), &mut self.pcm);
            self.gap_ms = 0.0;
            self.next = Some(next + 1);
            let samples = (self.pcm.len() - before) / CHANNELS;
            if samples > 0 {
                let new_frame_ms = samples as f64 / SAMPLES_PER_MS;
                if (new_frame_ms - self.frame_ms).abs() > 0.01 {
                    self.frame_ms = new_frame_ms;
                    self.forget_timing();
                }
            }
        } else {
            self.decoder.decode(None, &mut self.pcm);
            self.gap_ms += self.frame_ms;
            self.concealed_ms += self.frame_ms;
            // With too little delay, let the sound resume where it broke off instead of leaving a piece out.
            if !self.waiting.is_empty() || excess > -self.frame_ms / 2.0 {
                self.next = Some(next + 1);
            } else {
                self.delay_ms += self.frame_ms;
            }
            if self.gap_ms >= FORGET_MS && self.waiting.is_empty() {
                self.next = None;
                self.forget_timing();
            }
        }
        if self.pcm.len() == before {
            // A packet the decoder rejects still takes up its time.
            let samples = (self.frame_ms * SAMPLES_PER_MS) as usize * CHANNELS;
            self.pcm.resize(before + samples, 0);
        }
    }

    /// Takes out (or repeats) a few milliseconds where the sound is most like itself that much later.
    fn splice(&mut self, excess: f64) -> bool {
        let need = (SPLICE.end + FADE) * CHANNELS;
        while self.pcm.len() < need {
            if self
                .next
                .is_none_or(|next| !self.waiting.contains_key(&next))
            {
                return false;
            }
            self.decode_next(excess);
        }
        let longest = ((excess.abs() * SAMPLES_PER_MS) as usize).clamp(SPLICE.start + 1, SPLICE.end);
        let lag = self.most_similar(longest);
        let (early, late) = (0, lag * CHANNELS);
        // The crossfade leads from one copy to the other; what lies between is dropped or heard again.
        let (from, to) = if excess > 0.0 { (early, late) } else { (late, early) };
        let fade_len = FADE * CHANNELS;
        self.fade_scratch.clear();
        for i in 0..fade_len {
            let t = (i / CHANNELS) as f32 / FADE as f32;
            let sample = (f32::from(self.pcm[from + i]) * (1.0 - t) + f32::from(self.pcm[to + i]) * t) as i16;
            self.fade_scratch.push(sample);
        }
        if excess > 0.0 {
            self.pcm.splice(..late + fade_len, self.fade_scratch.iter().copied());
            self.delay_ms -= lag as f64 / SAMPLES_PER_MS;
        } else {
            self.splice_scratch.clear();
            let prefix = late.min(self.pcm.len());
            self.splice_scratch.extend_from_slice(&self.pcm[..prefix]);
            self.splice_scratch.extend_from_slice(&self.fade_scratch);
            self.splice_scratch.extend_from_slice(&self.pcm[fade_len..]);
            std::mem::swap(&mut self.pcm, &mut self.splice_scratch);
            self.delay_ms += lag as f64 / SAMPLES_PER_MS;
        }
        true
    }

    /// The longest piece that can be left out almost as well as the best one: fewer splices that way.
    fn most_similar(&mut self, longest: usize) -> usize {
        self.lag_scratch.clear();
        let pcm = &self.pcm;
        let mono = |i: usize| f32::from(pcm[i * CHANNELS]) + f32::from(pcm[i * CHANNELS + 1]);
        let mut best = f32::MIN;
        for lag in (SPLICE.start..longest).step_by(2) {
            let (mut cross, mut early, mut late) = (0.0f32, 1.0f32, 1.0f32);
            for i in (0..FADE).step_by(2) {
                let (a, b) = (mono(i), mono(i + lag));
                cross += a * b;
                early += a * a;
                late += b * b;
            }
            let score = cross / (early * late).sqrt();
            best = best.max(score);
            self.lag_scratch.push((lag, score));
        }
        self.lag_scratch.iter().rev().find(|l| l.1 >= best - 0.03).map_or(SPLICE.start, |l| l.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: usize = 480;
    const PERIOD: usize = 240;

    /// "Decodes" a packet into its stretch of a 200 Hz tone. Concealment is silence, to make it visible.
    struct Tone;

    impl FrameDecoder for Tone {
        fn decode(&mut self, packet: Option<&[u8]>, out: &mut Vec<i16>) {
            let seq = packet.map(|p| u32::from_le_bytes(p.try_into().unwrap()) as usize);
            for i in 0..FRAME {
                let v = seq.map_or(0.0, |s| {
                    let t = ((s * FRAME + i) % 240) as f64 / 240.0;
                    8000.0 * (t * std::f64::consts::TAU).sin()
                });
                out.extend([v as i16; CHANNELS]);
            }
        }
    }

    struct Run {
        buf: AudioBuffer<Tone>,
        out: Vec<i16>,
        reports: Vec<(f64, Report)>,
    }

    /// Plays packets that arrive at the given times (ms, None = lost).
    fn play(packets: &[(u32, u32, Option<f64>)], until_ms: f64) -> Run {
        let mut run = Run { buf: AudioBuffer::new(Tone), out: Vec::new(), reports: Vec::new() };
        let mut pending: Vec<_> = packets.iter().filter_map(|&(seq, sent, at)| at.map(|at| (at, seq, sent))).collect();
        pending.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut pending = pending.into_iter().peekable();
        let mut now = 0.0;
        while now < until_ms {
            while let Some((at, seq, sent_us)) = pending.next_if(|p| p.0 <= now) {
                let prev = (seq > 1).then(|| (seq - 1).to_le_bytes().to_vec());
                run.buf.push(AudioPacket { seq, sent_us, cur: seq.to_le_bytes().to_vec(), prev }, at);
            }
            let mut out = [0i16; PERIOD * CHANNELS];
            run.buf.fill(&mut out, now);
            run.out.extend(out);
            run.reports.push((now, run.buf.report()));
            now += PERIOD as f64 / SAMPLES_PER_MS;
        }
        run
    }

    /// Packets 1.. every 10 ms, each `late(i)` ms late; in order, as over Wi-Fi.
    fn arrivals(n: u32, late: impl Fn(u32) -> Option<f64>) -> Vec<(u32, u32, Option<f64>)> {
        let mut last = 0.0f64;
        (1..=n)
            .map(|seq| {
                let sent = f64::from(seq) * 10.0;
                let at = late(seq).map(|l| {
                    last = last.max(sent + 3.0 + l);
                    last
                });
                (seq, (sent * 1000.0) as u32, at)
            })
            .collect()
    }

    impl Run {
        fn concealed(&self, from: f64, to: f64) -> f64 {
            self.reports.iter().filter(|r| (from..to).contains(&r.0)).map(|r| r.1.concealed_ms).sum()
        }

        fn delay(&self, at: f64) -> f64 {
            self.reports.iter().rev().find(|r| r.0 <= at).unwrap().1.delay_ms
        }

        /// Largest step between neighbouring samples; the tone itself makes at most ~210.
        fn roughest_step(&self, from_ms: f64, to_ms: f64) -> i32 {
            let at = |ms: f64| (ms * SAMPLES_PER_MS) as usize * CHANNELS;
            self.out[at(from_ms)..at(to_ms)]
                .as_chunks::<CHANNELS>()
                .0
                .iter()
                .map(|s| i32::from(s[0]))
                .collect::<Vec<_>>()
                .windows(2)
                .map(|w| (w[1] - w[0]).abs())
                .max()
                .unwrap()
        }
    }

    #[test]
    fn a_clean_link_costs_little_delay_and_nothing_else() {
        let run = play(&arrivals(1500, |_| Some(0.0)), 15_000.0);
        assert_eq!(run.concealed(100.0, 14_900.0), 0.0);
        assert!(run.delay(14_900.0) < 22.0, "{}", run.delay(14_900.0));
        assert!(run.roughest_step(100.0, 14_900.0) < 260);
    }

    #[test]
    fn jitter_is_learned_and_then_covered() {
        // One packet in 25 is 30 ms late.
        let run = play(&arrivals(3000, |i| Some(if i % 25 == 0 { 30.0 } else { f64::from(i % 3) })), 30_000.0);
        assert_eq!(run.concealed(3_000.0, 29_900.0), 0.0);
        let delay = run.delay(29_900.0);
        assert!((30.0..48.0).contains(&delay), "{delay}");
        assert!(run.roughest_step(3_000.0, 29_900.0) < 260);
    }

    #[test]
    fn delay_comes_down_again_without_a_click() {
        let run = play(&arrivals(3000, |i| Some(if i < 600 && i % 20 == 0 { 45.0 } else { 0.0 })), 30_000.0);
        assert!(run.delay(5_000.0) > 45.0);
        assert!(run.delay(29_900.0) < 22.0, "{}", run.delay(29_900.0));
        assert!(run.roughest_step(3_000.0, 29_900.0) < 260, "{}", run.roughest_step(3_000.0, 29_900.0));
    }

    #[test]
    fn one_lost_packet_is_taken_from_the_next() {
        let run = play(&arrivals(1500, |i| (i % 40 != 0).then_some(0.0)), 15_000.0);
        assert_eq!(run.concealed(3_000.0, 14_900.0), 0.0);
        assert!(run.roughest_step(3_000.0, 14_900.0) < 260);
    }

    #[test]
    fn a_long_stall_leaves_no_delay_behind() {
        // Nothing for 210 ms from t = 10 s, then everything at once.
        let stall = |i: u32| {
            let sent = f64::from(i) * 10.0;
            Some(if (10_000.0..10_210.0).contains(&sent) { 10_210.0 - sent } else { 0.0 })
        };
        let run = play(&arrivals(2000, stall), 20_000.0);
        let concealed = run.concealed(9_900.0, 19_900.0);
        assert!((170.0..=210.0).contains(&concealed), "{concealed}");
        assert!(run.concealed(10_230.0, 19_900.0) == 0.0);
        let worst = run.reports.iter().filter(|r| r.0 > 10_230.0).map(|r| r.1.delay_ms).fold(0.0, f64::max);
        assert!(worst < 25.0, "{worst}");
    }

    #[test]
    fn a_gap_in_the_recording_does_not_silence_what_follows() {
        // The host records nothing for 120 ms, but numbers its packets without a gap.
        let mut packets = arrivals(2000, |_| Some(0.0));
        for (seq, sent, at) in &mut packets {
            if *seq >= 1000 {
                *sent += 120_000;
                *at = at.map(|t| t + 120.0);
            }
        }
        let run = play(&packets, 20_000.0);
        let concealed = run.concealed(9_900.0, 19_900.0);
        assert!(concealed <= 130.0, "{concealed}");
        assert!(run.delay(19_900.0) < 20.0);
    }

    #[test]
    fn starts_again_after_a_long_pause() {
        let mut packets = arrivals(2000, |_| Some(0.0));
        for (seq, sent, at) in &mut packets {
            if *seq >= 1000 {
                *sent += 3_000_000;
                *at = at.map(|t| t + 3_000.0);
            }
        }
        let run = play(&packets, 22_000.0);
        assert_eq!(run.concealed(13_100.0, 21_900.0), 0.0);
        assert!(run.roughest_step(13_200.0, 21_900.0) < 260);
        assert!(run.out[(21_000.0 * 48.0) as usize * 2..].iter().any(|&s| s != 0));
    }

    #[test]
    fn different_clocks_do_not_add_up() {
        // The host's sound card runs 0.03% fast: 18 ms per minute.
        let packets: Vec<_> = (1..=12_000u32)
            .map(|seq| {
                let sent = f64::from(seq) * 9.997;
                (seq, (sent * 1000.0) as u32, Some(sent + 3.0))
            })
            .collect();
        let run = play(&packets, 119_000.0);
        assert_eq!(run.concealed(100.0, 118_900.0), 0.0);
        assert!((10.0..24.0).contains(&run.delay(118_900.0)), "{}", run.delay(118_900.0));
    }

    #[test]
    fn jitter_percentile_matches_a_full_sort_without_allocating() {
        let mut buf = AudioBuffer::new(Tone);
        let capacity = buf.scratch.capacity();
        assert!(capacity >= HISTORY);
        // Deterministic spread with ties, negatives, outliers and values on both sides of the clamp.
        let mut state = 0x2545_f491_u32;
        for n in [50usize, 51, 337, HISTORY - 1, HISTORY, HISTORY] {
            buf.lateness.clear();
            for _ in 0..n {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                let v = match state % 7 {
                    0 => 12.5,
                    1 => -(f64::from(state % 900) / 100.0),
                    2 => 30.0 + f64::from(state % 6000) / 100.0,
                    _ => f64::from(state % 2500) / 100.0,
                };
                buf.lateness.push_back(v);
            }
            buf.update_jitter();

            let mut sorted: Vec<f64> = buf.lateness.iter().copied().collect();
            sorted.sort_unstable_by(f64::total_cmp);
            let want = sorted[((sorted.len() - 1) as f64 * COVERED) as usize]
                .clamp(*JITTER_MS.start(), *JITTER_MS.end());
            assert_eq!(buf.jitter_ms.to_bits(), want.to_bits(), "n = {n}");
            assert_eq!(buf.scratch.capacity(), capacity, "scratch grew at n = {n}");
        }
        // Unclamped too: a percentile inside the range comes out exactly.
        buf.lateness = (0..HISTORY).map(|i| 20.0 + i as f64 / 100.0).collect();
        buf.update_jitter();
        let expected_idx = ((HISTORY - 1) as f64 * COVERED) as usize;
        assert_eq!(buf.jitter_ms.to_bits(), (20.0 + expected_idx as f64 / 100.0).to_bits());
        assert_eq!(buf.scratch.capacity(), capacity);
    }

    #[test]
    fn pause_does_not_replay_stale_prev_packet() {
        let mut buf = AudioBuffer::new(Tone);
        let mut out = vec![0i16; PERIOD * CHANNELS];
        for seq in 1..=10u32 {
            let t = f64::from(seq) * 10.0;
            buf.push(
                AudioPacket {
                    seq,
                    sent_us: seq * 10_000,
                    cur: seq.to_le_bytes().to_vec(),
                    prev: None,
                },
                t,
            );
        }
        for step in 1..=160u32 {
            buf.fill(&mut out, f64::from(step) * 5.0);
        }
        assert!(
            buf.next.is_none(),
            "expected buffer to forget after >500ms silence"
        );
        // Resume with seq 11 carrying seq 10 as RFC-2198 prev: seq 10 was already played and must not be queued!
        buf.push(
            AudioPacket {
                seq: 11,
                sent_us: 1_000_000,
                cur: 11u32.to_le_bytes().to_vec(),
                prev: Some(10u32.to_le_bytes().to_vec()),
            },
            1_000.0,
        );
        assert!(
            !buf.waiting.contains_key(&10),
            "stale pre-silence packet 10 was re-queued!"
        );
        assert!(buf.waiting.contains_key(&11));
    }

    #[test]
    fn catching_up_releases_after_wan_jitter_without_freezing_estimates() {
        let mut buf = AudioBuffer::new(Tone);
        buf.jitter_ms = 20.0;
        // One >90 ms stall latches catching_up.
        buf.note_lateness(120.0);
        assert!(buf.catching_up);
        // Normal WAN jitter (18 ms) is below (jitter_ms * 1.25 = 25 ms) so it must unlatch immediately.
        buf.note_lateness(18.0);
        assert!(!buf.catching_up);
        assert_eq!(buf.lateness.back().copied(), Some(18.0));

        // Even sustained elevated jitter (35 ms) must unlatch after 100 packets (1 second).
        buf.note_lateness(120.0);
        assert!(buf.catching_up);
        for _ in 0..100 {
            buf.note_lateness(35.0);
        }
        assert!(!buf.catching_up);
    }
}
