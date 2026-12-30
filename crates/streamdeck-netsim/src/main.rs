//! Reproducible Wi-Fi link simulator: a UDP proxy that sits between streamdeck-client and
//! streamdeck-host on one machine.
//!
//! Wi-Fi does not behave like "random loss + random jitter". The MAC retries and re-orders internally,
//! so the IP layer mostly sees an in-order FIFO whose service rate moves around (MCS changes) and which
//! occasionally stalls for tens of ms (retries, contention, scans), then flushes a burst. Packets are
//! lost mainly because that FIFO overflows, plus a little residual bursty loss. That is the model here.

use anyhow::{Context, Result};
use clap::{Parser, ValueEnum};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, VecDeque};
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Profile {
    /// Same room: plenty of capacity, rare short stalls.
    Near,
    /// One wall away: 40-80 Mbps, regular 10-40 ms stalls, 0.4% bursty loss.
    Nextroom,
    /// Two walls away: 14-32 Mbps, frequent 15-60 ms stalls, 1.2% bursty loss.
    Far,
    /// Interference: lots of capacity but 3.5% bursty loss and jitter that has nothing to do with our rate.
    Lossy,
    /// 60 Mbps that collapses to 15 Mbps between t=8s and t=16s, then recovers.
    Step,
    /// A good link whose router leaves the channel every 2.5 s: 210 ms, three times with 25 ms between, as recorded
    /// at home (where it happens every 20 minutes). Nothing is lost; both directions are held back, then delivered.
    Scan,
    /// Nearby WAN / regional fiber: 35-55 Mbps, 40 ms RTT, 5 ms jitter, 0.3% loss.
    WanNear,
    /// Cross-country / distant WAN: 20-35 Mbps, 150 ms RTT, 12 ms jitter, 0.8% bursty loss.
    WanFar,
    /// Long-distance intercontinental WAN: 15-25 Mbps, 220 ms RTT, 18 ms jitter, 1.5% bursty loss.
    WanLong,
    /// Distant WAN step-down: 35 Mbps -> 10 Mbps (t=8..16s) -> 35 Mbps, 150 ms RTT, 8 ms jitter, 0.5% loss.
    WanStep,
    /// Double-encapsulated VPN MTU stress test: 30 Mbps, 150 ms RTT, drops UDP payloads > 1040 bytes.
    VpnMtu,
}

/// Until when the router is away, if it is.
fn away_until(profile: Profile, t: f64) -> Option<f64> {
    if !matches!(profile, Profile::Scan) {
        return None;
    }
    // Not a multiple of any frame time, so that every scan hits the frames at a different point.
    const EVERY: f64 = 2.5037;
    let start = (t / EVERY).floor() * EVERY;
    (0..3)
        .map(|i| start + i as f64 * 0.235)
        .find(|&from| start > 4.0 && (from..from + 0.21).contains(&t))
        .map(|from| from + 0.21)
}

#[derive(Debug, Clone, Copy)]
struct Link {
    min_mbps: f64,
    max_mbps: f64,
    /// Period of the slow capacity fade between min and max.
    fade_s: f64,
    stalls_per_s: f64,
    stall_ms: (f64, f64),
    base_delay_ms: f64,
    /// Independent per-packet delay that never reorders.
    jitter_ms: f64,
    queue_bytes: usize,
    loss_enter: f64,
    loss_stay: f64,
    /// Optional UDP payload ceiling simulating double-encapsulated VPN/overlay MTU blackholes.
    max_udp_payload: Option<usize>,
}

impl Profile {
    fn link(self) -> Link {
        match self {
            Profile::Near => Link {
                min_mbps: 300.0, max_mbps: 400.0, fade_s: 10.0, stalls_per_s: 0.2, stall_ms: (4.0, 10.0),
                base_delay_ms: 1.5, jitter_ms: 0.5, queue_bytes: 1_000_000, loss_enter: 0.0, loss_stay: 0.0,
                max_udp_payload: None,
            },
            Profile::Nextroom => Link {
                min_mbps: 40.0, max_mbps: 80.0, fade_s: 9.0, stalls_per_s: 1.5, stall_ms: (10.0, 40.0),
                base_delay_ms: 2.0, jitter_ms: 1.5, queue_bytes: 500_000, loss_enter: 0.0025, loss_stay: 0.4,
                max_udp_payload: None,
            },
            Profile::Far => Link {
                min_mbps: 14.0, max_mbps: 32.0, fade_s: 9.0, stalls_per_s: 3.0, stall_ms: (15.0, 60.0),
                base_delay_ms: 3.0, jitter_ms: 3.0, queue_bytes: 300_000, loss_enter: 0.007, loss_stay: 0.4,
                max_udp_payload: None,
            },
            Profile::Lossy => Link {
                min_mbps: 400.0, max_mbps: 400.0, fade_s: 10.0, stalls_per_s: 1.0, stall_ms: (10.0, 35.0),
                base_delay_ms: 4.0, jitter_ms: 6.0, queue_bytes: 1_000_000, loss_enter: 0.023, loss_stay: 0.35,
                max_udp_payload: None,
            },
            Profile::Step => Link {
                min_mbps: 60.0, max_mbps: 60.0, fade_s: 10.0, stalls_per_s: 0.5, stall_ms: (8.0, 20.0),
                base_delay_ms: 2.0, jitter_ms: 1.0, queue_bytes: 400_000, loss_enter: 0.0, loss_stay: 0.0,
                max_udp_payload: None,
            },
            Profile::Scan => Link {
                min_mbps: 200.0, max_mbps: 300.0, fade_s: 10.0, stalls_per_s: 0.5, stall_ms: (4.0, 15.0),
                base_delay_ms: 2.0, jitter_ms: 1.0, queue_bytes: 2_000_000, loss_enter: 0.0, loss_stay: 0.0,
                max_udp_payload: None,
            },
            Profile::WanNear => Link {
                min_mbps: 35.0, max_mbps: 55.0, fade_s: 12.0, stalls_per_s: 0.2, stall_ms: (8.0, 20.0),
                base_delay_ms: 20.0, jitter_ms: 5.0, queue_bytes: 200_000, loss_enter: 0.002, loss_stay: 0.3,
                max_udp_payload: None,
            },
            Profile::WanFar => Link {
                min_mbps: 20.0, max_mbps: 35.0, fade_s: 11.0, stalls_per_s: 0.4, stall_ms: (12.0, 35.0),
                base_delay_ms: 75.0, jitter_ms: 12.0, queue_bytes: 350_000, loss_enter: 0.005, loss_stay: 0.35,
                max_udp_payload: None,
            },
            Profile::WanLong => Link {
                min_mbps: 15.0, max_mbps: 25.0, fade_s: 10.0, stalls_per_s: 0.5, stall_ms: (15.0, 45.0),
                base_delay_ms: 110.0, jitter_ms: 18.0, queue_bytes: 400_000, loss_enter: 0.009, loss_stay: 0.4,
                max_udp_payload: None,
            },
            Profile::WanStep => Link {
                min_mbps: 35.0, max_mbps: 35.0, fade_s: 10.0, stalls_per_s: 0.2, stall_ms: (10.0, 25.0),
                base_delay_ms: 75.0, jitter_ms: 8.0, queue_bytes: 300_000, loss_enter: 0.003, loss_stay: 0.3,
                max_udp_payload: None,
            },
            Profile::VpnMtu => Link {
                min_mbps: 30.0, max_mbps: 30.0, fade_s: 10.0, stalls_per_s: 0.2, stall_ms: (10.0, 20.0),
                base_delay_ms: 75.0, jitter_ms: 10.0, queue_bytes: 350_000, loss_enter: 0.0025, loss_stay: 0.3,
                max_udp_payload: Some(1040),
            },
        }
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "streamdeck-netsim",
    about = "Reproducible Wi-Fi link simulator for StreamDeck"
)]
struct Args {
    /// Port the client connects to
    #[arg(long, default_value_t = 48900)]
    listen: u16,
    /// Port streamdeck-host listens on (loopback)
    #[arg(long)]
    host_port: u16,
    #[arg(long, value_enum, default_value_t = Profile::Nextroom)]
    profile: Profile,
    #[arg(long, default_value_t = 1)]
    seed: u64,
    /// Stop after N seconds (measured from the first media packet) and print a summary
    #[arg(long, default_value_t = 3600)]
    secs: u64,
    /// Append the media clock origin for the local benchmark runner.
    #[arg(long)]
    bench_timing: bool,
}

/// xorshift64*: tiny, seedable, good enough for a link model.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> f64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11) as f64 / (1u64 << 53) as f64
    }
    fn range(&mut self, (a, b): (f64, f64)) -> f64 {
        a + (b - a) * self.next()
    }
}

struct ScheduledPkt {
    at: Instant,
    seq: u64,
    data: Vec<u8>,
    dst: SocketAddr,
}

impl PartialEq for ScheduledPkt {
    fn eq(&self, other: &Self) -> bool {
        (self.at, self.seq) == (other.at, other.seq)
    }
}
impl Eq for ScheduledPkt {}
impl PartialOrd for ScheduledPkt {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for ScheduledPkt {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.at, self.seq).cmp(&(other.at, other.seq))
    }
}

/// Time-ordered packet scheduler so independent WAN jitter is delivered at its true instant
/// without monotonic running-max drift.
struct Wire {
    q: Mutex<(BinaryHeap<Reverse<ScheduledPkt>>, u64)>,
    cv: Condvar,
    #[cfg(test)]
    waiting_for_deadline: AtomicBool,
}

impl Wire {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            q: Mutex::new((BinaryHeap::new(), 0)),
            cv: Condvar::new(),
            #[cfg(test)]
            waiting_for_deadline: AtomicBool::new(false),
        })
    }

    fn push(&self, at: Instant, data: Vec<u8>, dst: SocketAddr) {
        let mut guard = self.q.lock().unwrap();
        let seq = guard.1;
        guard.1 = seq + 1;
        guard.0.push(Reverse(ScheduledPkt { at, seq, data, dst }));
        self.cv.notify_one();
    }

    fn wake_for_shutdown(&self) {
        // Pair with the lock held by run between checking stop and entering the wait.
        let _guard = self.q.lock().unwrap();
        self.cv.notify_one();
    }

    fn run(&self, sock: &UdpSocket, stop: &AtomicBool) {
        low_timer_slack();
        let mut guard = self.q.lock().unwrap();
        while !stop.load(Ordering::Relaxed) {
            let Some(Reverse(head)) = guard.0.peek() else {
                guard = self.cv.wait(guard).unwrap();
                continue;
            };
            let remaining = head.at.saturating_duration_since(Instant::now());
            if !remaining.is_zero() {
                #[cfg(test)]
                self.waiting_for_deadline.store(true, Ordering::Relaxed);
                (guard, _) = self.cv.wait_timeout(guard, remaining).unwrap();
                continue;
            }
            let pkt = guard.0.pop().unwrap().0;
            drop(guard);
            let _ = sock.send_to(&pkt.data, pkt.dst);
            guard = self.q.lock().unwrap();
        }
    }
}

fn low_timer_slack() {
    #[cfg(target_os = "linux")]
    unsafe {
        libc::prctl(libc::PR_SET_TIMERSLACK, 1, 0, 0, 0);
    }
}

#[derive(Default)]
struct Second {
    cap_bits: f64,
    sent_bytes: u64,
    qdelay_ms: Vec<f64>,
    tail_drops: u32,
    rf_drops: u32,
    mtu_drops: u32,
}

fn is_timeout(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

// StreamDeck v2 clear header: magic, version, type, and session ID.
fn observe_media(start: &mut Option<Instant>, packet: &[u8], now: Instant) -> Option<Duration> {
    if start.is_none() && matches!(packet, [b'S', b'D', 2, 5 | 6 | 13, _, _, _, _, ..]) {
        *start = Some(now);
    }
    start.map(|t0| now.saturating_duration_since(t0))
}

fn main() -> Result<()> {
    let args = Args::parse();
    let link = args.profile.link();
    let client_sock =
        Arc::new(UdpSocket::bind(("127.0.0.1", args.listen)).context("bind listen port")?);
    let host_sock = Arc::new(UdpSocket::bind("127.0.0.1:0")?);
    for s in [&client_sock, &host_sock] {
        s.set_read_timeout(Some(Duration::from_millis(20)))?;
    }
    let host: SocketAddr = ([127, 0, 0, 1], args.host_port).into();
    let client: Arc<Mutex<Option<SocketAddr>>> = Arc::new(Mutex::new(None));
    let stop = Arc::new(AtomicBool::new(false));
    let (down, up) = (Wire::new(), Wire::new());
    let started: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));

    let mut threads = Vec::new();
    for (wire, sock) in [
        (Arc::clone(&down), Arc::clone(&client_sock)),
        (Arc::clone(&up), Arc::clone(&host_sock)),
    ] {
        let stop = Arc::clone(&stop);
        threads.push(std::thread::spawn(move || wire.run(&sock, &stop)));
    }

    // Uplink: small packets, so only delay, jitter and residual loss matter.
    {
        let (sock, client, up, stop, started) = (
            Arc::clone(&client_sock),
            Arc::clone(&client),
            Arc::clone(&up),
            Arc::clone(&stop),
            Arc::clone(&started),
        );
        let mut rng = Rng(args.seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        threads.push(std::thread::spawn(move || {
            let mut buf = [0u8; 65536];
            let mut last = Instant::now();
            while !stop.load(Ordering::Relaxed) {
                let Ok((n, from)) = sock.recv_from(&mut buf) else {
                    continue;
                };
                *client.lock().unwrap() = Some(from);
                if rng.next() < link.loss_enter {
                    continue;
                }
                let delay = link.base_delay_ms + rng.next() * link.jitter_ms;
                last = last.max(Instant::now() + Duration::from_secs_f64(delay / 1000.0));
                if let Some(t0) = *started.lock().unwrap()
                    && let Some(back) = away_until(
                        args.profile,
                        last.saturating_duration_since(t0).as_secs_f64(),
                    )
                {
                    last = t0 + Duration::from_secs_f64(back);
                }
                up.push(last, buf[..n].to_vec(), host);
            }
        }));
    }

    // Downlink: the in-order bottleneck queue.
    let mut rng = Rng(args.seed.wrapping_mul(0xD134_2543_DE82_EF95) | 1);
    let mut buf = [0u8; 65536];
    let mut start = None;
    let mut media_epoch_us = None;
    let mut secs: Vec<Second> = Vec::new();
    let mut busy_until = Instant::now();
    let mut last_delivery = Instant::now();
    let mut next_stall_s = -rng.next().max(1e-9).ln() / link.stalls_per_s.max(1e-9);
    let mut in_loss = false;
    let mut queued: VecDeque<(Instant, usize)> = VecDeque::new();
    let mut queued_bytes = 0usize;

    let capacity = |t: f64| -> f64 {
        if matches!(args.profile, Profile::Step) {
            return if (8.0..16.0).contains(&t) { 15e6 } else { 60e6 };
        }
        if matches!(args.profile, Profile::WanStep) {
            return if (8.0..16.0).contains(&t) { 10e6 } else { 35e6 };
        }
        // Two incommensurate sines: smooth, but never quite periodic.
        let w = 0.5
            + 0.32 * (t / link.fade_s * std::f64::consts::TAU).sin()
            + 0.18 * (t / (link.fade_s * 0.37) * std::f64::consts::TAU + args.seed as f64).sin();
        (link.min_mbps + (link.max_mbps - link.min_mbps) * w.clamp(0.0, 1.0)) * 1e6
    };

    low_timer_slack();
    loop {
        if start.is_some_and(|s: Instant| s.elapsed().as_secs() >= args.secs) {
            break;
        }
        let n = match host_sock.recv_from(&mut buf) {
            Ok((n, _)) => n,
            Err(e) if is_timeout(&e) => continue,
            Err(_) => continue,
        };
        let Some(dst) = *client.lock().unwrap() else {
            continue;
        };
        let now = Instant::now();
        let media_elapsed = observe_media(&mut start, &buf[..n], now);
        if let Some(t0) = start
            && media_epoch_us.is_none()
        {
            media_epoch_us = Some(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)?
                    .saturating_sub(t0.elapsed())
                    .as_micros(),
            );
            *started.lock().unwrap() = Some(t0);
        }
        let t = media_elapsed.unwrap_or_default().as_secs_f64();
        let t0 = start.unwrap_or(now);
        // Hide the host's advertised direct endpoints on discovery Pongs (session_id == 0) so the client
        // cannot route around the simulator, without stripping game_fps from in-session Pongs (session_id != 0).
        let is_discovery_pong =
            n >= 16 && &buf[..2] == b"SD" && buf[3] == 2 && buf[4..8] == [0, 0, 0, 0];
        let n = if is_discovery_pong { 16 } else { n };

        let mut setup = Second::default();
        while start.is_some() && secs.len() <= t as usize {
            let s = secs.len() as f64;
            let cap = (0..10).map(|i| capacity(s + i as f64 / 10.0)).sum::<f64>() / 10.0;
            secs.push(Second {
                cap_bits: cap,
                ..Default::default()
            });
        }
        let sec = secs.get_mut(t as usize).unwrap_or(&mut setup);
        let cap = capacity(t);
        if let Some(max_mtu) = link.max_udp_payload
            && n > max_mtu
        {
            sec.mtu_drops += 1;
            continue;
        }

        if link.stalls_per_s > 0.0 {
            while next_stall_s <= t {
                let stall_at = t0 + Duration::from_secs_f64(next_stall_s);
                let stall = rng.range(link.stall_ms) / 1000.0;
                busy_until = busy_until.max(stall_at) + Duration::from_secs_f64(stall);
                next_stall_s += -rng.next().max(1e-9).ln() / link.stalls_per_s;
            }
        }

        if start.is_some()
            && let Some(back) = away_until(
                args.profile,
                busy_until
                    .max(now)
                    .saturating_duration_since(t0)
                    .as_secs_f64(),
            )
        {
            busy_until = t0 + Duration::from_secs_f64(back);
        }
        let backlog = busy_until.saturating_duration_since(now);
        while queued.front().is_some_and(|&(leaves, _)| leaves <= now) {
            queued_bytes -= queued.pop_front().unwrap().1;
        }
        if queued_bytes + n > link.queue_bytes {
            sec.tail_drops += 1;
            continue;
        }
        busy_until = busy_until.max(now) + Duration::from_secs_f64((n + 60) as f64 * 8.0 / cap);
        queued.push_back((busy_until, n));
        queued_bytes += n;
        in_loss = rng.next()
            < if in_loss {
                link.loss_stay
            } else {
                link.loss_enter
            };
        if in_loss {
            sec.rf_drops += 1;
            continue;
        }
        let extra = (link.base_delay_ms + rng.next() * link.jitter_ms) / 1000.0;
        let is_wan = matches!(
            args.profile,
            Profile::WanNear
                | Profile::WanFar
                | Profile::WanLong
                | Profile::WanStep
                | Profile::VpnMtu
        );
        let deliver_at = if is_wan {
            busy_until + Duration::from_secs_f64(extra)
        } else {
            last_delivery = last_delivery.max(busy_until + Duration::from_secs_f64(extra));
            last_delivery
        };
        sec.sent_bytes += n as u64;
        sec.qdelay_ms.push(backlog.as_secs_f64() * 1000.0);
        down.push(deliver_at, buf[..n].to_vec(), dst);
    }
    stop.store(true, Ordering::Relaxed);
    down.wake_for_shutdown();
    up.wake_for_shutdown();
    for t in threads {
        let _ = t.join();
    }

    println!("sec  capacity  delivered  q_p95_ms  tail_drop  rf_drop  mtu_drop");
    for (i, s) in secs.iter_mut().enumerate() {
        s.qdelay_ms.sort_by(f64::total_cmp);
        let p95 = s
            .qdelay_ms
            .get(s.qdelay_ms.len() * 95 / 100)
            .copied()
            .unwrap_or(0.0);
        println!(
            "{i:3}  {:7.1}M  {:8.1}M  {p95:8.1}  {:9}  {:7}  {:8}",
            s.cap_bits / 1e6,
            s.sent_bytes as f64 * 8.0 / 1e6,
            s.tail_drops,
            s.rf_drops,
            s.mtu_drops
        );
    }
    if args.bench_timing
        && let Some(epoch) = media_epoch_us
    {
        println!("NETSIM_TIMING media_epoch_us={epoch}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn earlier_deadline_interrupts_wire_wait() {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_millis(18)))
            .unwrap();
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        let dst = receiver.local_addr().unwrap();
        let wire = Wire::new();
        let stop = AtomicBool::new(false);
        let later = Instant::now() + Duration::from_secs(2);
        wire.push(later, vec![2], dst);

        std::thread::scope(|scope| {
            scope.spawn(|| wire.run(&sender, &stop));
            let wait_limit = Instant::now() + Duration::from_secs(1);
            while !wire.waiting_for_deadline.load(Ordering::Relaxed) && Instant::now() < wait_limit
            {
                std::thread::yield_now();
            }
            let was_waiting = wire.waiting_for_deadline.load(Ordering::Relaxed);
            // push acquires the same mutex, so it cannot notify before the timed wait releases it.
            let inserted = Instant::now();
            wire.push(inserted, vec![1], dst);
            let mut data = [0u8; 1];
            let received = receiver.recv(&mut data);
            let elapsed = inserted.elapsed();
            stop.store(true, Ordering::Relaxed);
            wire.wake_for_shutdown();

            assert!(was_waiting);
            assert_eq!(received.unwrap(), 1);
            assert_eq!(data, [1]);
            assert!(elapsed < Duration::from_millis(20), "{elapsed:?}");
        });
    }

    #[test]
    fn discovery_does_not_start_the_media_clock() {
        let now = Instant::now();
        for media_kind in [5, 6, 13] {
            let mut start = None;
            for (second, kind) in [1, 2, 3, 4].into_iter().enumerate() {
                let packet = [b'S', b'D', 2, kind, 0, 0, 0, 0];
                assert_eq!(
                    observe_media(
                        &mut start,
                        &packet,
                        now + Duration::from_secs(8 * second as u64)
                    ),
                    None
                );
                assert_eq!(start, None);
            }
            let packet = [b'S', b'D', 2, media_kind, 0, 0, 0, 1];
            let first = now + Duration::from_secs(32);
            assert_eq!(
                observe_media(&mut start, &packet, first),
                Some(Duration::ZERO)
            );
            assert_eq!(start, Some(first));
            let pong = [b'S', b'D', 2, 2, 0, 0, 0, 0];
            assert_eq!(
                observe_media(&mut start, &pong, first + Duration::from_secs(8)),
                Some(Duration::from_secs(8))
            );
            assert_eq!(start, Some(first));
        }
    }
}
