//! Reproducible Wi-Fi link simulator: a UDP proxy that sits between deckstream-client and
//! deckstream-host on one machine.
//!
//! Wi-Fi does not behave like "random loss + random jitter". The MAC retries and re-orders internally,
//! so the IP layer mostly sees an in-order FIFO whose service rate moves around (MCS changes) and which
//! occasionally stalls for tens of ms (retries, contention, scans), then flushes a burst. Packets are
//! lost mainly because that FIFO overflows, plus a little residual bursty loss. That is the model here.

use anyhow::{Context, Result};
use clap::{Parser, ValueEnum};
use std::collections::VecDeque;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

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
}

impl Profile {
    fn link(self) -> Link {
        match self {
            Profile::Near => Link {
                min_mbps: 300.0, max_mbps: 400.0, fade_s: 10.0, stalls_per_s: 0.2, stall_ms: (4.0, 10.0),
                base_delay_ms: 1.5, jitter_ms: 0.5, queue_bytes: 1_000_000, loss_enter: 0.0, loss_stay: 0.0,
            },
            Profile::Nextroom => Link {
                min_mbps: 40.0, max_mbps: 80.0, fade_s: 9.0, stalls_per_s: 1.5, stall_ms: (10.0, 40.0),
                base_delay_ms: 2.0, jitter_ms: 1.5, queue_bytes: 500_000, loss_enter: 0.0025, loss_stay: 0.4,
            },
            Profile::Far => Link {
                min_mbps: 14.0, max_mbps: 32.0, fade_s: 9.0, stalls_per_s: 3.0, stall_ms: (15.0, 60.0),
                base_delay_ms: 3.0, jitter_ms: 3.0, queue_bytes: 300_000, loss_enter: 0.007, loss_stay: 0.4,
            },
            Profile::Lossy => Link {
                min_mbps: 400.0, max_mbps: 400.0, fade_s: 10.0, stalls_per_s: 1.0, stall_ms: (10.0, 35.0),
                base_delay_ms: 4.0, jitter_ms: 6.0, queue_bytes: 1_000_000, loss_enter: 0.023, loss_stay: 0.35,
            },
            Profile::Step => Link {
                min_mbps: 60.0, max_mbps: 60.0, fade_s: 10.0, stalls_per_s: 0.5, stall_ms: (8.0, 20.0),
                base_delay_ms: 2.0, jitter_ms: 1.0, queue_bytes: 400_000, loss_enter: 0.0, loss_stay: 0.0,
            },
            Profile::Scan => Link {
                min_mbps: 200.0, max_mbps: 300.0, fade_s: 10.0, stalls_per_s: 0.5, stall_ms: (4.0, 15.0),
                base_delay_ms: 2.0, jitter_ms: 1.0, queue_bytes: 2_000_000, loss_enter: 0.0, loss_stay: 0.0,
            },
        }
    }
}

#[derive(Parser, Debug)]
#[command(name = "deckstream-netsim", about = "Reproducible Wi-Fi link simulator for DeckStream")]
struct Args {
    /// Port the client connects to
    #[arg(long, default_value_t = 48900)]
    listen: u16,
    /// Port deckstream-host listens on (loopback)
    #[arg(long)]
    host_port: u16,
    #[arg(long, value_enum, default_value_t = Profile::Nextroom)]
    profile: Profile,
    #[arg(long, default_value_t = 1)]
    seed: u64,
    /// Stop after N seconds (measured from the first client packet) and print a summary
    #[arg(long, default_value_t = 3600)]
    secs: u64,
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

/// Packets in delivery order (the model never reorders, so a queue is enough).
struct Wire {
    q: Mutex<VecDeque<(Instant, Vec<u8>, SocketAddr)>>,
    cv: Condvar,
}

impl Wire {
    fn new() -> Arc<Self> {
        Arc::new(Self { q: Mutex::new(VecDeque::new()), cv: Condvar::new() })
    }

    fn push(&self, at: Instant, data: Vec<u8>, dst: SocketAddr) {
        self.q.lock().unwrap().push_back((at, data, dst));
        self.cv.notify_one();
    }

    fn run(&self, sock: &UdpSocket, stop: &AtomicBool) {
        low_timer_slack();
        while !stop.load(Ordering::Relaxed) {
            let mut q = self.q.lock().unwrap();
            let Some(&(at, _, _)) = q.front() else {
                let _ = self.cv.wait_timeout(q, Duration::from_millis(20)).unwrap();
                continue;
            };
            let now = Instant::now();
            if at > now {
                drop(q);
                std::thread::sleep((at - now).min(Duration::from_millis(20)));
                continue;
            }
            let (_, data, dst) = q.pop_front().unwrap();
            drop(q);
            let _ = sock.send_to(&data, dst);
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
}

fn is_timeout(e: &std::io::Error) -> bool {
    matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)
}

fn main() -> Result<()> {
    let args = Args::parse();
    let link = args.profile.link();
    let client_sock = Arc::new(UdpSocket::bind(("127.0.0.1", args.listen)).context("bind listen port")?);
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
    for (wire, sock) in [(Arc::clone(&down), Arc::clone(&client_sock)), (Arc::clone(&up), Arc::clone(&host_sock))] {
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
                let Ok((n, from)) = sock.recv_from(&mut buf) else { continue };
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
    let mut start: Option<Instant> = None;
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
        // Two incommensurate sines: smooth, but never quite periodic.
        let w = 0.5 + 0.32 * (t / link.fade_s * std::f64::consts::TAU).sin()
            + 0.18 * (t / (link.fade_s * 0.37) * std::f64::consts::TAU + args.seed as f64).sin();
        (link.min_mbps + (link.max_mbps - link.min_mbps) * w.clamp(0.0, 1.0)) * 1e6
    };

    low_timer_slack();
    loop {
        if start.is_some_and(|s| s.elapsed().as_secs() >= args.secs) {
            break;
        }
        let n = match host_sock.recv_from(&mut buf) {
            Ok((n, _)) => n,
            Err(e) if is_timeout(&e) => continue,
            Err(_) => continue,
        };
        let Some(dst) = *client.lock().unwrap() else { continue };
        let now = Instant::now();
        let t0 = *start.get_or_insert(now);
        started.lock().unwrap().get_or_insert(t0);
        let t = now.saturating_duration_since(t0).as_secs_f64();
        // Hide the host's advertised direct endpoints on discovery Pongs (session_id == 0) so the client
        // cannot route around the simulator, without stripping game_fps from in-session Pongs (session_id != 0).
        let is_discovery_pong =
            n >= 16 && &buf[..2] == b"DS" && buf[3] == 2 && buf[4..8] == [0, 0, 0, 0];
        let n = if is_discovery_pong { 16 } else { n };

        while secs.len() <= t as usize {
            let s = secs.len() as f64;
            let cap = (0..10).map(|i| capacity(s + i as f64 / 10.0)).sum::<f64>() / 10.0;
            secs.push(Second { cap_bits: cap, ..Default::default() });
        }
        let sec = &mut secs[t as usize];
        let cap = capacity(t);

        if link.stalls_per_s > 0.0 {
            while next_stall_s <= t {
                let stall_at = t0 + Duration::from_secs_f64(next_stall_s);
                let stall = rng.range(link.stall_ms) / 1000.0;
                busy_until = busy_until.max(stall_at) + Duration::from_secs_f64(stall);
                next_stall_s += -rng.next().max(1e-9).ln() / link.stalls_per_s;
            }
        }

        if let Some(back) = away_until(
            args.profile,
            busy_until
                .max(now)
                .saturating_duration_since(t0)
                .as_secs_f64(),
        ) {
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
        in_loss = rng.next() < if in_loss { link.loss_stay } else { link.loss_enter };
        if in_loss {
            sec.rf_drops += 1;
            continue;
        }
        let extra = (link.base_delay_ms + rng.next() * link.jitter_ms) / 1000.0;
        last_delivery = last_delivery.max(busy_until + Duration::from_secs_f64(extra));
        sec.sent_bytes += n as u64;
        sec.qdelay_ms.push(backlog.as_secs_f64() * 1000.0);
        down.push(last_delivery, buf[..n].to_vec(), dst);
    }
    stop.store(true, Ordering::Relaxed);
    for t in threads {
        let _ = t.join();
    }

    println!("sec  capacity  delivered  q_p95_ms  tail_drop  rf_drop");
    for (i, s) in secs.iter_mut().enumerate() {
        s.qdelay_ms.sort_by(f64::total_cmp);
        let p95 = s.qdelay_ms.get(s.qdelay_ms.len() * 95 / 100).copied().unwrap_or(0.0);
        println!(
            "{i:3}  {:7.1}M  {:8.1}M  {p95:8.1}  {:9}  {:7}",
            s.cap_bits / 1e6,
            s.sent_bytes as f64 * 8.0 / 1e6,
            s.tail_drops,
            s.rf_drops
        );
    }
    Ok(())
}
