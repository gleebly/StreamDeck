use crate::recovery::{Ask, Evidence, LinkClock, nack_limit, shards_to_request_with_tail};
use anyhow::{Context, Result, bail};
use streamdeck_proto::{
    DEFAULT_PORT, PROTOCOL_VERSION,
    pairing::PairBundle,
    crypto::{InputCipher, handshake_tag, verify_handshake_tag},
    fec::{FecCodecCache, is_frame_ready_mask},
    packet::*,
    wifi::WifiLink,
};
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::{BTreeMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6, ToSocketAddrs, UdpSocket};
#[cfg(target_os = "linux")]
use std::net::SocketAddrV4;
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

/// Request ID, applied cap, and host minimum and maximum, in kbps.
pub type BitrateCapAck = (u32, u32, u32, u32);

#[derive(Debug, Clone, Default)]
pub struct TelemetryStats {
    pub connected: bool,
    pub host_disconnected: bool,
    pub endpoint: String,
    pub path_label: String,
    pub codec: String,
    pub fps: f32,
    /// New pictures per second the game itself produces, as reported by the host.
    pub game_fps: Option<u8>,
    pub bitrate_mbps: f32,
    pub rtt_ms: f32,
    pub decode_ms: f32,
    /// Upload and drawing, excluding the wait for presentation.
    pub render_ms: f32,
    pub present_ms: f32,
    pub jitter_ms: f32,
    pub loss_pct: f32,
    pub fec_recovered_total: u64,
    pub nack_sent_total: u64,
    pub frames_received: u64,
    pub decoded_frames: u64,
    pub frames_dropped: u64,
    pub decoder_error: Option<String>,
    pub decoder_eos: bool,
    /// First complete encoded frame delivered since the decoder last produced a picture.
    pub awaiting_decode_since: Option<Instant>,
    pub last_encoded_at: Option<Instant>,
    pub bitrate_cap_ack: Option<BitrateCapAck>,
    pub wifi: Option<WifiLink>,
    /// How long nothing at all has arrived from the host.
    pub silent_ms: u32,
    /// Since the last line of the quality log.
    pub interval: IntervalStats,
}

impl TelemetryStats {
    pub fn record_encoded(&mut self, at: Instant) {
        // Don't charge a network outage to the decoder when frames begin flowing again.
        if self.last_encoded_at.is_some_and(|last| at.saturating_duration_since(last) > Duration::from_millis(1500)) {
            self.awaiting_decode_since = None;
        }
        self.awaiting_decode_since.get_or_insert(at);
        self.last_encoded_at = Some(at);
    }
}

#[derive(Debug, Clone, Default)]
pub struct IntervalStats {
    pub longest_gap_ms: f32,
    pub gaps_over_50ms: u32,
    pub worst_queue_ms: f32,
    pub audio_delay_ms: f32,
    /// Sound that was missing and had to be made up.
    pub audio_concealed_ms: f32,
}

/// Follows the Wi-Fi link and writes a line about the stream every few seconds, so that a session that felt bad can
/// be understood afterwards.
pub fn spawn_quality_log(stats: Arc<Mutex<TelemetryStats>>, stop_flag: Arc<AtomicBool>) {
    const EVERY_S: u32 = 5;
    let run = move || {
        let mut before = TelemetryStats::default();
        for second in 1u32.. {
            std::thread::sleep(Duration::from_secs(1));
            if stop_flag.load(Ordering::Relaxed) {
                return;
            }
            let wifi = WifiLink::current();
            let mut live = stats.lock().unwrap();
            live.wifi = wifi;
            if !second.is_multiple_of(EVERY_S) {
                continue;
            }
            let st = live.clone();
            live.interval = IntervalStats::default();
            drop(live);
            log::info!(
                "quality: {:.0} fps {:.1} Mbps rtt {:.1} ms queue {:.0} ms | gap {:.0} ms, {} over 50 | loss {:.1}% fec {} \
                 nack {} dropped {} | sound {:.0} ms behind, {:.0} ms made up | {} | {}",
                (st.frames_received - before.frames_received) as f32 / EVERY_S as f32,
                st.bitrate_mbps,
                st.rtt_ms,
                st.interval.worst_queue_ms,
                st.interval.longest_gap_ms,
                st.interval.gaps_over_50ms,
                st.loss_pct,
                st.fec_recovered_total - before.fec_recovered_total,
                st.nack_sent_total - before.nack_sent_total,
                st.frames_dropped - before.frames_dropped,
                st.interval.audio_delay_ms,
                st.interval.audio_concealed_ms,
                st.path_label,
                st.wifi.map_or("no Wi-Fi".into(), |w| w.to_string()),
            );
            before = st;
        }
    };
    if let Err(e) = std::thread::Builder::new().name("ds-quality".into()).spawn(run) {
        log::warn!("No quality log: {e}");
    }
}

#[derive(Default)]
struct ZeroTierNetworks {
    v4_subnets: Vec<(u32, u32)>,
    v6_prefixes: Vec<u64>,
}

impl ZeroTierNetworks {
    fn add_v4(&mut self, ip: Ipv4Addr, mask: u32) {
        let subnet = (u32::from(ip) & mask, mask);
        if mask != 0 && !ip.is_loopback() && !ip.is_unspecified() && !self.v4_subnets.contains(&subnet) {
            self.v4_subnets.push(subnet);
        }
    }

    fn add_v6(&mut self, ip: Ipv6Addr) {
        let prefix = (u128::from(ip) >> 64) as u64;
        if !ip.is_unicast_link_local() && !ip.is_loopback() && !ip.is_unspecified()
            && !self.v6_prefixes.contains(&prefix)
        {
            self.v6_prefixes.push(prefix);
        }
    }
}

#[cfg(target_os = "linux")]
fn zerotier_interfaces() -> Option<ZeroTierNetworks> {
    let mut list = std::ptr::null_mut();
    // SAFETY: getifaddrs writes an allocated list to list on success, freed below.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return None;
    }
    let mut networks = ZeroTierNetworks::default();
    let mut cur = list;
    while !cur.is_null() {
        // SAFETY: the node, name, and non-null addresses are owned by the list.
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        if ifa.ifa_flags & libc::IFF_UP as libc::c_uint == 0
            || ifa.ifa_name.is_null()
            || ifa.ifa_addr.is_null()
        {
            continue;
        }
        let name = unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) }.to_string_lossy().to_ascii_lowercase();
        if !name.starts_with("zt") && !name.contains("zerotier") {
            continue;
        }
        // SAFETY: each cast is guarded by the corresponding address family.
        unsafe {
            match i32::from((*ifa.ifa_addr).sa_family) {
                libc::AF_INET if !ifa.ifa_netmask.is_null()
                    && i32::from((*ifa.ifa_netmask).sa_family) == libc::AF_INET =>
                {
                    let addr = &*ifa.ifa_addr.cast::<libc::sockaddr_in>();
                    let mask = &*ifa.ifa_netmask.cast::<libc::sockaddr_in>();
                    networks.add_v4(
                        Ipv4Addr::from(u32::from_be(addr.sin_addr.s_addr)),
                        u32::from_be(mask.sin_addr.s_addr),
                    );
                }
                libc::AF_INET6 => {
                    let addr = &*ifa.ifa_addr.cast::<libc::sockaddr_in6>();
                    networks.add_v6(Ipv6Addr::from(addr.sin6_addr.s6_addr));
                }
                _ => {}
            }
        }
    }
    // SAFETY: the list came from a successful getifaddrs and is freed once.
    unsafe { libc::freeifaddrs(list) };
    Some(networks)
}

fn read_zerotier_networks() -> ZeroTierNetworks {
    #[cfg(target_os = "linux")]
    if let Some(networks) = zerotier_interfaces() {
        return networks;
    }

    let mut networks = ZeroTierNetworks::default();
    let mut cmd = std::process::Command::new("zerotier-cli");
    cmd.args(["-j", "listnetworks"]);
    let Some(entries) = overlay_cli_output(&mut cmd, &AtomicBool::new(false))
        .and_then(|out| serde_json::from_slice::<Vec<serde_json::Value>>(&out).ok())
    else {
        return networks;
    };
    for network in entries.iter().filter(|n| n["status"] == "OK") {
        if let Some(addresses) = network["assignedAddresses"].as_array() {
            for cidr in addresses.iter().filter_map(|addr| addr.as_str()) {
                let Some((addr, prefix)) = cidr.split_once('/') else { continue };
                match (addr.parse::<IpAddr>(), prefix.parse::<u32>()) {
                    (Ok(IpAddr::V4(ip)), Ok(prefix @ 1..=32)) => networks.add_v4(ip, u32::MAX << (32 - prefix)),
                    (Ok(IpAddr::V6(ip)), Ok(1..=128)) => networks.add_v6(ip),
                    _ => {}
                }
            }
        }
    }
    networks
}

fn with_zerotier_networks<T>(read: impl FnOnce(&ZeroTierNetworks) -> T) -> T {
    static CACHE: Mutex<Option<(Instant, ZeroTierNetworks)>> = Mutex::new(None);
    let mut cache = CACHE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if cache.as_ref().is_none_or(|(at, _)| at.elapsed() >= Duration::from_secs(5)) {
        *cache = Some((Instant::now(), read_zerotier_networks()));
    }
    read(&cache.as_ref().unwrap().1)
}

/// Classifies the selected peer IP for path selection and the HUD.
pub fn classify_path(addr: SocketAddr) -> &'static str {
    with_zerotier_networks(|zt| classify_path_with_zerotier(addr, &zt.v4_subnets, &zt.v6_prefixes))
}

pub fn is_overlay_path(label: &str) -> bool {
    matches!(label, "TAILSCALE" | "ZEROTIER")
}

pub(crate) fn classify_path_with_zerotier(
    addr: SocketAddr,
    zt_v4_subnets: &[(u32, u32)],
    zt_v6_prefixes: &[u64],
) -> &'static str {
    match addr.ip().to_canonical() {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            if zt_v4_subnets.iter().any(|&(net, mask)| u32::from(v4) & mask == net) {
                "ZEROTIER"
            } else if v4.is_loopback() || v4.is_private() {
                "LAN"
            } else if o[0] == 100 && (o[1] & 0xC0) == 64 {
                "TAILSCALE"
            } else {
                "DIRECT-V4"
            }
        }
        IpAddr::V6(v6) => {
            let s0 = v6.segments()[0];
            if zt_v6_prefixes.contains(&((u128::from(v6) >> 64) as u64)) {
                "ZEROTIER"
            } else if v6.is_loopback() {
                "LAN"
            } else if s0 == 0xfd7a {
                "TAILSCALE"
            } else if (s0 & 0xfe00) == 0xfc00 || (s0 & 0xffc0) == 0xfe80 {
                "LAN-V6"
            } else {
                "DIRECT-V6"
            }
        }
    }
}

/// Sliding 256-packet sequence tracker immune to Wi-Fi packet reordering, with an adaptive
/// evaluation horizon (`32..180` packets) so every sequence number is evaluated EXACTLY ONCE,
/// and a 7-tick (~140ms) rolling window so small packet-count scenes don't report noisy 20% spikes.
struct LossTracker {
    initialized: bool,
    max_seq: u32,
    eval_seq: u32,
    horizon: u32,
    bitmap: [u64; 4],
    lost_in_window: u32,
    total_in_window: u32,
    received_since_report: u32,
    recent_ticks: [(u32, u32); 7],
    recent_idx: usize,
}

impl LossTracker {
    fn new() -> Self {
        Self {
            initialized: false,
            max_seq: 0,
            eval_seq: 0,
            horizon: 64,
            bitmap: [0; 4],
            lost_in_window: 0,
            total_in_window: 0,
            received_since_report: 0,
            recent_ticks: [(0, 0); 7],
            recent_idx: 0,
        }
    }

    fn get_bit(&self, age: u32) -> bool {
        let idx = (age / 64) as usize;
        let bit = age % 64;
        (self.bitmap[idx] & (1u64 << bit)) != 0
    }

    fn set_bit(&mut self, age: u32) {
        let idx = (age / 64) as usize;
        let bit = age % 64;
        self.bitmap[idx] |= 1u64 << bit;
    }

    fn shift_bitmap_up(&mut self, steps: u32) {
        if steps >= 256 {
            self.bitmap = [0; 4];
            return;
        }
        for _ in 0..steps {
            let c0 = self.bitmap[0] >> 63;
            let c1 = self.bitmap[1] >> 63;
            let c2 = self.bitmap[2] >> 63;
            self.bitmap[3] = (self.bitmap[3] << 1) | c2;
            self.bitmap[2] = (self.bitmap[2] << 1) | c1;
            self.bitmap[1] = (self.bitmap[1] << 1) | c0;
            self.bitmap[0] <<= 1;
        }
    }

    fn evaluate_up_to_horizon(&mut self) {
        loop {
            let dist = self.max_seq.wrapping_sub(self.eval_seq) as i32;
            if dist < self.horizon as i32 {
                break;
            }
            let age = dist as u32;
            if self.total_in_window < 10_000 {
                self.total_in_window += 1;
                let received = if age < 256 { self.get_bit(age) } else { false };
                if !received {
                    self.lost_in_window += 1;
                }
            }
            self.eval_seq = self.eval_seq.wrapping_add(1);
        }
    }

    fn record(&mut self, seq: u32) {
        self.received_since_report = self.received_since_report.saturating_add(1);
        if !self.initialized {
            self.initialized = true;
            self.max_seq = seq;
            self.eval_seq = seq;
            self.bitmap = [0; 4];
            self.set_bit(0);
            return;
        }

        let diff = seq.wrapping_sub(self.max_seq) as i32;
        if diff >= 256 {
            // A jump past the whole bitmap (a blackout): settle what the bitmap still holds, then start over at
            // `seq`. What was never seen in the jump is a discontinuity, not hundreds of measured losses.
            for _ in 0..256 {
                let age = self.max_seq.wrapping_sub(self.eval_seq);
                if age as i32 >= 0 && age < 256 && self.total_in_window < 10_000 {
                    self.total_in_window += 1;
                    if !self.get_bit(age) {
                        self.lost_in_window += 1;
                    }
                }
                if self.eval_seq == self.max_seq {
                    break;
                }
                self.eval_seq = self.eval_seq.wrapping_add(1);
            }
            self.max_seq = seq;
            self.eval_seq = seq;
            self.bitmap = [0; 4];
            self.set_bit(0);
        } else if diff > 0 {
            let steps = diff as u32;
            // First evaluate any packets that would fall past the 256-bit bitmap edge!
            let min_keep = seq.wrapping_sub(255);
            let mut safety = 0u32;
            while (min_keep.wrapping_sub(self.eval_seq) as i32) > 0 && safety < 512 {
                let age = self.max_seq.wrapping_sub(self.eval_seq);
                if self.total_in_window < 10_000 {
                    self.total_in_window += 1;
                    let received = if age < 256 { self.get_bit(age) } else { false };
                    if !received {
                        self.lost_in_window += 1;
                    }
                }
                self.eval_seq = self.eval_seq.wrapping_add(1);
                safety += 1;
            }
            if safety >= 512 {
                self.eval_seq = min_keep;
            }

            self.shift_bitmap_up(steps);
            self.max_seq = seq;
            self.set_bit(0);
            self.evaluate_up_to_horizon();
        } else {
            let age = diff.unsigned_abs();
            if age < 256 {
                self.set_bit(age);
            }
        }
    }

    fn take_loss_permille(&mut self) -> u16 {
        // Adapt reorder horizon to ~35ms of packet flow (32..180 packets)
        if self.received_since_report > 0 {
            self.horizon = self.received_since_report.clamp(32, 180);
            self.received_since_report = 0;
            if self.initialized {
                self.evaluate_up_to_horizon();
            }
        }
        self.recent_ticks[self.recent_idx] = (self.lost_in_window, self.total_in_window);
        self.recent_idx = (self.recent_idx + 1) % self.recent_ticks.len();
        self.lost_in_window = 0;
        self.total_in_window = 0;

        let mut sum_lost = 0u64;
        let mut sum_total = 0u64;
        for &(l, t) in &self.recent_ticks {
            sum_lost += l as u64;
            sum_total += t as u64;
        }
        (sum_lost * 1000)
            .checked_div(sum_total)
            .map_or(0, |v| v.min(1000) as u16)
    }
}

/// Measures downlink one-way queueing delay on EVERY received video shard using a 4-bucket 20s
/// sliding minimum clock-offset baseline (works even during packet loss & keyframe waits!).
struct OwdQueueTracker {
    epoch: Instant,
    unwrapped_send_us: u64,
    last_raw_send_us: Option<u32>,
    buckets: [(u64, i64); 4],
}

impl OwdQueueTracker {
    fn new(now: Instant) -> Self {
        Self {
            epoch: now,
            unwrapped_send_us: 0,
            last_raw_send_us: None,
            buckets: [(u64::MAX, i64::MAX); 4],
        }
    }

    fn observe(&mut self, raw_send_time_us: u32, now: Instant) -> u32 {
        let local_us = now.saturating_duration_since(self.epoch).as_micros() as i64;
        let host_us = match self.last_raw_send_us {
            None => {
                self.last_raw_send_us = Some(raw_send_time_us);
                self.unwrapped_send_us = raw_send_time_us as u64;
                self.unwrapped_send_us
            }
            Some(prev) => {
                let delta = raw_send_time_us.wrapping_sub(prev) as i32;
                if delta >= 0 {
                    self.unwrapped_send_us = self.unwrapped_send_us.wrapping_add(delta as u64);
                    self.last_raw_send_us = Some(raw_send_time_us);
                    self.unwrapped_send_us
                } else {
                    // Out-of-order / NACK retransmitted shard: compute its host timestamp without moving cursor back
                    self.unwrapped_send_us
                        .saturating_sub(delta.unsigned_abs() as u64)
                }
            }
        };

        let offset = local_us - (host_us as i64);
        let b_idx = self.bucket(now);
        let slot = (b_idx % 4) as usize;
        if self.buckets[slot].0 != b_idx {
            self.buckets[slot] = (b_idx, offset);
        } else if offset < self.buckets[slot].1 {
            self.buckets[slot].1 = offset;
        }

        let min_off = self.min_offset(now).unwrap_or(offset);
        (offset - min_off).clamp(0, 500_000) as u32
    }

    fn bucket(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.epoch).as_millis() as u64 / 5_000
    }

    /// Local clock minus host clock, plus the delay of an empty path.
    fn min_offset(&self, now: Instant) -> Option<i64> {
        let cur = self.bucket(now);
        let recent = self
            .buckets
            .iter()
            .filter(|(idx, _)| *idx != u64::MAX && *idx <= cur && cur - *idx < 4);
        recent.map(|&(_, v)| v).min()
    }

    /// Send timestamp a packet arriving right now would carry if nothing were queued.
    fn host_clock_us(&self, now: Instant) -> u32 {
        let local_us = now.saturating_duration_since(self.epoch).as_micros() as i64;
        (local_us - self.min_offset(now).unwrap_or(0)) as u32
    }
}

pub fn resolve_endpoints(hosts: &[String], default_port: u16) -> Vec<SocketAddr> {
    let mut out = Vec::new();
    for h in hosts {
        let candidate = if h.starts_with('[') && h.contains("]:") {
            h.clone()
        } else if h.starts_with('[') && h.ends_with(']') {
            format!("{h}:{default_port}")
        } else if h.contains(':') && !h.starts_with('[') && h.matches(':').count() > 1 {
            format!("[{h}]:{default_port}")
        } else if h.contains(':') {
            h.clone()
        } else {
            format!("{h}:{default_port}")
        };

        if let Ok(addrs) = candidate.to_socket_addrs() {
            for a in addrs {
                if !out.contains(&a) {
                    out.push(a);
                }
            }
        } else {
            log::warn!("Could not resolve host endpoint '{h}'");
        }
    }
    out
}

/// Requests authenticated update metadata from the paired endpoint.
pub fn query_host_update_info(
    peer: SocketAddr, psk: &str, client_version: &str, target: &str,
) -> Result<UpdateInfoReplyPayload> {
    query_host_update_info_for_protocol(peer, psk, client_version, target, PROTOCOL_VERSION)
}

pub(crate) fn query_host_update_info_for_protocol(
    peer: SocketAddr, psk: &str, client_version: &str, target: &str, host_protocol: u8,
) -> Result<UpdateInfoReplyPayload> {
    let socket = create_dual_stack_client_socket()?;
    socket.connect(to_v6_mapped(peer))?;
    let nonce = streamdeck_proto::pairing::random_bytes()?;
    let mut request = encode_update_info_req(psk, &UpdateInfoReqPayload {
        client_version: client_version.to_owned(),
        target: target.to_owned(),
        nonce,
        auth_tag: [0; 16],
    })?;
    // The stable update payload is signed independently of the framing version.
    request[2] = host_protocol;
    socket.send(&request)?;

    let deadline = Instant::now() + Duration::from_millis(1500);
    let mut buf = [0; 1024];
    loop {
        let now = Instant::now();
        if now >= deadline {
            bail!("host update query timed out");
        }
        socket.set_read_timeout(Some(deadline - now))?;
        let n = match socket.recv(&mut buf) {
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e).context("receiving host update info"),
        };
        let packet = &buf[..n];
        // The update payload has its own stable format and authentication across builds.
        let body = match parse_header(packet) {
            Ok((PacketType::UpdateInfoReply, 0, body)) => body,
            _ if foreign_protocol_version(packet).is_some()
                && packet[3] == PacketType::UpdateInfoReply as u8 && packet[4..8] == [0; 4] =>
            {
                &packet[HEADER_LEN..]
            }
            _ => continue,
        };
        if let Ok(reply) = decode_update_info_reply(psk, body)
            && reply.nonce == nonce
        {
            return Ok(reply);
        }
    }
}

pub fn create_dual_stack_client_socket() -> Result<UdpSocket> {
    let sock = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
    sock.set_only_v6(false)?;
    let _ = sock.set_recv_buffer_size(8 * 1024 * 1024);
    let _ = sock.set_send_buffer_size(1024 * 1024);
    // Requests for lost packets and the controller ahead of downloads on the Wi-Fi (see `wifi::priority_tos`).
    // The video class, not the voice class: that one would cut into the host's video more often than needed.
    if let Some(tos) = streamdeck_proto::wifi::priority_tos() {
        let _ = sock.set_tos(tos);
        #[cfg(unix)]
        let _ = sock.set_tclass_v6(tos);
    }
    let bind_addr = SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0);
    sock.bind(&bind_addr.into())?;
    let std_sock: UdpSocket = sock.into();
    std_sock.set_read_timeout(Some(Duration::from_millis(2)))?;
    Ok(std_sock)
}

#[cfg(target_os = "linux")]
fn sockaddr_to_std(storage: &libc::sockaddr_storage) -> Option<SocketAddr> {
    match storage.ss_family as libc::c_int {
        libc::AF_INET => {
            let sin = unsafe { &*(storage as *const _ as *const libc::sockaddr_in) };
            let ip = Ipv4Addr::from(sin.sin_addr.s_addr.to_ne_bytes());
            let port = u16::from_be(sin.sin_port);
            Some(SocketAddr::V4(SocketAddrV4::new(ip, port)))
        }
        libc::AF_INET6 => {
            let sin6 = unsafe { &*(storage as *const _ as *const libc::sockaddr_in6) };
            let ip = Ipv6Addr::from(sin6.sin6_addr.s6_addr);
            let port = u16::from_be(sin6.sin6_port);
            Some(SocketAddr::V6(SocketAddrV6::new(
                ip,
                port,
                u32::from_be(sin6.sin6_flowinfo),
                sin6.sin6_scope_id,
            )))
        }
        _ => None,
    }
}

/// Zero-allocation Linux `recvmmsg()` batch UDP receiver: drains up to 32 packets in ONE syscall!
///
/// The headers point into the buffers next to them, so every array lives in its own `Box` of fixed size: moving
/// the receiver moves only the boxes' pointers, never what the headers point at.
#[cfg(target_os = "linux")]
struct BatchReceiver {
    bufs: Box<[[u8; 2048]; Self::BATCH]>,
    addrs: Box<[libc::sockaddr_storage; Self::BATCH]>,
    /// Read only by the kernel, through `msgs`; held so the memory lives as long as the headers.
    _iovs: Box<[libc::iovec; Self::BATCH]>,
    msgs: Box<[libc::mmsghdr; Self::BATCH]>,
    /// How many headers the last `recvmmsg` filled in; only those need their in/out fields set back.
    last_count: usize,
}

#[cfg(target_os = "linux")]
impl BatchReceiver {
    const BATCH: usize = 32;
    const NAME_LEN: libc::socklen_t = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;

    fn new() -> Self {
        let mut bufs = Box::new([[0u8; 2048]; Self::BATCH]);
        // SAFETY (all three): `sockaddr_storage`, `iovec` and `mmsghdr` are plain C structs of integers and raw
        // pointers, for which all-zero bytes are a valid value (null pointers, zero lengths).
        let mut addrs: Box<[libc::sockaddr_storage; Self::BATCH]> = Box::new(unsafe { std::mem::zeroed() });
        // SAFETY: as above.
        let mut iovs: Box<[libc::iovec; Self::BATCH]> = Box::new(unsafe { std::mem::zeroed() });
        // SAFETY: as above.
        let mut msgs: Box<[libc::mmsghdr; Self::BATCH]> = Box::new(unsafe { std::mem::zeroed() });
        for i in 0..Self::BATCH {
            iovs[i].iov_base = bufs[i].as_mut_ptr().cast();
            iovs[i].iov_len = bufs[i].len();
            let hdr = &mut msgs[i].msg_hdr;
            hdr.msg_name = (&raw mut addrs[i]).cast();
            hdr.msg_namelen = Self::NAME_LEN;
            hdr.msg_iov = &raw mut iovs[i];
            hdr.msg_iovlen = 1;
            hdr.msg_control = std::ptr::null_mut();
            hdr.msg_controllen = 0;
            hdr.msg_flags = 0;
            msgs[i].msg_len = 0;
        }
        Self { bufs, addrs, _iovs: iovs, msgs, last_count: 0 }
    }

    fn recv_batch(&mut self, sock: &UdpSocket) -> usize {
        // The kernel writes `msg_namelen`, `msg_flags` and `msg_len` of the messages it fills in, and nothing in
        // the others; the pointers and buffer lengths set up in `new` never change.
        for m in &mut self.msgs[..self.last_count] {
            m.msg_hdr.msg_namelen = Self::NAME_LEN;
            m.msg_hdr.msg_flags = 0;
            m.msg_len = 0;
        }
        // MSG_WAITFORONE: blocks up to socket SO_RCVTIMEO (2ms) for the FIRST packet, then immediately
        // drains all remaining queued packets in the kernel ring without waiting!
        // SAFETY: `msgs` holds `BATCH` headers, each pointing at one `iovec` in `iovs` and one `sockaddr_storage`
        // in `addrs` with `msg_namelen` set to its size, and each `iovec` at a 2048-byte buffer in `bufs`. All four
        // arrays are boxed and owned by `self`, so they stay at the same addresses and outlive this call; nothing
        // else reads or writes them while the kernel fills them in.
        let n = unsafe {
            libc::recvmmsg(
                sock.as_raw_fd(),
                self.msgs.as_mut_ptr(),
                Self::BATCH as libc::c_uint,
                libc::MSG_WAITFORONE,
                std::ptr::null_mut(),
            )
        };
        self.last_count = usize::try_from(n).unwrap_or(0).min(Self::BATCH);
        self.last_count
    }

    fn packet(&self, idx: usize) -> Option<(&[u8], SocketAddr)> {
        let len = (self.msgs.get(idx)?.msg_len as usize).min(self.bufs[idx].len());
        let addr = sockaddr_to_std(&self.addrs[idx])?;
        Some((&self.bufs[idx][..len], addr))
    }
}

fn to_v6_mapped(addr: SocketAddr) -> SocketAddr {
    match addr {
        SocketAddr::V6(_) => addr,
        SocketAddr::V4(v4) => {
            SocketAddr::V6(SocketAddrV6::new(v4.ip().to_ipv6_mapped(), v4.port(), 0, 0))
        }
    }
}

/// Most host endpoints worth probing at once: a few per path (LAN, IPv6, Tailscale, UPnP) and more than enough.
const MAX_PROBED_ENDPOINTS: usize = 16;

/// Whether an endpoint the host advertised in a `Pong` may be probed. The list comes off the network unsigned,
/// so it must not point the client's pings at a broadcast or multicast group, at nothing, or at this machine
/// itself, unless the host was configured on this machine to begin with (`allow_loopback`).
fn is_valid_discovered_endpoint(ep: SocketAddr, allow_loopback: bool) -> bool {
    let ip = ep.ip().to_canonical();
    let broadcast = matches!(ip, IpAddr::V4(v4) if v4.is_broadcast());
    ep.port() != 0
        && !ip.is_unspecified()
        && !ip.is_multicast()
        && !broadcast
        && (allow_loopback || !ip.is_loopback())
}

/// Adds the endpoints a host advertised to `probed` and returns those that are new, within the limits above.
fn add_discovered_endpoints(
    probed: &mut Vec<SocketAddr>,
    advertised: impl IntoIterator<Item = SocketAddr>,
    allow_loopback: bool,
) -> Vec<SocketAddr> {
    let mut added = Vec::new();
    for ep in advertised {
        if probed.len() >= MAX_PROBED_ENDPOINTS {
            break;
        }
        let mapped = to_v6_mapped(ep);
        if is_valid_discovered_endpoint(mapped, allow_loopback) && !probed.contains(&mapped) {
            probed.push(mapped);
            added.push(mapped);
        }
    }
    added
}

/// The host answered, but in another protocol version: host and client come from different builds.
#[derive(Debug)]
pub struct OtherBuild(pub u8, pub SocketAddr);

impl std::fmt::Display for OtherBuild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "The host runs a different StreamDeck build (protocol v{}, this Deck v{PROTOCOL_VERSION}). \
             Redeploy with scripts/deploy-to-steamdeck.sh and restart the host.",
            self.0
        )
    }
}

impl std::error::Error for OtherBuild {}

/// Two-stage Happy-Eyeballs endpoint racer with Live Endpoint Discovery:
/// 1. Sends instant UDP probes to all configured endpoints (LAN, IPv6, Tailscale) with NO sleep delay.
/// 2. When the host replies (even over Tailscale!), its `Pong` advertises fresh live Global IPv6,
///    Public IPv4 (UPnP), and LAN IPs — which are immediately probed too so ISP IP changes never break direct play!
/// 3. Selects the single lowest-RTT reachable path automatically.
pub fn race_endpoints(
    socket: &UdpSocket,
    candidates: &[SocketAddr],
) -> Result<(SocketAddr, Duration)> {
    race_endpoints_discovering(socket, candidates).map(|(peer, rtt, _)| (peer, rtt))
}

/// `race_endpoints`, also returning every endpoint the host advertised in its `Pong`s that passed validation, so a
/// paired PC's saved endpoints can follow its address changes.
pub fn race_endpoints_discovering(
    socket: &UdpSocket,
    candidates: &[SocketAddr],
) -> Result<(SocketAddr, Duration, Vec<SocketAddr>)> {
    race_endpoints_discovering_cancellable(socket, candidates, &AtomicBool::new(false))
}

const CANCEL_POLL: Duration = Duration::from_millis(25);

/// Bounds a pre-session read without leaving the stream socket on a slower timeout.
struct ProbeTimeout<'a> {
    socket: &'a UdpSocket,
    previous: Option<Duration>,
}

impl<'a> ProbeTimeout<'a> {
    fn new(socket: &'a UdpSocket) -> std::io::Result<Self> {
        let previous = socket.read_timeout()?;
        let timeout = previous.map_or(CANCEL_POLL, |t| t.min(CANCEL_POLL));
        socket.set_read_timeout(Some(timeout))?;
        Ok(Self { socket, previous })
    }
}

impl Drop for ProbeTimeout<'_> {
    fn drop(&mut self) {
        let _ = self.socket.set_read_timeout(self.previous);
    }
}

fn check_cancelled(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        bail!("Request cancelled");
    }
    Ok(())
}

pub fn race_endpoints_discovering_cancellable(
    socket: &UdpSocket,
    candidates: &[SocketAddr],
    cancel: &AtomicBool,
) -> Result<(SocketAddr, Duration, Vec<SocketAddr>)> {
    let (ranked, advertised) = race_endpoints_inner(socket, candidates, cancel, false)?;
    let (peer, rtt) = ranked[0];
    Ok((peer, rtt, advertised))
}

pub type RankedEndpoints = Vec<(SocketAddr, Duration)>;

/// Returns every responder within the discovery window in path-preference order.
pub fn race_endpoints_ranked_cancellable(
    socket: &UdpSocket,
    candidates: &[SocketAddr],
    cancel: &AtomicBool,
) -> Result<(RankedEndpoints, Vec<SocketAddr>)> {
    race_endpoints_inner(socket, candidates, cancel, true)
}

fn race_endpoints_inner(
    socket: &UdpSocket,
    candidates: &[SocketAddr],
    cancel: &AtomicBool,
    collect_all: bool,
) -> Result<(RankedEndpoints, Vec<SocketAddr>)> {
    check_cancelled(cancel)?;
    if candidates.is_empty() {
        bail!("No valid host endpoints provided");
    }
    let _timeout = ProbeTimeout::new(socket)?;

    let start = Instant::now();
    let mut probed: Vec<SocketAddr> = candidates.iter().map(|&c| to_v6_mapped(c)).collect();
    let allow_loopback = probed.iter().any(|c| c.ip().to_canonical().is_loopback());
    let mut advertised: Vec<SocketAddr> = Vec::new();

    let ping0 = encode_ping(0, start.elapsed().as_micros() as u64);
    for &c in &probed {
        let _ = socket.send_to(&ping0, c);
    }

    let mut responders = RankedEndpoints::new();
    let is_lan = |lbl: &str| matches!(lbl, "LAN" | "LAN-V6");
    let mut retries = [120, 260, 550].into_iter().map(Duration::from_millis).peekable();
    // Only a fast LAN answer shortens the cold-path discovery budget.
    let mut deadline = start + Duration::from_millis(1200);
    let mut buf = [0u8; 512];
    let mut other_build = None;

    while Instant::now() < deadline {
        check_cancelled(cancel)?;
        if retries.next_if(|&at| start.elapsed() >= at).is_some() {
            // A cold overlay can need multiple pings, and an initial LAN reply may include
            // address resolution time. Let both improve until the settling deadline.
            let ping = encode_ping(0, start.elapsed().as_micros() as u64);
            for &candidate in &probed {
                let _ = socket.send_to(&ping, candidate);
            }
        }

        let Ok((n, peer)) = socket.recv_from(&mut buf) else {
            continue;
        };
        if let Some(theirs) = foreign_protocol_version(&buf[..n]) {
            if other_build.is_none() && probed.contains(&to_v6_mapped(peer)) {
                log::warn!(
                    "{peer} answered in StreamDeck protocol v{theirs}; this client speaks v{PROTOCOL_VERSION}"
                );
                other_build = Some(OtherBuild(theirs, peer));
            }
            continue;
        }
        // Only answers from an address that was pinged, carrying a time that has already passed: a reply from
        // elsewhere, or one stamped in the future (an RTT of zero), would otherwise win the race outright.
        let elapsed_us = start.elapsed().as_micros() as u64;
        if let Ok((PacketType::Pong, 0, body)) = parse_header(&buf[..n])
            && probed.contains(&to_v6_mapped(peer))
            && let Ok((sent_us, extra_eps)) = decode_pong_endpoints(body)
            && sent_us <= elapsed_us
        {
            let rtt_us = elapsed_us - sent_us;
            let rtt = Duration::from_micros(rtt_us);
            let label = classify_path(peer);
            log::info!(
                "Probe reply from {peer} [{label}] in {:.2} ms (advertised {} live endpoints)",
                rtt.as_secs_f64() * 1000.0,
                extra_eps.len()
            );

            if let Some((_, previous)) = responders.iter_mut().find(|(addr, _)| *addr == peer) {
                *previous = (*previous).min(rtt);
            } else {
                responders.push((peer, rtt));
            }

            let newly_added = add_discovered_endpoints(&mut probed, extra_eps, allow_loopback);
            advertised.extend(newly_added.iter().copied());
            let reply_now = Instant::now();
            if !newly_added.is_empty() {
                let ping_disc = encode_ping(0, start.elapsed().as_micros() as u64);
                for ep in newly_added {
                    log::info!("Probing live-discovered host endpoint {ep}...");
                    let _ = socket.send_to(&ping_disc, ep);
                }
            }
            if is_lan(label) && rtt < Duration::from_millis(20)
                && (!collect_all || probed.iter().all(|candidate| {
                    responders.iter().any(|(peer, _)| to_v6_mapped(*peer) == *candidate)
                }))
            {
                deadline = deadline.min(reply_now + Duration::from_millis(60));
            }
        }
    }

    check_cancelled(cancel)?;
    if responders.is_empty() {
        if let Some(theirs) = other_build {
            return Err(theirs.into());
        }
        bail!("No host responded to UDP probes (is streamdeck-host running and port 47998 open?)");
    }

    let mut ranked = RankedEndpoints::with_capacity(responders.len());
    while !responders.is_empty() {
        let mut best = 0;
        for (idx, &(peer, rtt)) in responders.iter().enumerate().skip(1) {
            let (previous, previous_rtt) = responders[best];
            let label = classify_path(peer);
            let previous_label = classify_path(previous);
            let preference = |direct_label| Duration::from_millis(if is_lan(direct_label) { 15 } else { 6 });
            let better = match (is_overlay_path(label), is_overlay_path(previous_label)) {
                (false, true) => rtt <= previous_rtt + preference(label),
                (true, false) => rtt + preference(previous_label) < previous_rtt,
                _ => rtt < previous_rtt,
            };
            if better {
                best = idx;
            }
        }
        ranked.push(responders.remove(best));
    }
    Ok((ranked, advertised))
}

#[derive(Default)]
pub struct HandshakeFailures(Mutex<BTreeMap<SocketAddr, Instant>>);

impl HandshakeFailures {
    pub fn deprioritize(&self, ranked: &mut [(SocketAddr, Duration)]) {
        let mut failed = self.0.lock().unwrap();
        failed.retain(|_, at| at.elapsed() < Duration::from_secs(10));
        ranked.sort_by_key(|(peer, _)| failed.contains_key(&to_v6_mapped(*peer)));
    }
}

#[allow(clippy::too_many_arguments)]
pub fn handshake_ranked_cancellable(
    socket: &UdpSocket,
    ranked: &[(SocketAddr, Duration)],
    failures: &HandshakeFailures,
    psk: &str,
    width: u16,
    height: u16,
    fps: u16,
    codec: VideoCodec,
    max_bitrate_kbps: u32,
    cancel: &AtomicBool,
) -> Result<((SocketAddr, Duration), HandshakeResult)> {
    let attempts = if ranked.len() > 1 { 2 } else { 5 };
    let mut last_error = None;
    for &(peer, rtt) in ranked {
        let probe_rtt_us = Some(rtt.as_micros().min(u32::MAX as u128) as u32);
        match handshake_with_attempts(
            socket, peer, psk, width, height, fps, codec, max_bitrate_kbps, probe_rtt_us, cancel, attempts,
        ) {
            Ok(hs) => {
                failures.0.lock().unwrap().remove(&to_v6_mapped(peer));
                return Ok(((peer, rtt), hs));
            }
            Err(error) => {
                check_cancelled(cancel)?;
                log::warn!("Handshake attempt on {peer} failed: {error:#}");
                failures.0.lock().unwrap().insert(to_v6_mapped(peer), Instant::now());
                last_error = Some(error);
            }
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("No discovery responders to handshake with")))
}

pub struct HandshakeResult {
    pub welcome: WelcomePayload,
    pub client_nonce: [u8; 16],
}

#[allow(clippy::too_many_arguments, dead_code)]
pub fn handshake(
    socket: &UdpSocket,
    peer: SocketAddr,
    psk: &str,
    width: u16,
    height: u16,
    fps: u16,
    codec: VideoCodec,
    max_bitrate_kbps: u32,
) -> Result<HandshakeResult> {
    handshake_cancellable(
        socket, peer, psk, width, height, fps, codec, max_bitrate_kbps, None, &AtomicBool::new(false),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn handshake_cancellable(
    socket: &UdpSocket,
    peer: SocketAddr,
    psk: &str,
    width: u16,
    height: u16,
    fps: u16,
    codec: VideoCodec,
    max_bitrate_kbps: u32,
    probe_rtt_us: Option<u32>,
    cancel: &AtomicBool,
) -> Result<HandshakeResult> {
    handshake_with_attempts(
        socket, peer, psk, width, height, fps, codec, max_bitrate_kbps, probe_rtt_us, cancel, 5,
    )
}

#[allow(clippy::too_many_arguments)]
fn handshake_with_attempts(
    socket: &UdpSocket,
    peer: SocketAddr,
    psk: &str,
    width: u16,
    height: u16,
    fps: u16,
    codec: VideoCodec,
    max_bitrate_kbps: u32,
    probe_rtt_us: Option<u32>,
    cancel: &AtomicBool,
    attempts: usize,
) -> Result<HandshakeResult> {
    check_cancelled(cancel)?;
    let _timeout = ProbeTimeout::new(socket)?;
    let nonce: [u8; 16] = rand::random();
    let auth_tag = handshake_tag(psk, "HELLO", &nonce, b"");
    let hello = HelloPayload {
        width,
        height,
        fps,
        preferred_codec: codec,
        max_bitrate_kbps,
        nonce,
        auth_tag,
    };
    let pkt = encode_hello_ex(&hello, probe_rtt_us, HELLO_CAP_AUTH_CTRL);
    let target = to_v6_mapped(peer);

    let mut buf = [0u8; 512];
    let mut saw_bad_auth = false;
    for attempt in 0..attempts {
        check_cancelled(cancel)?;
        socket.send_to(&pkt, target)?;
        let deadline = Instant::now() + Duration::from_millis(750);
        while Instant::now() < deadline {
            check_cancelled(cancel)?;
            if let Ok((n, from)) = socket.recv_from(&mut buf)
                && to_v6_mapped(from) == target
                && let Ok((PacketType::Welcome, sid, body)) = parse_header(&buf[..n])
                && let Ok(welcome) = decode_welcome(sid, body)
            {
                let mut welcome_extra = [0u8; 20];
                welcome_extra[..4].copy_from_slice(&welcome.session_id.to_le_bytes());
                welcome_extra[4..20].copy_from_slice(&nonce);
                if !verify_handshake_tag(
                    psk,
                    "WELCOME",
                    &welcome.nonce,
                    &welcome_extra,
                    &welcome.auth_tag,
                ) {
                    saw_bad_auth = true;
                    log::warn!("Ignoring Welcome with invalid auth tag from {from}");
                    continue;
                }
                return Ok(HandshakeResult {
                    welcome,
                    client_nonce: nonce,
                });
            }
        }
        log::debug!("Handshake retry {}/{attempts}...", attempt + 1);
    }

    check_cancelled(cancel)?;
    if saw_bad_auth {
        bail!("Host failed PSK verification (wrong PSK or mismatched build?)");
    }
    bail!("Handshake timed out with {peer} (check PSK and firewall)")
}

/// What the decoder and presenter need to know about a delivered frame.
#[derive(Debug, Clone, Copy)]
pub struct FrameMeta {
    pub frame_id: u32,
    pub is_keyframe: bool,
    pub after_gap: bool,
    /// Host clock when the first shard left the host.
    pub send_time_us: u32,
}

/// Resend requests are worth sending while the path itself is short. The smoothed RTT is no guide: one Pong held
/// up by a stall drags it far past the cut-off for a while, and turning every loss in that time into a keyframe
/// makes the stall worse.
fn nacks_allowed(min_rtt_us: u32, link_silent: bool) -> bool {
    (min_rtt_us == u32::MAX || min_rtt_us <= 320_000) && !link_silent
}

/// How long a request sent now takes to reach the host: the path plus whatever is queued on the way up, which
/// is the RTT less the queue measured on the way down. Never less than the path, never more than 600 ms.
fn request_delay_us(rtt_us: u32, min_rtt_us: u32, downlink_queue_us: u32) -> u32 {
    let base_rtt = if min_rtt_us == u32::MAX { rtt_us } else { min_rtt_us };
    rtt_us.saturating_sub(downlink_queue_us).max(base_rtt).min(600_000)
}

/// Largest slab one frame may reserve. A slab is allocated whole from a frame's first shard header, which comes
/// off the network; the host's frames, keyframes included, stay far below this.
const MAX_INFLIGHT_SLAB_BYTES: usize = 4 * 1024 * 1024;
/// Largest total of the slabs of all frames being reassembled at once.
const MAX_TOTAL_INFLIGHT_SLAB_BYTES: usize = 24 * 1024 * 1024;
/// Furthest a frame id may run ahead of the last frame shown: over a minute of frames at 120 fps, while the
/// watchdog reconnects after 5 s without video.
const MAX_FRAME_ID_LEAP: u32 = 10_000;

/// Whether a new frame needing a `slab_len`-byte slab may start beside frames whose slabs take `inflight_bytes`.
fn slab_fits(slab_len: usize, inflight_bytes: usize) -> bool {
    slab_len <= MAX_INFLIGHT_SLAB_BYTES
        && inflight_bytes.saturating_add(slab_len) <= MAX_TOTAL_INFLIGHT_SLAB_BYTES
}

struct InFlightFrame {
    data_shards: usize,
    parity_shards: usize,
    frame_len: usize,
    is_keyframe: bool,
    first_send_time_us: u32,
    /// Every shard of the frame back to back, `shard_size` bytes each, written where it belongs as it arrives;
    /// once the data shards are complete their bytes are the frame itself.
    slab: Vec<u8>,
    /// Which shards of `slab` have arrived.
    present: Vec<bool>,
    shard_size: usize,
    /// How many of `present` are set; a frame needs at least `data_shards` before it can be ready.
    received_shards: usize,
    /// `packet_seq` of shard 0.
    base_seq: u32,
    /// Outstanding resend requests, per shard.
    asked: Vec<Option<Ask>>,
    /// Both on the `LinkClock`.
    first_seen: Duration,
    last_shard_at: Duration,
    last_shard_wall_at: Instant,
    silent_tail_requested: bool,
}

pub struct InputSender {
    socket: Arc<UdpSocket>,
    peer: Arc<Mutex<SocketAddr>>,
    session_id: u32,
    auth_key: String,
    client_nonce: [u8; 16],
    server_nonce: [u8; 16],
    cipher: InputCipher,
    seq: u32,
    stats: Arc<Mutex<TelemetryStats>>,
}

impl InputSender {
    pub fn new(
        socket: Arc<UdpSocket>,
        peer: Arc<Mutex<SocketAddr>>,
        session_id: u32,
        psk: &str,
        client_nonce: &[u8; 16],
        server_nonce: &[u8; 16],
        stats: Arc<Mutex<TelemetryStats>>,
    ) -> Self {
        Self {
            socket,
            peer,
            session_id,
            auth_key: psk.to_string(),
            client_nonce: *client_nonce,
            server_nonce: *server_nonce,
            cipher: InputCipher::new_with_nonces(
                psk,
                session_id,
                Some(client_nonce),
                Some(server_nonce),
            ),
            seq: 1,
            stats,
        }
    }

    fn current_peer(&self) -> SocketAddr {
        *self.peer.lock().unwrap()
    }

    pub fn send_input(&mut self, event: InputEvent, redundant_if_wifi: bool) {
        // Each sequence number is the nonce of its packet: once all are used, input stops rather than reuse one.
        if self.seq == 0 {
            return;
        }
        let mut plain = Vec::with_capacity(20);
        event.encode(&mut plain);
        if let Ok(ct) = self.cipher.seal(self.seq, self.session_id, &plain) {
            let pkt = encode_input_encrypted(self.session_id, self.seq, &ct);
            let dst = self.current_peer();
            let _ = self.socket.send_to(&pkt, dst);
            if redundant_if_wifi && self.should_repeat_on_wifi() {
                let _ = self.socket.send_to(&pkt, dst);
            }
            self.seq = self.seq.checked_add(1).unwrap_or_else(|| {
                log::error!("Input sequence numbers used up: no more input in this session, reconnect to go on");
                0
            });
        }
    }

    /// Whether the link looks like Wi-Fi (or is losing packets), so a packet that must arrive goes out twice.
    /// The stats lock is let go before the caller touches the socket.
    fn should_repeat_on_wifi(&self) -> bool {
        let st = self.stats.lock().unwrap();
        st.rtt_ms > 2.0 || st.loss_pct > 0.3
    }

    pub fn send_bitrate_cap_with_id(&self, max_kbps: u32, req_id: u32) {
        let pkt = encode_set_bitrate_cap_auth(
            self.session_id,
            max_kbps,
            req_id,
            &self.auth_key,
            &self.client_nonce,
            &self.server_nonce,
        );
        let _ = self.socket.send_to(&pkt, self.current_peer());
    }

    pub fn send_keyframe_req(&self) {
        let pkt = encode_keyframe_req_auth(
            self.session_id,
            0,
            &self.auth_key,
            &self.client_nonce,
            &self.server_nonce,
        );
        let _ = self.socket.send_to(&pkt, self.current_peer());
    }

    /// On Wi-Fi the goodbye goes out twice: if it is lost, the host holds the game's inputs until its timeout.
    pub fn send_disconnect(&self) {
        let pkt = encode_disconnect_auth(
            self.session_id,
            &self.auth_key,
            &self.client_nonce,
            &self.server_nonce,
        );
        let dst = self.current_peer();
        let _ = self.socket.send_to(&pkt, dst);
        if self.should_repeat_on_wifi() {
            let _ = self.socket.send_to(&pkt, dst);
        }
    }
}

pub fn shared_peer(peer: SocketAddr) -> Arc<Mutex<SocketAddr>> {
    Arc::new(Mutex::new(to_v6_mapped(peer)))
}

fn next_ping_ts(last_ping_ts: &mut u64, start: Instant) -> u64 {
    *last_ping_ts = (start.elapsed().as_micros() as u64).max(*last_ping_ts + 1);
    *last_ping_ts
}

fn confirms_active_pong(body: &[u8], attempt_ts: u64) -> bool {
    decode_pong_flags(body) & PONG_FLAG_ROUTE_ACTIVE != 0
        && decode_ping_pong(body).is_ok_and(|pong_ts| pong_ts >= attempt_ts)
}

struct PendingMigration {
    candidate: SocketAddr,
    label: &'static str,
    probe_rtt_us: u32,
    started_at: Instant,
    last_ping_at: Instant,
    attempt_ts: u64,
}

impl PendingMigration {
    const TIMEOUT: Duration = Duration::from_millis(1500);
    const RETRY_GAP: Duration = Duration::from_millis(100);

    fn confirms_media(ptype: PacketType, body: &[u8]) -> bool {
        match ptype {
            PacketType::VideoShard => valid_video_shard(body).is_some(),
            PacketType::AudioFrame => decode_audio_frame(body).is_ok(),
            PacketType::AudioFrameRedundant => decode_audio_frame_redundant(body).is_ok(),
            _ => false,
        }
    }
}

fn valid_video_shard(body: &[u8]) -> Option<(VideoShardHeader, &[u8])> {
    let (hdr, payload) = decode_video_shard(body).ok()?;
    let k = hdr.data_shards as usize;
    let p = hdr.parity_shards as usize;
    let frame_len = hdr.frame_len as usize;
    if k == 0 || k > 4096 || p > 2048 || hdr.shard_idx as usize >= k + p || frame_len == 0
        || frame_len > k * streamdeck_proto::MAX_SHARD_PAYLOAD
    {
        return None;
    }
    // Every shard of a frame is the same size, so its slab can be laid out from the first packet.
    (payload.len() == frame_len.div_ceil(k)).then_some((hdr, payload))
}

fn valid_disconnect(
    body: &[u8],
    session_id: u32,
    key: &str,
    nonces: Option<&([u8; 16], [u8; 16])>,
) -> bool {
    match (nonces, decode_disconnect_tag(body)) {
        (Some((client, server)), Ok(Some(tag))) => streamdeck_proto::crypto::verify_session_control_tag(
            key, "DISCONNECT", session_id, client, server, b"", &tag,
        ),
        (None, Ok(None)) => true,
        _ => false,
    }
}

/// High-priority UDP receive loop with:
/// - Instant Multi-Block MTU-Safe Reed-Solomon FEC recovery
/// - Sub-5ms Fast Selective NACK retransmission BEFORE frames expire
/// - Coordinated live path upgrade from an overlay to Direct IPv6 / LAN
/// - Hardware Force Feedback / Rumble delivery
/// - Video-only stall watchdog + strict reference-chain continuity guard
#[allow(clippy::too_many_arguments)]
#[cfg(test)]
pub fn run_recv_loop(
    socket: Arc<UdpSocket>,
    peer_shared: Arc<Mutex<SocketAddr>>,
    candidates: Vec<SocketAddr>,
    session_id: u32,
    auth_key: String,
    codec: VideoCodec,
    on_video_frame: impl Fn(Vec<u8>, FrameMeta) + Send + 'static,
    on_audio_frame: impl Fn(u32, u32, &[u8], Option<&[u8]>) + Send + 'static,
    on_rumble: impl Fn(u16, u16, u16) + Send + 'static,
    stats: Arc<Mutex<TelemetryStats>>,
    stop_flag: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    let path_label = classify_path(*peer_shared.lock().unwrap());
    run_recv_loop_with_path(
        socket, peer_shared, candidates, session_id, auth_key, None, codec, on_video_frame, on_audio_frame,
        on_rumble, stats, stop_flag, path_label,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn run_recv_loop_auth(
    socket: Arc<UdpSocket>,
    peer_shared: Arc<Mutex<SocketAddr>>,
    candidates: Vec<SocketAddr>,
    session_id: u32,
    auth_key: String,
    client_nonce: [u8; 16],
    server_nonce: [u8; 16],
    codec: VideoCodec,
    on_video_frame: impl Fn(Vec<u8>, FrameMeta) + Send + 'static,
    on_audio_frame: impl Fn(u32, u32, &[u8], Option<&[u8]>) + Send + 'static,
    on_rumble: impl Fn(u16, u16, u16) + Send + 'static,
    stats: Arc<Mutex<TelemetryStats>>,
    stop_flag: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    let path_label = classify_path(*peer_shared.lock().unwrap());
    run_recv_loop_with_path(
        socket,
        peer_shared,
        candidates,
        session_id,
        auth_key,
        Some((client_nonce, server_nonce)),
        codec,
        on_video_frame,
        on_audio_frame,
        on_rumble,
        stats,
        stop_flag,
        path_label,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_recv_loop_with_path(
    socket: Arc<UdpSocket>,
    peer_shared: Arc<Mutex<SocketAddr>>,
    candidates: Vec<SocketAddr>,
    session_id: u32,
    auth_key: String,
    session_nonces: Option<([u8; 16], [u8; 16])>,
    codec: VideoCodec,
    on_video_frame: impl Fn(Vec<u8>, FrameMeta) + Send + 'static,
    on_audio_frame: impl Fn(u32, u32, &[u8], Option<&[u8]>) + Send + 'static,
    on_rumble: impl Fn(u16, u16, u16) + Send + 'static,
    stats: Arc<Mutex<TelemetryStats>>,
    stop_flag: Arc<AtomicBool>,
    mut path_label: &'static str,
) -> std::thread::JoinHandle<()> {
    let kf_key = auth_key.clone();
    let make_keyframe_req = move |last_delivered_frame: u32| -> Vec<u8> {
        if let Some((cn, sn)) = session_nonces.as_ref() {
            encode_keyframe_req_auth(session_id, last_delivered_frame, &kf_key, cn, sn)
        } else {
            encode_keyframe_req(session_id, last_delivered_frame)
        }
    };
    let mut target = *peer_shared.lock().unwrap();
    let mut probe_pool: Vec<SocketAddr> = candidates.into_iter().map(to_v6_mapped).collect();
    let allow_loopback =
        std::iter::once(target).chain(probe_pool.iter().copied()).any(|c| c.ip().to_canonical().is_loopback());
    std::thread::Builder::new()
        .name("ds-net-rx".into())
        .spawn(move || {
            #[cfg(target_os = "linux")]
            unsafe {
                libc::prctl(libc::PR_SET_TIMERSLACK, 1, 0, 0, 0);
            }
            let mut fec = FecCodecCache::new();
            let mut loss_tracker = LossTracker::new();
            let mut owd_tracker = OwdQueueTracker::new(Instant::now());
            let mut inflight: BTreeMap<u32, InFlightFrame> = BTreeMap::new();
            let mut last_delivered_frame: u32 = 0;
            // Requests for frames of which nothing has arrived.
            let mut asked_frames: BTreeMap<u32, Ask> = BTreeMap::new();
            let mut last_delivery_at = Instant::now();
            let mut link = LinkClock::new(last_delivery_at);
            let mut last_pong_at = None;
            let mut last_delivery_link = Duration::ZERO;
            let mut waiting_for_keyframe = true;

            let start = Instant::now();
            let mut last_packet_at = Instant::now();
            let mut last_target_packet_at = Instant::now();
            let mut last_video_at = Instant::now();
            let mut last_ping_at: Option<Instant> = None;
            let mut last_upgrade_probe_at = Instant::now();
            let mut last_failover_probe_at: Option<Instant> = None;
            let mut failover_ts: Option<u64> = None;
            let mut failover_candidate = target;
            let mut next_backup = 0;
            let mut last_ping_ts = 0;
            let mut last_timer_tick: Option<Instant> = None;
            let mut last_fb_at = Instant::now();
            let mut last_fps_tick = Instant::now();

            // Host already forces an IDR on Welcome; wait a brief 220ms before sending a startup PLI
            // unless nothing arrives, avoiding double-keyframe startup bursts on Wi-Fi!
            let mut last_pli_at = Instant::now();

            // Never report a fake 5 ms RTT in Feedback before the first real Pong arrives: doing so poisons
            // AbrController::min_rtt_win for 20 seconds on every remote/Tailscale session.
            let mut rtt_us: u32 = 5_000;
            let mut latest_rtt_sample_us: u32 = 0;
            let mut elevated_rtt_since: Option<Instant> = None;
            let mut prev_target: Option<(SocketAddr, Instant)> = None;
            let mut pending_migration: Option<PendingMigration> = None;
            let mut ewma_jitter_us: f32 = 1_500.0;
            let mut prev_frame_send_us: Option<u32> = None;
            let mut prev_frame_recv_us: Option<u64> = None;
            let mut window_owd_q_sum: u64 = 0;
            let mut window_owd_q_samples: u64 = 0;
            let mut window_owd_q_min: Option<u32> = None;
            let mut ewma_queue_us: u32 = 0;
            let mut window_queue_max_us: u32 = 0;
            let mut window_bytes: u64 = 0;
            let mut has_seq = false;
            let mut highest_seq: u32 = 0;
            let mut newest_send_us: u32 = 0;
            // (highest_seq, newest_send_us) at the previous timer tick
            let mut arrived: (u32, u32) = (0, 0);
            let mut min_rtt_us: u32 = u32::MAX;
            let mut window_fec_recovered: u16 = 0;
            let mut latest_send_time_us: u32 = 0;

            let mut fps_frame_count: u32 = 0;
            let mut current_fps: f32 = 0.0;
            let mut ewma_bitrate_mbps: f32 = 0.0;
            let mut ewma_hud_loss_pct: f32 = 0.0;

            #[cfg(target_os = "linux")]
            let mut batch_rx = BatchReceiver::new();
            #[cfg(not(target_os = "linux"))]
            let mut buf = vec![0u8; 65536];

            while !stop_flag.load(Ordering::Relaxed) {
                let now = Instant::now();

                // Run periodic timers & NACK/expiry scans at ~500Hz (every 2ms) instead of 7,200x/sec!
                if last_timer_tick.is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_millis(2)) {
                    last_timer_tick = Some(now);

                    let rtt_ms = (rtt_us as f32) / 1000.0;
                    // Adaptive PLI cooldown prevents keyframe storms over congested Wi-Fi and high-RTT WAN.
                    let pli_cooldown =
                        Duration::from_millis(((rtt_ms * 2.5) + 140.0).clamp(180.0, 900.0) as u64);
                    let kf_active_window =
                        Duration::from_millis(((rtt_ms * 2.0) + 70.0).clamp(90.0, 550.0) as u64);
                    let link_now = link.at(now);
                    let link_silent = link.is_silent(now);
                    let has_active_kf = inflight
                        .values()
                        .any(|f| f.is_keyframe && link_now.saturating_sub(f.last_shard_at) < kf_active_window);

                    if now.saturating_duration_since(last_packet_at) > Duration::from_millis(4500) {
                        log::warn!("Stream silent for >4.5s; signalling reconnect");
                        stats.lock().unwrap().connected = false;
                        break;
                    }
                    // Video-specific watchdog + Bidirectional Zero-Drop Live Failover:
                    // - 4.5s/5.0s disconnect tolerance survives brief eero/mesh Wi-Fi node roams cleanly!
                    // - If the current target path goes silent >800ms, probe backup paths to hot-swap!
                    let all_silent = now.saturating_duration_since(last_packet_at);
                    let target_silent = now.saturating_duration_since(last_target_packet_at);
                    let video_silent = now.saturating_duration_since(last_video_at);
                    if video_silent > Duration::from_millis(5000) {
                        log::warn!("Video stream silent for >5.0s; signalling reconnect");
                        stats.lock().unwrap().connected = false;
                        break;
                    }
                    if let Some(pm) = &mut pending_migration {
                        if now.duration_since(pm.started_at) >= PendingMigration::TIMEOUT {
                            log::info!("Live path migration to {} timed out; keeping {target}", pm.candidate);
                            pending_migration = None;
                        } else if now.duration_since(pm.last_ping_at) >= PendingMigration::RETRY_GAP {
                            pm.attempt_ts = next_ping_ts(&mut last_ping_ts, start);
                            let ping = encode_ping_migrate(session_id, pm.attempt_ts, &auth_key);
                            let _ = socket.send_to(&ping, pm.candidate);
                            pm.last_ping_at = now;
                        }
                    }
                    if pending_migration.is_none()
                        && (failover_ts.is_some() || target_silent > Duration::from_millis(800))
                        && last_failover_probe_at
                            .is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_millis(400))
                    {
                        let mut backups = probe_pool.iter().copied().filter(|&peer| peer != target);
                        let count = backups.clone().count();
                        if count > 0 {
                            // A migration moves the host's route. Keep a single candidate per round
                            // so a later reply cannot confirm a second route for the same timestamp.
                            failover_candidate = backups.nth(next_backup % count).unwrap();
                            next_backup += 1;
                            let ts = next_ping_ts(&mut last_ping_ts, start);
                            let roam_ping = encode_ping_migrate(session_id, ts, &auth_key);
                            let _ = socket.send_to(&roam_ping, failover_candidate);
                            failover_ts = Some(ts);
                            last_failover_probe_at = Some(now);
                        }
                    }
                    // After this long some of it is probably lost. (With only the video missing the game or the GPU
                    // has stopped: nothing is lost, and the next frame can be shown as it is.)
                    if all_silent > Duration::from_millis(750)
                        && now.saturating_duration_since(last_pli_at) >= pli_cooldown.max(Duration::from_millis(320))
                    {
                        let pli = make_keyframe_req(last_delivered_frame);
                        let _ = socket.send_to(&pli, target);
                        if rtt_ms > 2.0 || ewma_hud_loss_pct > 0.3 {
                            let _ = socket.send_to(&pli, target);
                        }
                        last_pli_at = now;
                    }

                    // 60ms Ping cadence gives AbrController fresh RTT samples (paused on a dead target during
                    // asymmetric failover so the host's ClientPath::QUIET window can elapse promptly).
                    if target_silent <= Duration::from_millis(800) && failover_ts.is_none()
                        && last_ping_at.is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_millis(60))
                    {
                        let ping = encode_ping(session_id, next_ping_ts(&mut last_ping_ts, start));
                        let _ = socket.send_to(&ping, target);
                        last_ping_at = Some(now);
                    }

                    // An overlay can stay active while we probe for a better direct path.
                    if is_overlay_path(path_label) && pending_migration.is_none()
                        && now.saturating_duration_since(last_upgrade_probe_at) >= Duration::from_secs(8)
                    {
                        let probe = encode_ping(0, next_ping_ts(&mut last_ping_ts, start));
                        let _ = socket.send_to(&probe, target);
                        for &cand in &probe_pool {
                            if cand != target && !is_overlay_path(classify_path(cand)) {
                                let _ = socket.send_to(&probe, cand);
                            }
                        }
                        last_upgrade_probe_at = now;
                    }

                    // Only send repeat PLI while waiting for a keyframe if NO keyframe is actively arriving!
                    // During a silence it would be lost, and then hold up the one that could get through.
                    if waiting_for_keyframe
                        && !has_active_kf
                        && !link_silent
                        && now.saturating_duration_since(last_pli_at) >= pli_cooldown
                    {
                        let _ = socket.send_to(&make_keyframe_req(last_delivered_frame), target);
                        last_pli_at = now;
                    }

                    if now.saturating_duration_since(last_fps_tick) >= Duration::from_millis(500) {
                        let dt = now.saturating_duration_since(last_fps_tick).as_secs_f32().max(0.001);
                        current_fps = (fps_frame_count as f32) / dt;
                        fps_frame_count = 0;
                        last_fps_tick = now;
                    }

                    // Doubles as the host's acknowledgement clock, so it must be well under a frame queue's worth.
                    if now.saturating_duration_since(last_fb_at) >= Duration::from_millis(20) {
                        let dt_s = now.saturating_duration_since(last_fb_at).as_secs_f32().max(0.001);
                        let recv_kbps = ((window_bytes as f32 * 8.0) / dt_s / 1000.0) as u32;
                        let inst_mbps = (recv_kbps as f32) / 1000.0;
                        ewma_bitrate_mbps = if ewma_bitrate_mbps == 0.0 {
                            inst_mbps
                        } else {
                            0.85 * ewma_bitrate_mbps + 0.15 * inst_mbps
                        };
                        let loss_permille = loss_tracker.take_loss_permille();
                        let avg_owd_q_us = window_owd_q_sum
                            .checked_div(window_owd_q_samples)
                            .map_or(0, |v| v.min(i32::MAX as u64) as i32);

                        let fb = FeedbackPayload {
                            latest_packet_seq: highest_seq,
                            echo_send_time_us: latest_send_time_us,
                            rtt_us: latest_rtt_sample_us,
                            delay_delta_us: avg_owd_q_us,
                            recv_bitrate_kbps: recv_kbps,
                            loss_permille,
                            fec_recovered: window_fec_recovered,
                            client_fps_x10: (current_fps * 10.0) as u16,
                            queue_min_us: window_owd_q_min.take(),
                        };
                        if target_silent <= Duration::from_millis(800) {
                            let _ = socket.send_to(&encode_feedback(session_id, &fb), target);
                        }

                        let inst_loss_pct = (loss_permille as f32) / 10.0;
                        ewma_hud_loss_pct = if inst_loss_pct > ewma_hud_loss_pct {
                            0.7 * ewma_hud_loss_pct + 0.3 * inst_loss_pct
                        } else {
                            0.91 * ewma_hud_loss_pct + 0.09 * inst_loss_pct
                        };
                        {
                            let mut st = stats.lock().unwrap();
                            st.connected = true;
                            st.endpoint = target.to_string();
                            st.path_label = path_label.to_string();
                            st.codec = codec.name().to_string();
                            st.fps = current_fps;
                            st.bitrate_mbps = ewma_bitrate_mbps;
                            st.rtt_ms = (rtt_us as f32) / 1000.0;
                            st.jitter_ms = ewma_jitter_us / 1000.0;
                            st.loss_pct = ewma_hud_loss_pct;
                            st.silent_ms = all_silent.as_millis().min(u32::MAX as u128) as u32;
                            let queue_ms = std::mem::take(&mut window_queue_max_us) as f32 / 1000.0;
                            st.interval.worst_queue_ms = st.interval.worst_queue_ms.max(queue_ms);
                        }

                        window_bytes = 0;
                        window_owd_q_sum = 0;
                        window_owd_q_samples = 0;
                        window_fec_recovered = 0;
                        last_fb_at = now;
                    }

                    // While waiting for a keyframe only the newest one that is arriving, and what follows it, matters.
                    let arriving_key = inflight.iter().rev().find(|(_, f)| f.is_keyframe).map(|(&id, _)| id);
                    if waiting_for_keyframe {
                        inflight.retain(|&id, _| arriving_key.is_some_and(|key| id >= key));
                    }
                    let next_frame = match arriving_key {
                        Some(key) if waiting_for_keyframe => key,
                        _ => last_delivered_frame.wrapping_add(1),
                    };
                    asked_frames.retain(|&id, _| id >= next_frame);

                    let queue_ms = ewma_queue_us as f32 / 1000.0;
                    let resend_slack_us = (ewma_jitter_us * 1.5).clamp(4_000.0, 30_000.0) as u32;
                    let seen = Evidence {
                        now,
                        highest_seq: arrived.0,
                        newest_send_us: arrived.1,
                        request_lands_us: owd_tracker
                            .host_clock_us(now)
                            .wrapping_add(request_delay_us(rtt_us, min_rtt_us, ewma_queue_us)),
                        patience: Duration::from_millis((rtt_ms * 2.0 + queue_ms + 40.0) as u64),
                        resend_slack_us,
                    };
                    arrived = (highest_seq, newest_send_us);
                    let mut requests: Vec<(u32, Vec<u16>)> = Vec::new();
                    let regular_nacks = nacks_allowed(min_rtt_us, link_silent);
                    if regular_nacks {
                        // Frames that vanished completely, e.g. a small one hit by a burst.
                        let newest = inflight
                            .iter()
                            .rev()
                            .find(|(_, f)| seen.highest_seq.wrapping_sub(f.base_seq) as i32 >= 0)
                            .map_or(next_frame, |(&id, _)| id);
                        if last_delivered_frame != 0 || waiting_for_keyframe {
                            for id in (next_frame..newest).filter(|id| !inflight.contains_key(id)).take(3) {
                                if asked_frames.get(&id).is_none_or(|ask| seen.is_overdue(ask)) {
                                    asked_frames.insert(id, seen.ask());
                                    requests.push((id, (0..nack_limit() as u16).collect()));
                                }
                            }
                        }
                    }
                    if nacks_allowed(min_rtt_us, false) {
                        let oldest = inflight.keys().next().copied();
                        let tail_wait = Duration::from_millis((rtt_ms * 0.15 + 22.0).clamp(22.0, 75.0) as u64);
                        let scan_limit = if regular_nacks { usize::MAX } else { 1 };
                        for (&id, f) in inflight.iter_mut().take(scan_limit) {
                            // The copies just asked for as a whole frame are on their way.
                            if asked_frames.get(&id).is_some_and(|ask| !seen.is_overdue(ask)) {
                                continue;
                            }
                            let tail_stale = Some(id) == oldest
                                && link.tail_stale(now, f.last_shard_wall_at, tail_wait, last_pong_at);
                            if !regular_nacks && (!tail_stale || f.silent_tail_requested) {
                                continue;
                            }
                            let wanted = shards_to_request_with_tail(
                                &seen,
                                f.data_shards,
                                f.parity_shards,
                                f.base_seq,
                                &f.present,
                                &mut f.asked,
                                tail_stale,
                            );
                            if !wanted.is_empty() {
                                f.silent_tail_requested |= link_silent;
                                requests.push((id, wanted));
                            }
                        }
                    }
                    if !requests.is_empty() {
                        stats.lock().unwrap().nack_sent_total += requests.len() as u64;
                        for (id, wanted) in requests {
                            let _ = socket.send_to(&encode_nack(session_id, id, &wanted), target);
                        }
                    }

                    // How long one incomplete frame may hold up the stream. A keyframe costs a round trip plus
                    // its own transfer, so waiting for retransmissions is worth about that much; and since
                    // those queue behind everything already in flight, a backed-up link needs more patience.
                    let blocked_by_key = waiting_for_keyframe;
                    let limit_ms = if blocked_by_key {
                        (rtt_ms * 3.0 + queue_ms * 1.5 + 100.0).clamp(130.0, 1100.0)
                    } else {
                        (rtt_ms * 2.5 + queue_ms + 40.0).clamp(55.0, 750.0)
                    };
                    let blocked_for = inflight
                        .values()
                        .next()
                        .map(|f| link_now.saturating_sub(f.first_seen.max(last_delivery_link)));
                    if !link_silent && blocked_for.is_some_and(|t| t > Duration::from_millis(limit_ms as u64)) {
                        let have = inflight
                            .get(&next_frame)
                            .map_or((0, 0), |f| (f.received_shards, f.data_shards));
                        log::debug!(
                            "Gave up on frame {next_frame} (key={blocked_by_key}): {} of {} shards after {limit_ms:.0} ms, rtt {rtt_ms:.1} ms, {} frames behind it",
                            have.0,
                            have.1,
                            inflight.len()
                        );
                        stats.lock().unwrap().frames_dropped += 1;
                        waiting_for_keyframe = true;
                        // Any other keyframe already arriving takes over; everything else is undecodable now.
                        inflight.remove(&next_frame);
                        let key = inflight.iter().rev().find(|(_, f)| f.is_keyframe).map(|(&id, _)| id);
                        inflight.retain(|&id, _| key.is_some_and(|key| id >= key));
                        if key.is_none() && now.saturating_duration_since(last_pli_at) >= pli_cooldown {
                            let pli = make_keyframe_req(last_delivered_frame);
                            let _ = socket.send_to(&pli, target);
                            if rtt_ms > 2.0 || ewma_hud_loss_pct > 0.3 {
                                let _ = socket.send_to(&pli, target);
                            }
                            last_pli_at = now;
                        }
                    }
                }

                // Drain up to 32 UDP datagrams in ONE Linux `recvmmsg` syscall!
                #[cfg(target_os = "linux")]
                let count = batch_rx.recv_batch(&socket);
                #[cfg(not(target_os = "linux"))]
                let single_pkt = socket.recv_from(&mut buf).ok();
                #[cfg(not(target_os = "linux"))]
                let count = usize::from(single_pkt.is_some());

                for pkt_idx in 0..count {
                    #[cfg(target_os = "linux")]
                    let Some((pkt_bytes, from)) = batch_rx.packet(pkt_idx) else {
                        continue;
                    };
                    #[cfg(not(target_os = "linux"))]
                    let (pkt_bytes, from) = {
                        let _ = pkt_idx;
                        let (n, f) = single_pkt.unwrap();
                        (&buf[..n], f)
                    };
                    let n = pkt_bytes.len();
                    let (ptype, pkt_sid, body) = match parse_header(pkt_bytes) {
                        Ok(h) => h,
                        Err(_) => continue,
                    };

                    let rx_now = Instant::now();
                    let from_mapped = to_v6_mapped(from);
                    if pkt_sid == 0 && ptype == PacketType::Pong {
                        // Discovery may add candidates. Only a confirmed session packet can move the stream.
                        if is_overlay_path(path_label)
                            && (from_mapped == target || probe_pool.contains(&from_mapped))
                            && let Ok((sent_us, extra_eps)) = decode_pong_endpoints(body)
                        {
                            for m in add_discovered_endpoints(&mut probe_pool, extra_eps, allow_loopback) {
                                if !is_overlay_path(classify_path(m)) {
                                    let ping = encode_ping(0, next_ping_ts(&mut last_ping_ts, start));
                                    let _ = socket.send_to(&ping, m);
                                }
                            }
                            let new_label = classify_path(from_mapped);
                            let elapsed_us = rx_now.duration_since(start).as_micros() as u64;
                            if pending_migration.is_none() && failover_ts.is_none() && !is_overlay_path(new_label)
                                && from_mapped != target && sent_us <= elapsed_us
                            {
                                let probe_rtt_us = (elapsed_us - sent_us).min(u32::MAX as u64) as u32;
                                if probe_rtt_us < rtt_us.saturating_add(3_000)
                                    || matches!(new_label, "LAN" | "LAN-V6")
                                {
                                    let attempt_ts = next_ping_ts(&mut last_ping_ts, start);
                                    let ping = encode_ping_migrate(session_id, attempt_ts, &auth_key);
                                    let _ = socket.send_to(&ping, from_mapped);
                                    pending_migration = Some(PendingMigration {
                                        candidate: from_mapped,
                                        label: new_label,
                                        probe_rtt_us,
                                        started_at: rx_now,
                                        last_ping_at: rx_now,
                                        attempt_ts,
                                    });
                                }
                            }
                        }
                        continue;
                    }

                    if pkt_sid != session_id {
                        continue;
                    }
                    // Reject invalid control packets before they can refresh any liveness timers.
                    if ptype == PacketType::Disconnect {
                        if from_mapped == target && valid_disconnect(body, session_id, &auth_key, session_nonces.as_ref()) {
                            let mut st = stats.lock().unwrap();
                            st.host_disconnected = true;
                            st.connected = false;
                            return;
                        }
                        continue;
                    }
                    let previous_target = target;
                    let mut migrated = false;
                    if pending_migration.as_ref().is_some_and(|pm| from_mapped == pm.candidate) {
                        let pm = pending_migration.as_ref().unwrap();
                        if rx_now.duration_since(pm.started_at) >= PendingMigration::TIMEOUT
                            || !(PendingMigration::confirms_media(ptype, body)
                                || (ptype == PacketType::Pong && confirms_active_pong(body, pm.attempt_ts)))
                        {
                            continue;
                        }
                        let pm = pending_migration.take().unwrap();
                        log::info!(
                            "Live path upgraded: {target} [{path_label}] -> {} [{}] ({:.2} ms)",
                            pm.candidate, pm.label, pm.probe_rtt_us as f64 / 1000.0
                        );
                        prev_target = Some((target, rx_now));
                        target = pm.candidate;
                        path_label = pm.label;
                        owd_tracker = OwdQueueTracker::new(rx_now);
                        window_owd_q_sum = 0;
                        window_owd_q_samples = 0;
                        window_owd_q_min = None;
                        ewma_queue_us = 0;
                        min_rtt_us = pm.probe_rtt_us;
                        rtt_us = pm.probe_rtt_us;
                        latest_rtt_sample_us = pm.probe_rtt_us;
                        elevated_rtt_since = None;
                        *peer_shared.lock().unwrap() = target;
                        migrated = true;
                    }
                    let from_draining_prev = prev_target.is_some_and(|(old, since)| {
                        from_mapped == old && rx_now.duration_since(since) < Duration::from_millis(700)
                    });
                    if from_mapped == target {
                        last_target_packet_at = rx_now;
                    } else if pending_migration.is_none() && !from_draining_prev
                        && probe_pool.contains(&from_mapped)
                        && match failover_ts {
                            Some(ts) => from_mapped == failover_candidate
                                && ptype == PacketType::Pong && confirms_active_pong(body, ts),
                            None => rx_now.duration_since(last_target_packet_at) > Duration::from_millis(650)
                                && PendingMigration::confirms_media(ptype, body),
                        }
                    {
                        // A silent path can also fail over to any known backup, including either overlay.
                        let new_label = classify_path(from_mapped);
                        log::info!(
                            "Bidirectional live failover: {target} [{path_label}] -> {from_mapped} [{new_label}]"
                        );
                        prev_target = None;
                        target = from_mapped;
                        path_label = new_label;
                        last_target_packet_at = rx_now;
                        owd_tracker = OwdQueueTracker::new(rx_now);
                        window_owd_q_sum = 0;
                        window_owd_q_samples = 0;
                        window_owd_q_min = None;
                        ewma_queue_us = 0;
                        min_rtt_us = u32::MAX;
                        rtt_us = 5_000;
                        latest_rtt_sample_us = 0;
                        elevated_rtt_since = None;
                        *peer_shared.lock().unwrap() = target;
                        let _ = socket.send_to(&make_keyframe_req(last_delivered_frame), target);
                    }
                    if target != previous_target {
                        last_pong_at = None;
                        failover_ts = None;
                        last_failover_probe_at = None;
                        next_backup = 0;
                        // Both live upgrades and silent-path failovers start a fresh feedback window.
                        loss_tracker = LossTracker::new();
                        last_fb_at = rx_now;
                        window_bytes = 0;
                        window_fec_recovered = 0;
                        window_queue_max_us = 0;
                        ewma_hud_loss_pct = 0.0;
                        ewma_bitrate_mbps = 0.0;
                        ewma_jitter_us = 1_500.0;
                        prev_frame_send_us = None;
                        prev_frame_recv_us = None;
                    }
                    // The session id travels in the clear: anything not from the host's address (or one of its
                    // own that the stream failed over to, or the previous address draining during a live swap)
                    // is somebody else's, and must neither keep the watchdogs quiet nor reach the decoders.
                    if from_mapped != target && !from_draining_prev {
                        continue;
                    }
                    last_packet_at = rx_now;
                    link.heard(rx_now);

                    match ptype {
                        PacketType::Pong if !from_draining_prev => {
                            if body.len() == 11 {
                                let fps_x10 = u16::from_le_bytes([body[8], body[9]]);
                                stats.lock().unwrap().game_fps = (fps_x10 > 0)
                                    .then(|| (fps_x10.saturating_add(5) / 10).min(u8::MAX as u16) as u8);
                            } else {
                                stats.lock().unwrap().game_fps = decode_pong_game_fps(body);
                            }
                            if !migrated && let Ok(sent_us) = decode_ping_pong(body) {
                                last_pong_at = Some(rx_now);
                                let sample = (start.elapsed().as_micros() as u64)
                                    .saturating_sub(sent_us)
                                    .min(u32::MAX as u64) as u32;
                                latest_rtt_sample_us = sample;
                                if min_rtt_us == u32::MAX {
                                    min_rtt_us = sample;
                                    rtt_us = sample;
                                    elevated_rtt_since = None;
                                } else {
                                    // Follow sustained route shifts (e.g. Tailscale P2P -> DERP lasting >= 2 s)
                                    // instead of trapping OwdQueueTracker in 20 s of fake standing queue, while
                                    // ignoring brief Wi-Fi/bufferbloat RTT spikes so NACKs stay enabled.
                                    if sample > min_rtt_us.saturating_add(25_000) {
                                        let since = *elevated_rtt_since.get_or_insert(rx_now);
                                        if rx_now.saturating_duration_since(since) >= Duration::from_secs(2) {
                                            min_rtt_us = sample;
                                            owd_tracker = OwdQueueTracker::new(rx_now);
                                            elevated_rtt_since = None;
                                        }
                                    } else {
                                        elevated_rtt_since = None;
                                        // Creeps up ~1 ms/s so that it follows gradual drift.
                                        min_rtt_us = min_rtt_us.saturating_add(60).min(sample);
                                    }
                                    rtt_us = ((rtt_us as u64 * 3 + sample as u64) / 4) as u32;
                                }
                            }
                        }

                        PacketType::BitrateCapAck => {
                            if let Ok(ack) = decode_bitrate_cap_ack(body) {
                                stats.lock().unwrap().bitrate_cap_ack = Some(ack);
                            }
                        }

                        PacketType::Rumble => {
                            if let Ok((low, high, dur)) = decode_rumble(body) {
                                on_rumble(low, high, dur);
                            }
                        }

                        PacketType::AudioFrame => {
                            if let Ok((seq, sent_us, opus)) = decode_audio_frame(body) {
                                on_audio_frame(seq, sent_us, opus, None);
                            }
                        }

                        PacketType::AudioFrameRedundant => {
                            if let Ok((seq, sent_us, cur, prev)) = decode_audio_frame_redundant(body) {
                                on_audio_frame(seq, sent_us, cur, prev);
                            }
                        }

                        PacketType::VideoShard => {
                            let pkt_now = Instant::now();
                            let Some((hdr, payload)) = valid_video_shard(body) else { continue };
                            let k = hdr.data_shards as usize;
                            let p = hdr.parity_shards as usize;
                            let idx = hdr.shard_idx as usize;
                            let frame_len = hdr.frame_len as usize;
                            let shard_size = payload.len();
                            // The host numbers frames one by one, so a leap this far ahead is no frame of this
                            // stream; taking it would leave every real frame behind it "already delivered".
                            if last_delivered_frame > 0
                                && hdr.frame_id.saturating_sub(last_delivered_frame) > MAX_FRAME_ID_LEAP
                            {
                                continue;
                            }
                            last_video_at = pkt_now;
                            if !from_draining_prev {
                                window_bytes += n as u64;
                                loss_tracker.record(hdr.packet_seq);
                            }
                            let is_fresh_seq = !has_seq
                                || (hdr.packet_seq.wrapping_sub(highest_seq) as i32) > 0;
                            if is_fresh_seq {
                                has_seq = true;
                                highest_seq = hdr.packet_seq;
                                newest_send_us = hdr.send_time_us;
                                latest_send_time_us = hdr.send_time_us;
                                if !from_draining_prev {
                                    // The new path's queue estimate uses fresh packets from that path.
                                    // NACK retransmits carry older timestamps and do not enter this branch.
                                    let q_us = owd_tracker.observe(hdr.send_time_us, pkt_now);
                                    window_owd_q_sum += q_us as u64;
                                    window_owd_q_samples += 1;
                                    ewma_queue_us = if ewma_queue_us == 0 {
                                        q_us
                                    } else {
                                        ((ewma_queue_us as u64 * 3 + q_us as u64) / 4) as u32
                                    };
                                    window_queue_max_us = window_queue_max_us.max(q_us);
                                    window_owd_q_min = Some(window_owd_q_min.map_or(q_us, |m| m.min(q_us)));
                                }
                            }

                            if hdr.frame_id <= last_delivered_frame {
                                continue;
                            }

                            let is_key = (hdr.flags & VIDEO_FLAG_KEYFRAME) != 0;
                            // Frames behind a keyframe that is still arriving will be needed right after it.
                            if waiting_for_keyframe
                                && !is_key
                                && !inflight.iter().any(|(&id, f)| f.is_keyframe && id < hdr.frame_id)
                            {
                                continue;
                            }

                            let Some(slab_len) = (k + p).checked_mul(shard_size) else {
                                continue;
                            };
                            if !inflight.contains_key(&hdr.frame_id)
                                && (inflight.len() >= 128
                                    || !slab_fits(slab_len, inflight.values().map(|f| f.slab.len()).sum()))
                            {
                                continue;
                            }

                            let entry =
                                inflight.entry(hdr.frame_id).or_insert_with(|| {
                                    let mut asked = vec![None; k + p];
                                    // Mark only the prefix requested by a whole-frame NACK. The remaining
                                    // shards can be requested immediately, without waiting an extra RTT.
                                    if let Some(whole_ask) = asked_frames.remove(&hdr.frame_id) {
                                        for slot in asked.iter_mut().take(nack_limit().min(k + p)) {
                                            *slot = Some(whole_ask);
                                        }
                                    }
                                    InFlightFrame {
                                        data_shards: k,
                                        parity_shards: p,
                                        frame_len,
                                        is_keyframe: is_key,
                                        first_send_time_us: hdr.send_time_us,
                                        slab: vec![0u8; slab_len],
                                        present: vec![false; k + p],
                                        shard_size,
                                        received_shards: 0,
                                        base_seq: hdr.packet_seq.wrapping_sub(hdr.shard_idx as u32),
                                        asked,
                                        first_seen: link.at(pkt_now),
                                        last_shard_at: link.at(pkt_now),
                                        last_shard_wall_at: pkt_now,
                                        silent_tail_requested: false,
                                    }
                                });

                            // Reject inconsistent headers for an existing in-flight frame.
                            if entry.data_shards != k
                                || entry.parity_shards != p
                                || entry.frame_len != frame_len
                                || entry.is_keyframe != is_key
                            {
                                continue;
                            }

                            entry.last_shard_at = link.at(pkt_now);
                            entry.last_shard_wall_at = pkt_now;
                            entry.silent_tail_requested = false;
                            if let Some(seen @ false) = entry.present.get_mut(idx)
                                && let Some(dst) = entry
                                    .slab
                                    .get_mut(idx * entry.shard_size..(idx + 1) * entry.shard_size)
                            {
                                dst.copy_from_slice(payload);
                                *seen = true;
                                entry.received_shards += 1;
                            }
                            // Nothing new can be deliverable unless this frame now has enough shards: a complete
                            // frame that is held back waits for an earlier one, which completes on its own shards.
                            let may_deliver = entry.received_shards >= entry.data_shards;

                            // Deliver ready frames in strict contiguous frame_id order:
                            // CRITICAL FOR WI-FI: if Frame N+1 completes before Frame N arrives (due to
                            // a 5-15ms Wi-Fi retry/reordering), HOLD Frame N+1 in `inflight` until either
                            // Frame N arrives OR Frame N+1 ages out past `p_expiry_ms` — NEVER immediately
                            // declare a gap and fire a PLI keyframe bomb on a 2ms-reordered P-frame!
                            while may_deliver && let Some((&first_fid, first_f)) = inflight.iter().next() {
                                let ready_keyframe = inflight
                                    .iter()
                                    .rev()
                                    .find(|(_, f)| {
                                        f.is_keyframe
                                            && f.received_shards >= f.data_shards
                                            && is_frame_ready_mask(
                                                f.data_shards,
                                                f.parity_shards,
                                                &f.present,
                                            )
                                    })
                                    .map(|(&id, _)| id);

                                let contiguous = waiting_for_keyframe
                                    || last_delivered_frame == 0
                                    || first_fid == last_delivered_frame.wrapping_add(1);
                                let ready = contiguous
                                    && first_f.received_shards >= first_f.data_shards
                                    && is_frame_ready_mask(
                                        first_f.data_shards,
                                        first_f.parity_shards,
                                        &first_f.present,
                                    );

                                let deliver_id = if let Some(kf_id) = ready_keyframe {
                                    kf_id
                                } else if ready {
                                    first_fid
                                } else {
                                    break;
                                };

                                let mut f = inflight.remove(&deliver_id).unwrap();
                                let stale: Vec<u32> = inflight
                                    .keys()
                                    .copied()
                                    .filter(|&id| id < deliver_id)
                                    .collect();
                                let dropped_stale = !stale.is_empty();
                                for id in stale {
                                    inflight.remove(&id);
                                    stats.lock().unwrap().frames_dropped += 1;
                                }

                                let recv_us = start.elapsed().as_micros() as u64;
                                if let (Some(ps), Some(pr)) =
                                    (prev_frame_send_us, prev_frame_recv_us)
                                {
                                    let ds = i64::from(f.first_send_time_us.wrapping_sub(ps) as i32);
                                    let dr = recv_us.saturating_sub(pr) as i64;
                                    if (1..150_000).contains(&ds) && (0..250_000).contains(&dr) {
                                        let delta = dr - ds;
                                        ewma_jitter_us =
                                            0.88 * ewma_jitter_us + 0.12 * (delta.abs() as f32);
                                    }
                                }
                                prev_frame_send_us = Some(f.first_send_time_us);
                                prev_frame_recv_us = Some(recv_us);

                                match fec.decode_slab(
                                    f.data_shards,
                                    f.parity_shards,
                                    f.frame_len,
                                    std::mem::take(&mut f.slab),
                                    &mut f.present,
                                ) {
                                    Ok((frame_bytes, was_recovered)) => {
                                        if was_recovered {
                                            window_fec_recovered =
                                                window_fec_recovered.saturating_add(1);
                                            stats.lock().unwrap().fec_recovered_total += 1;
                                        }
                                        let has_frame_gap = last_delivered_frame != 0
                                            && deliver_id != last_delivered_frame.wrapping_add(1);
                                        let was_waiting = waiting_for_keyframe;
                                        if (dropped_stale || has_frame_gap) && !f.is_keyframe {
                                            waiting_for_keyframe = true;
                                            inflight.retain(|_, fr| fr.is_keyframe);
                                            let rtt_ms = (rtt_us as f32) / 1000.0;
                                            let pli_cd = Duration::from_millis(
                                                ((rtt_ms * 2.5) + 140.0).clamp(180.0, 500.0) as u64,
                                            );
                                            let kf_in_flight = inflight.values().any(|fr| fr.is_keyframe);
                                            if !kf_in_flight
                                                && Instant::now().saturating_duration_since(last_pli_at) >= pli_cd
                                            {
                                                let _ = socket.send_to(
                                                    &encode_keyframe_req(
                                                        session_id,
                                                        last_delivered_frame,
                                                    ),
                                                    target,
                                                );
                                                last_pli_at = Instant::now();
                                            }
                                        }
                                        if f.is_keyframe {
                                            waiting_for_keyframe = false;
                                        }
                                        if !waiting_for_keyframe {
                                            last_delivered_frame = deliver_id;
                                            let gap_ms = last_delivery_at.elapsed().as_secs_f32() * 1000.0;
                                            last_delivery_at = Instant::now();
                                            last_delivery_link = link.at(last_delivery_at);
                                            fps_frame_count += 1;
                                            {
                                                let mut st = stats.lock().unwrap();
                                                if st.frames_received > 0 {
                                                    st.interval.longest_gap_ms = st.interval.longest_gap_ms.max(gap_ms);
                                                    st.interval.gaps_over_50ms += u32::from(gap_ms > 50.0);
                                                }
                                                st.frames_received += 1;
                                                st.record_encoded(last_delivery_at);
                                            }
                                            on_video_frame(
                                                frame_bytes,
                                                FrameMeta {
                                                    frame_id: deliver_id,
                                                    is_keyframe: f.is_keyframe,
                                                    after_gap: was_waiting || has_frame_gap || dropped_stale,
                                                    send_time_us: f.first_send_time_us,
                                                },
                                            );
                                        }
                                    }
                                    Err(e) => {
                                        log::warn!("FEC decode failed for frame {deliver_id}: {e}");
                                        stats.lock().unwrap().frames_dropped += 1;
                                        waiting_for_keyframe = true;
                                        let key = inflight
                                            .iter()
                                            .rev()
                                            .find(|(_, fr)| fr.is_keyframe)
                                            .map(|(&id, _)| id);
                                        inflight.retain(|&id, _| key.is_some_and(|k_id| id >= k_id));
                                        let rtt_ms = (rtt_us as f32) / 1000.0;
                                        let pli_cd = Duration::from_millis(
                                            ((rtt_ms * 2.5) + 140.0).clamp(180.0, 500.0) as u64,
                                        );
                                        if key.is_none()
                                            && Instant::now().saturating_duration_since(last_pli_at) >= pli_cd
                                        {
                                            let _ = socket.send_to(
                                                &encode_keyframe_req(
                                                    session_id,
                                                    last_delivered_frame,
                                                ),
                                                target,
                                            );
                                            last_pli_at = Instant::now();
                                        }
                                    }
                                }
                            }
                        }

                        _ => {}
                    }
                }
            }
        })
        .expect("spawn ds-net-rx")
}

pub fn default_port() -> u16 {
    DEFAULT_PORT
}

/// Fetches Desktop + all installed Steam games (sorted by Last Played) from the host over UDP.
pub fn fetch_app_list(
    socket: &UdpSocket,
    peer: SocketAddr,
    psk: &str,
) -> Result<LauncherAppList> {
    fetch_app_list_cancellable(socket, peer, psk, &AtomicBool::new(false))
}

pub fn fetch_app_list_cancellable(
    socket: &UdpSocket,
    peer: SocketAddr,
    psk: &str,
    cancel: &AtomicBool,
) -> Result<LauncherAppList> {
    check_cancelled(cancel)?;
    let _timeout = ProbeTimeout::new(socket)?;
    let target = to_v6_mapped(peer);
    let mut buf = [0u8; 2048];

    for attempt in 0..4 {
        check_cancelled(cancel)?;
        let nonce: [u8; 16] = rand::random();
        let tag = handshake_tag(psk, "APPLIST", &nonce, b"");
        let req = encode_app_list_req(&nonce, &tag);
        socket.send_to(&req, target)?;

        let mut chunks: Vec<Option<Vec<u8>>> = Vec::new();
        let mut total_expected: Option<usize> = None;
        let deadline = Instant::now() + Duration::from_millis(650);

        while Instant::now() < deadline {
            check_cancelled(cancel)?;
            if let Ok((n, from)) = socket.recv_from(&mut buf)
                && to_v6_mapped(from) == target
                && let Ok((PacketType::AppListChunk, _, body)) = parse_header(&buf[..n])
                && let Ok((rx_nonce, idx, total, data)) = decode_app_list_chunk(body)
                && rx_nonce == nonce
            {
                let total = total as usize;
                let idx = idx as usize;
                if total == 0 || idx >= total || total > 256 {
                    continue;
                }
                if total_expected.is_none() {
                    total_expected = Some(total);
                    chunks = vec![None; total];
                }
                if chunks.len() == total && chunks[idx].is_none() {
                    chunks[idx] = Some(data.to_vec());
                }
                if !chunks.is_empty() && chunks.iter().all(|c| c.is_some()) {
                    let mut combined = Vec::new();
                    for c in chunks.into_iter().flatten() {
                        combined.extend_from_slice(&c);
                    }
                    match LauncherAppList::decode(&combined) {
                        Ok(list) => {
                            check_cancelled(cancel)?;
                            return Ok(list);
                        }
                        Err(e) => {
                            log::warn!("AppList decode error (retrying): {e}");
                            break;
                        }
                    }
                }
            }
        }
        log::debug!("AppListReq retry {}/4...", attempt + 1);
    }

    check_cancelled(cancel)?;
    bail!("Timed out fetching Steam game list from {peer}")
}

#[derive(Debug)]
pub enum LaunchError {
    Rejected(String),
    TimedOut(String),
    Cancelled,
    Transport(anyhow::Error),
}

impl std::fmt::Display for LaunchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rejected(msg) | Self::TimedOut(msg) => f.write_str(msg),
            Self::Cancelled => f.write_str("Launch cancelled"),
            Self::Transport(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for LaunchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Transport(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

/// Asks the host to launch (or resume) a Steam game (`app_id > 0`) or prepare Desktop (`app_id == 0`).
#[allow(dead_code)]
pub fn launch_remote_app(
    socket: &UdpSocket,
    peer: SocketAddr,
    psk: &str,
    app_id: u32,
) -> Result<String> {
    Ok(launch_remote_app_cancellable(socket, peer, psk, app_id, &AtomicBool::new(false))?)
}

pub fn launch_remote_app_cancellable(
    socket: &UdpSocket,
    peer: SocketAddr,
    psk: &str,
    app_id: u32,
    cancel: &AtomicBool,
) -> std::result::Result<String, LaunchError> {
    launch_remote_app_with_nonce_cancellable(socket, peer, psk, app_id, rand::random(), cancel)
}

pub fn launch_remote_app_with_nonce_cancellable(
    socket: &UdpSocket,
    peer: SocketAddr,
    psk: &str,
    app_id: u32,
    nonce: [u8; 16],
    cancel: &AtomicBool,
) -> std::result::Result<String, LaunchError> {
    let check_cancel = || {
        if cancel.load(Ordering::Relaxed) { Err(LaunchError::Cancelled) } else { Ok(()) }
    };
    let transport = |error: std::io::Error| LaunchError::Transport(error.into());
    check_cancel()?;
    let _timeout = ProbeTimeout::new(socket).map_err(transport)?;
    let target = to_v6_mapped(peer);
    let tag = handshake_tag(psk, "LAUNCH", &nonce, &app_id.to_le_bytes());
    let req = encode_launch_app(app_id, &nonce, &tag);
    let mut buf = [0u8; 1024];

    for attempt in 0..4 {
        check_cancel()?;
        socket.send_to(&req, target).map_err(transport)?;
        let deadline = Instant::now() + Duration::from_millis(650);
        while Instant::now() < deadline {
            check_cancel()?;
            let (n, from) = match socket.recv_from(&mut buf) {
                Ok(packet) => packet,
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    | std::io::ErrorKind::Interrupted) => continue,
                Err(e) => return Err(transport(e)),
            };
            if to_v6_mapped(from) == target
                && let Ok((PacketType::LaunchAppAck, _, body)) = parse_header(&buf[..n])
                && let Ok((rx_id, ok, rx_nonce, rx_tag, msg)) = decode_launch_app_ack(body)
                && rx_id == app_id
                && rx_nonce == nonce
            {
                if !verify_handshake_tag(psk, "LAUNCH_ACK", &nonce, &app_id.to_le_bytes(), &rx_tag)
                {
                    log::warn!("Ignoring LaunchAppAck with invalid auth tag from {from}");
                    continue;
                }
                check_cancel()?;
                if !ok {
                    return Err(LaunchError::Rejected(msg));
                }
                return Ok(msg);
            }
        }
        log::debug!("LaunchApp retry {}/4 for app_id={app_id}...", attempt + 1);
    }

    check_cancel()?;
    Err(LaunchError::TimedOut(format!("Timed out waiting for host to launch app_id={app_id}")))
}

pub struct DecodedCover {
    pub app_id: u32,
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
}

fn cover_cache_path(host_id: Option<&str>, app_id: u32) -> std::path::PathBuf {
    let namespace: String = host_id.unwrap_or_default().chars()
        .filter(char::is_ascii_alphanumeric)
        .take(64)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let namespace = if namespace.is_empty() { "default" } else { &namespace };
    #[cfg(target_os = "windows")]
    let base = std::path::PathBuf::from(std::env::var("LOCALAPPDATA")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".into())).join("streamdeck/covers");
    #[cfg(not(target_os = "windows"))]
    let base = std::path::PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into()))
        .join(".cache/streamdeck/covers");
    base.join(format!("{namespace}_{app_id}.jpg"))
}

/// Decodes a cover the host sent, or one cached from an earlier session. The header states the size and comes off
/// the network, so the decoder is held to what a 200x300 thumbnail could ever need before it allocates.
fn decode_jpeg_to_rgb(app_id: u32, jpeg: &[u8]) -> Option<DecodedCover> {
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(jpeg), image::ImageFormat::Jpeg);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(2048);
    limits.max_image_height = Some(2048);
    limits.max_alloc = Some(16 * 1024 * 1024);
    reader.limits(limits);
    let img = match reader.decode() {
        Ok(img) => img,
        Err(e) => {
            log::warn!("Ignoring cover for app_id={app_id}: {e}");
            return None;
        }
    };
    let rgb = img.to_rgb8();
    let (width, height) = rgb.dimensions();
    Some(DecodedCover {
        app_id,
        width,
        height,
        rgb: rgb.into_raw(),
    })
}

#[derive(Default)]
struct CoverQueue {
    priority: Vec<u32>,
    cached: VecDeque<u32>,
    missing: VecDeque<u32>,
}

impl CoverQueue {
    fn reorder(&mut self) {
        for queue in [&mut self.cached, &mut self.missing] {
            queue.make_contiguous().sort_by_key(|id| {
                self.priority.iter().position(|p| p == id).unwrap_or(usize::MAX)
            });
        }
    }

    fn next(&mut self, prefer_cache: bool) -> Option<u32> {
        if prefer_cache {
            self.cached.pop_front().or_else(|| self.missing.pop_front())
        } else {
            self.missing.pop_front().or_else(|| self.cached.pop_front())
        }
    }
}

pub struct CoverFetcher {
    pub decoded: std::sync::mpsc::Receiver<DecodedCover>,
    queue: Arc<Mutex<CoverQueue>>,
}

impl CoverFetcher {
    pub fn prioritize(&self, priority: Vec<u32>) {
        let mut queue = self.queue.lock().unwrap();
        if queue.priority != priority {
            queue.priority = priority;
            queue.reorder();
        }
    }
}

/// One worker favors disk hits while two start missing covers immediately. All three can fetch
/// independently, each with its own UDP socket so replies and chunk retries cannot cross.
pub fn spawn_cover_fetcher(
    peer: SocketAddr,
    psk: String,
    host_id: Option<&str>,
    app_ids: Vec<u32>,
    priority: Vec<u32>,
    stop_flag: Arc<AtomicBool>,
) -> CoverFetcher {
    let (tx, decoded) = std::sync::mpsc::sync_channel(32);
    let target = to_v6_mapped(peer);
    let queue = Arc::new(Mutex::new(CoverQueue { priority, ..Default::default() }));
    let fetcher = CoverFetcher { decoded, queue: Arc::clone(&queue) };
    let host_id = host_id.map(str::to_owned);
    std::thread::Builder::new().name("ds-cover-cache".into()).spawn(move || {
        if let Some(parent) = cover_cache_path(host_id.as_deref(), 0).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // Check metadata off the UI thread and outside the queue lock. Decode lazily.
        let mut cached = VecDeque::new();
        let mut missing = VecDeque::new();
        for id in app_ids.into_iter().filter(|&id| id != 0) {
            if stop_flag.load(Ordering::Relaxed) {
                return;
            }
            if cover_cache_path(host_id.as_deref(), id).is_file() {
                cached.push_back(id);
            } else {
                missing.push_back(id);
            }
        }
        let workers = (cached.len() + missing.len()).min(3);
        {
            let mut work = queue.lock().unwrap();
            work.cached = cached;
            work.missing = missing;
            work.reorder();
        }
        for worker in 0..workers {
            let queue = Arc::clone(&queue);
            let stop_flag = Arc::clone(&stop_flag);
            let host_id = host_id.clone();
            let psk = psk.clone();
            let tx = tx.clone();
            std::thread::Builder::new().name(format!("ds-cover-{worker}")).spawn(move || {
                let socket = create_dual_stack_client_socket().ok();
                if let Some(sock) = &socket {
                    let _ = sock.set_read_timeout(Some(Duration::from_millis(25)));
                }
                while !stop_flag.load(Ordering::Relaxed) {
                    let Some(aid) = queue.lock().unwrap().next(worker == 0) else { break };
                    let path = cover_cache_path(host_id.as_deref(), aid);
                    let cover = std::fs::read(&path).ok().and_then(|bytes| decode_jpeg_to_rgb(aid, &bytes))
                        .or_else(|| {
                            let jpeg = fetch_cover(socket.as_ref()?, target, &psk, aid, &stop_flag)?;
                            let cover = decode_jpeg_to_rgb(aid, &jpeg)?;
                            let _ = std::fs::write(&path, jpeg);
                            Some(cover)
                        });
                    if let Some(cover) = cover && tx.send(cover).is_err() {
                        break;
                    }
                }
            }).ok();
        }
    }).ok();
    fetcher
}

fn fetch_cover(
    sock: &UdpSocket,
    target: SocketAddr,
    psk: &str,
    aid: u32,
    stop_flag: &AtomicBool,
) -> Option<Vec<u8>> {
    let mut buf = [0u8; 2048];
    let nonce: [u8; 16] = rand::random();
    let tag = handshake_tag(psk, "COVERART", &nonce, &aid.to_le_bytes());

    let mut chunks: Vec<Option<Vec<u8>>> = Vec::new();
    let mut total_expected: Option<usize> = None;
    let mut total_len: usize = 0;

    let req_all = encode_cover_art_req(aid, COVER_WANT_ALL, &nonce, &tag);
    let _ = sock.send_to(&req_all, target);

    let overall_deadline = Instant::now() + Duration::from_millis(900);
    let mut last_req_at = Instant::now();

    while Instant::now() < overall_deadline && !stop_flag.load(Ordering::Relaxed) {
        if let Ok((n, from)) = sock.recv_from(&mut buf)
            && to_v6_mapped(from) == target
            && let Ok((PacketType::CoverArtChunk, _, body)) = parse_header(&buf[..n])
            && let Ok((rx_aid, idx, total, tlen, data)) = decode_cover_art_chunk(body)
            && rx_aid == aid
        {
            if total == 0 {
                return None;
            }
            let total = total as usize;
            let idx = idx as usize;
            let max_cover_bytes = total
                .saturating_mul(LAUNCHER_CHUNK_SIZE)
                .min(2 * 1024 * 1024);
            if idx >= total
                || total > 256
                || tlen == 0
                || (tlen as usize) > max_cover_bytes
                || data.len() > LAUNCHER_CHUNK_SIZE
            {
                continue;
            }
            if total_expected.is_none() {
                total_expected = Some(total);
                total_len = tlen as usize;
                chunks = vec![None; total];
            }
            if chunks.len() == total && chunks[idx].is_none() {
                chunks[idx] = Some(data.to_vec());
            }
            if !chunks.is_empty() && chunks.iter().all(|c| c.is_some()) {
                break;
            }
        }
        // Selectively re-request any missing chunks after 120ms even if stray packets arrive.
        if last_req_at.elapsed() >= Duration::from_millis(120) {
            last_req_at = Instant::now();
            if total_expected.is_none() {
                let _ = sock.send_to(&req_all, target);
            } else {
                for (i, slot) in chunks.iter().enumerate() {
                    if slot.is_none() {
                        let r = encode_cover_art_req(aid, i as u16, &nonce, &tag);
                        let _ = sock.send_to(&r, target);
                    }
                }
            }
        }
    }

    if !chunks.is_empty() && chunks.iter().all(|c| c.is_some()) {
        let cap = total_len.min(chunks.len() * LAUNCHER_CHUNK_SIZE);
        let mut jpeg = Vec::with_capacity(cap);
        for c in chunks.into_iter().flatten() {
            jpeg.extend_from_slice(&c);
        }
        if total_len > 0 && jpeg.len() > total_len {
            jpeg.truncate(total_len);
        }
        return Some(jpeg);
    }
    None
}

/// What the settings link tells the launcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsEvent {
    /// The host's settings as they are now; comes with every reply.
    State { web: bool, virtual_display: bool },
    /// A change the launcher asked for went through.
    Applied(SettingsAction),
    /// A change did not go through, with the host's reason.
    Failed(SettingsAction, String),
    /// Nothing answered a change: the host is unreachable, or older than settings.
    NoAnswer(SettingsAction),
}

/// A request is sent again after this long without its reply, each time with a fresh nonce.
const SETTINGS_ATTEMPT_GAP: Duration = Duration::from_millis(650);
const SETTINGS_ATTEMPTS: usize = 4;
/// The launcher reads the settings again this often: a change made on the PC shows, and the challenge a change needs
/// stays well inside the host's 30 s.
const SETTINGS_READ_EVERY: Duration = Duration::from_secs(20);
/// How long the launcher uses a challenge after receiving it. The host hands out challenges under 30 s old and takes
/// them until they are 60 s old; past this, a change reads first, and a read goes without the challenge (one with an
/// expired challenge is dropped).
const SETTINGS_CHALLENGE_FRESH: Duration = Duration::from_secs(25);

#[derive(Debug)]
struct SettingsInflight {
    action: SettingsAction,
    /// Nonces of the attempts so far; a reply to any of them answers the request.
    nonces: Vec<[u8; 16]>,
    /// `None`: send the next attempt at once.
    sent_at: Option<Instant>,
    retried_stale: bool,
}

/// The launcher's side of `SettingsReq` and `SettingsReply`, apart from the socket. One request at a time; a change
/// waits for the read that brings its challenge. Against a host that never answers, reads are tried every
/// `SETTINGS_READ_EVERY` and changes end in `NoAnswer`.
#[derive(Debug)]
struct SettingsExchange {
    /// The challenge of the last reply, and when it came.
    challenge: Option<([u8; 16], Instant)>,
    inflight: Option<SettingsInflight>,
    /// The newest change asked for and not yet sent.
    queued: Option<SettingsAction>,
    next_read: Instant,
}

impl SettingsExchange {
    fn new(now: Instant) -> Self {
        Self { challenge: None, inflight: None, queued: None, next_read: now }
    }

    fn want(&mut self, action: SettingsAction, now: Instant) {
        match action {
            SettingsAction::Get => self.next_read = self.next_read.min(now),
            change => self.queued = Some(change),
        }
    }

    /// The challenge to send, while it is fresh enough for the host to take.
    fn fresh_challenge(&self, now: Instant) -> Option<[u8; 16]> {
        self.challenge
            .filter(|&(_, at)| now.saturating_duration_since(at) < SETTINGS_CHALLENGE_FRESH)
            .map(|(challenge, _)| challenge)
    }

    /// The request to send now, if any, and the event for a request given up.
    fn poll(&mut self, now: Instant) -> (Option<SettingsRequest>, Option<SettingsEvent>) {
        let challenge = self.fresh_challenge(now);
        // Reads carry it too, so the host can drop copies of old reads; zeros when there is none (the first read).
        let request = |action| SettingsRequest { action, challenge: challenge.unwrap_or_default(), nonce: rand::random() };
        if let Some(inflight) = &mut self.inflight {
            if inflight.sent_at.is_some_and(|at| now.saturating_duration_since(at) < SETTINGS_ATTEMPT_GAP) {
                return (None, None);
            }
            if inflight.nonces.len() < SETTINGS_ATTEMPTS {
                let req = request(inflight.action);
                inflight.nonces.push(req.nonce);
                inflight.sent_at = Some(now);
                return (Some(req), None);
            }
            let given_up = self.inflight.take().map(|i| i.action);
            self.next_read = now + SETTINGS_READ_EVERY;
            let event = match given_up {
                // The read a change waited for: the change cannot go out either.
                Some(SettingsAction::Get) => self.queued.take().map(SettingsEvent::NoAnswer),
                change => change.map(SettingsEvent::NoAnswer),
            };
            return (None, event);
        }
        let action = match self.queued {
            Some(change) if challenge.is_some() => {
                self.queued = None;
                change
            }
            // A change carries a recent challenge from a reply, so without one it waits for a read.
            Some(_) => SettingsAction::Get,
            None if now >= self.next_read => SettingsAction::Get,
            None => return (None, None),
        };
        let req = request(action);
        self.inflight = Some(SettingsInflight { action, nonces: vec![req.nonce], sent_at: Some(now), retried_stale: false });
        (Some(req), None)
    }

    /// Events for an authenticated reply; none when it answers no request in flight (late, or not ours).
    fn on_reply(&mut self, reply: &SettingsReply, now: Instant) -> Vec<SettingsEvent> {
        let Some(inflight) = &mut self.inflight else { return Vec::new() };
        if !inflight.nonces.contains(&reply.nonce) {
            return Vec::new();
        }
        self.challenge = Some((reply.challenge, now));
        self.next_read = now + SETTINGS_READ_EVERY;
        let mut events = vec![SettingsEvent::State { web: reply.web, virtual_display: reply.virtual_display }];
        let action = inflight.action;
        if action != SettingsAction::Get && reply.stale && !inflight.retried_stale {
            // The challenge had expired; the reply brought a fresh one, so ask again with it at once, once.
            inflight.retried_stale = true;
            inflight.nonces.clear();
            inflight.sent_at = None;
            return events;
        }
        self.inflight = None;
        match action {
            SettingsAction::Get => {}
            change if reply.failed => events.push(SettingsEvent::Failed(change, reply.reason.clone())),
            change => events.push(SettingsEvent::Applied(change)),
        }
        events
    }
}

/// The launcher's link to the host's settings, on a thread and socket of its own so the launcher never waits on it.
/// It reads the settings at once and then every `SETTINGS_READ_EVERY`. Dropping it stops the thread.
pub struct SettingsLink {
    pub events: std::sync::mpsc::Receiver<SettingsEvent>,
    wants: std::sync::mpsc::Sender<SettingsAction>,
    stop: Arc<AtomicBool>,
}

impl SettingsLink {
    pub fn request(&self, action: SettingsAction) {
        // A link whose thread is gone shows `?` and changes nothing; the launcher says so when nothing answers.
        let _ = self.wants.send(action);
    }
}

impl Drop for SettingsLink {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

pub fn spawn_settings_link(peer: SocketAddr, psk: String) -> SettingsLink {
    let (event_tx, events) = std::sync::mpsc::channel::<SettingsEvent>();
    let (wants, want_rx) = std::sync::mpsc::channel::<SettingsAction>();
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    let target = to_v6_mapped(peer);
    let spawned = std::thread::Builder::new().name("ds-settings".into()).spawn(move || {
        let sock = match create_dual_stack_client_socket() {
            Ok(sock) => sock,
            Err(e) => {
                log::warn!("No socket for the host's settings: {e}");
                return;
            }
        };
        // Without a timeout the thread would wait in recv_from for good and never see its stop flag.
        if let Err(e) = sock.set_read_timeout(Some(Duration::from_millis(25))) {
            log::warn!("No read timeout for the host's settings socket ({e}); not asking for them");
            return;
        }
        let mut exchange = SettingsExchange::new(Instant::now());
        let mut buf = [0u8; 512];
        while !thread_stop.load(Ordering::Relaxed) {
            while let Ok(action) = want_rx.try_recv() {
                exchange.want(action, Instant::now());
            }
            let (req, given_up) = exchange.poll(Instant::now());
            if let Some(event) = given_up
                && event_tx.send(event).is_err()
            {
                return;
            }
            if let Some(req) = req
                && let Err(e) = sock.send_to(&encode_settings_req(&psk, &req), target)
            {
                log::debug!("Settings request to {target} not sent: {e}");
            }
            if let Ok((n, from)) = sock.recv_from(&mut buf)
                && to_v6_mapped(from) == target
                && let Ok((PacketType::SettingsReply, _, body)) = parse_header(&buf[..n])
            {
                match decode_settings_reply(&psk, body) {
                    Ok(reply) => {
                        for event in exchange.on_reply(&reply, Instant::now()) {
                            if event_tx.send(event).is_err() {
                                return;
                            }
                        }
                    }
                    Err(e) => log::warn!("Ignoring a settings reply from {from}: {e}"),
                }
            }
        }
    });
    if let Err(e) = spawned {
        log::warn!("Could not start the host settings thread: {e}");
    }
    SettingsLink { events, wants, stop }
}

// ============================================================================
// LAN discovery and native pairing, the client's side (see `streamdeck_proto::pairing`)
// ============================================================================

/// A PC that answered a `DiscoverReq`. Everything in it came off the network unauthenticated: it says where to try,
/// never whom to trust (pairing and every later packet prove that).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredHost {
    pub host_id: [u8; 16],
    /// `host_id` as the 32 lowercase hex digits a pairing bundle names the host by.
    pub host_id_hex: String,
    pub host_name: String,
    /// Where the reply came from: where to pair, and to stream from.
    pub addr: SocketAddr,
    pub udp_port: u16,
    pub web_port: u16,
    pub flags: u8,
    /// Other endpoints the PC advertised, already checked like a `Pong`'s.
    pub endpoints: Vec<SocketAddr>,
    pub rtt: Duration,
}

impl DiscoveredHost {
    pub fn pairing_available(&self) -> bool {
        self.flags & DISCOVER_FLAG_PAIRING_AVAILABLE != 0
    }

    pub fn is_streaming(&self) -> bool {
        self.flags & DISCOVER_FLAG_STREAMING != 0
    }
}

/// The 32 lowercase hex digits of a host id.
pub fn host_id_hex(id: &[u8; 16]) -> String {
    id.iter().map(|b| format!("{b:02x}")).collect()
}

/// Most PCs one discovery reports; a home network has a few.
const MAX_DISCOVERED_HOSTS: usize = 32;
/// Most subnet broadcast addresses a discovery is sent to.
const MAX_BROADCASTS: usize = 8;

/// `name` without control characters (a terminal or log could be confused by them) and trimmed.
fn printable_name(name: &str) -> String {
    name.chars().filter(|c| !c.is_control()).collect::<String>().trim().to_string()
}

/// The PC in a `DiscoverReply` packet `buf` from `from`, answering `nonce` after `rtt`; `None` for anything else.
fn parse_discover_reply(buf: &[u8], from: SocketAddr, nonce: &[u8; 16], rtt: Duration) -> Option<DiscoveredHost> {
    let (PacketType::DiscoverReply, 0, body) = parse_header(buf).ok()? else { return None };
    let reply = decode_discover_reply(body).ok()?;
    let from_ip = from.ip().to_canonical();
    if reply.nonce != *nonce || reply.host_id == [0; 16] || from_ip.is_unspecified() || from_ip.is_multicast() {
        return None;
    }
    let from_loopback = from_ip.is_loopback();
    let mut endpoints = Vec::new();
    for ep in reply.endpoints {
        let ep = SocketAddr::new(ep.ip().to_canonical(), ep.port());
        if is_valid_discovered_endpoint(ep, from_loopback) && !endpoints.contains(&ep) {
            endpoints.push(ep);
        }
    }
    let addr = SocketAddr::new(from_ip, from.port());
    let host_name = match printable_name(&reply.host_name) {
        name if name.is_empty() => addr.ip().to_string(),
        name => name,
    };
    Some(DiscoveredHost {
        host_id: reply.host_id,
        host_id_hex: host_id_hex(&reply.host_id),
        host_name,
        addr,
        udp_port: reply.udp_port,
        web_port: reply.web_port,
        flags: reply.flags,
        endpoints,
        rtt,
    })
}

/// Adds `found` to `hosts`, one entry per host id: the fastest reply's address wins, endpoints are merged.
pub(crate) fn merge_discovered(hosts: &mut Vec<DiscoveredHost>, found: DiscoveredHost) {
    if let Some(known) = hosts.iter_mut().find(|h| h.host_id == found.host_id) {
        let mut eps = std::mem::take(&mut known.endpoints);
        for ep in found.endpoints.iter().chain(std::iter::once(&found.addr)) {
            if !eps.contains(ep) && eps.len() < MAX_DISCOVER_ENDPOINTS * 2 {
                eps.push(*ep);
            }
        }
        if found.rtt < known.rtt {
            let old_addr = known.addr;
            *known = DiscoveredHost { endpoints: Vec::new(), ..found };
            if !eps.contains(&old_addr) {
                eps.push(old_addr);
            }
        }
        eps.retain(|ep| *ep != known.addr);
        known.endpoints = eps;
    } else if hosts.len() < MAX_DISCOVERED_HOSTS {
        hosts.push(found);
    }
}

/// Collects replies to `nonce` on `sock` until `deadline`, re-sending `resend` once halfway (Wi-Fi drops the odd
/// broadcast). Only replies `accept` lets through count. Sorted by round trip, fastest first.
fn collect_discover_replies(
    sock: &UdpSocket,
    nonce: &[u8; 16],
    start: Instant,
    deadline: Instant,
    mut resend: impl FnMut(),
    accept: impl Fn(SocketAddr) -> bool,
    mut on_found: impl FnMut(&DiscoveredHost),
) -> Vec<DiscoveredHost> {
    let mut hosts: Vec<DiscoveredHost> = Vec::new();
    let resend_at = start + deadline.saturating_duration_since(start) / 2;
    let mut resent = false;
    let mut buf = [0u8; 1500];
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        if !resent && now >= resend_at {
            resend();
            resent = true;
        }
        let wait = deadline.saturating_duration_since(now).min(Duration::from_millis(30)).max(Duration::from_millis(1));
        if sock.set_read_timeout(Some(wait)).is_err() {
            break;
        }
        let Ok((n, from)) = sock.recv_from(&mut buf) else { continue };
        if !accept(from) {
            continue;
        }
        if let Some(found) = parse_discover_reply(&buf[..n], from, nonce, start.elapsed()) {
            let before = hosts.len();
            merge_discovered(&mut hosts, found);
            if hosts.len() > before {
                on_found(&hosts[before]);
            }
        }
    }
    hosts.sort_by_key(|h| h.rtt);
    hosts
}

/// The broadcast address of each IPv4 network this machine is on (`ip | !netmask`), at most `MAX_BROADCASTS`.
#[cfg(target_os = "linux")]
fn local_ipv4_broadcasts() -> Vec<std::net::Ipv4Addr> {
    let mut out = Vec::new();
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `getifaddrs` writes the head of a list it allocated to `list` and returns 0, or returns -1 and writes
    // nothing; the list is freed exactly once below.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return out;
    }
    let mut cur = list;
    while !cur.is_null() && out.len() < MAX_BROADCASTS {
        // SAFETY: `cur` is a node of the list `getifaddrs` returned, which stays valid until `freeifaddrs`.
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        let wanted = libc::IFF_UP as libc::c_uint | libc::IFF_BROADCAST as libc::c_uint;
        if ifa.ifa_flags & wanted != wanted || ifa.ifa_addr.is_null() || ifa.ifa_netmask.is_null() {
            continue;
        }
        // SAFETY: both pointers are non-null and point at socket addresses owned by the list; the family is read
        // before either is taken as a `sockaddr_in`, which an `AF_INET` address is.
        let (ip, mask) = unsafe {
            if i32::from((*ifa.ifa_addr).sa_family) != libc::AF_INET
                || i32::from((*ifa.ifa_netmask).sa_family) != libc::AF_INET
            {
                continue;
            }
            let ip = (*(ifa.ifa_addr as *const libc::sockaddr_in)).sin_addr.s_addr;
            let mask = (*(ifa.ifa_netmask as *const libc::sockaddr_in)).sin_addr.s_addr;
            (u32::from_be(ip), u32::from_be(mask))
        };
        let broadcast = std::net::Ipv4Addr::from(ip | !mask);
        if mask != u32::MAX && !broadcast.is_loopback() && !out.contains(&broadcast) {
            out.push(broadcast);
        }
    }
    // SAFETY: `list` came from a successful `getifaddrs` and is freed once; nothing borrowed from it outlives this.
    unsafe { libc::freeifaddrs(list) };
    out
}

#[cfg(target_os = "windows")]
fn local_ipv4_broadcasts() -> Vec<std::net::Ipv4Addr> {
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MibIpAddrRow {
        dw_addr: u32,
        dw_index: u32,
        dw_mask: u32,
        dw_bcast_addr: u32,
        dw_reasm_size: u32,
        unused1: u16,
        w_type: u16,
    }
    #[link(name = "iphlpapi")]
    unsafe extern "system" {
        fn GetIpAddrTable(p_ip_addr_table: *mut u8, pdw_size: *mut u32, b_order: i32) -> u32;
    }

    let mut out = Vec::new();
    let mut size: u32 = 0;
    // First call gets the required buffer size (ERROR_INSUFFICIENT_BUFFER = 122).
    let _ = unsafe { GetIpAddrTable(std::ptr::null_mut(), &mut size, 0) };
    if size < 4 || size > 1024 * 1024 {
        return out;
    }
    let mut buf = vec![0u8; size as usize];
    if unsafe { GetIpAddrTable(buf.as_mut_ptr(), &mut size, 0) } != 0 {
        return out;
    }
    let count = u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    let row_size = std::mem::size_of::<MibIpAddrRow>();
    for i in 0..count {
        let off = 4 + i * row_size;
        if off + row_size > buf.len() || out.len() >= MAX_BROADCASTS {
            break;
        }
        // SAFETY: `off + row_size <= buf.len()` and we read unaligned in case of alignment differences.
        let row = unsafe { std::ptr::read_unaligned(buf.as_ptr().add(off).cast::<MibIpAddrRow>()) };
        let ip = u32::from_be(row.dw_addr);
        let mask = u32::from_be(row.dw_mask);
        let bcast = std::net::Ipv4Addr::from(ip | !mask);
        if mask != 0 && mask != u32::MAX && !bcast.is_loopback() && !out.contains(&bcast) {
            out.push(bcast);
        }
    }
    out
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn local_ipv4_broadcasts() -> Vec<std::net::Ipv4Addr> {
    Vec::new()
}

/// Most online Tailscale peers probed during discovery so large tailnets stay bounded.
const MAX_TAILSCALE_DISCOVER_PEERS: usize = 32;

/// Parses `tailscale status --json` and returns `(ip, port)` endpoints of online peers (IPv4 first, then IPv6).
fn parse_tailscale_status_peers(json: &str, port: u16) -> Vec<SocketAddr> {
    #[derive(serde::Deserialize)]
    struct TsStatus {
        #[serde(rename = "BackendState", default)]
        backend_state: String,
        #[serde(rename = "Peer", default)]
        peer: Option<std::collections::HashMap<String, TsPeer>>,
    }
    #[derive(serde::Deserialize)]
    struct TsPeer {
        #[serde(rename = "Online", default)]
        online: bool,
        #[serde(rename = "TailscaleIPs", default)]
        tailscale_ips: Vec<String>,
    }

    let Ok(status) = serde_json::from_str::<TsStatus>(json) else {
        return Vec::new();
    };
    if status.backend_state != "Running" {
        return Vec::new();
    }
    let Some(peers) = status.peer else {
        return Vec::new();
    };
    let mut v4s = Vec::new();
    let mut v6s = Vec::new();
    for p in peers.into_values().filter(|p| p.online).take(MAX_TAILSCALE_DISCOVER_PEERS) {
        for raw in p.tailscale_ips {
            let Ok(ip) = raw.trim().parse::<IpAddr>() else { continue };
            let addr = SocketAddr::new(ip, port);
            match ip {
                IpAddr::V4(_) if !v4s.contains(&addr) => v4s.push(addr),
                IpAddr::V6(_) if !v6s.contains(&addr) => v6s.push(addr),
                _ => {}
            }
        }
    }
    v4s.extend(v6s);
    v4s
}

/// Candidate `tailscale` executable paths, including common SteamOS/Decky locations outside default Gaming Mode `PATH`.
fn tailscale_cli_candidates() -> Vec<std::path::PathBuf> {
    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
    let mut bins = vec![std::path::PathBuf::from("tailscale")];
    #[cfg(target_os = "linux")]
    {
        for p in ["/usr/bin/tailscale", "/usr/local/bin/tailscale", "/opt/tailscale/tailscale"] {
            bins.push(std::path::PathBuf::from(p));
        }
        if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
            let home = std::path::PathBuf::from(home);
            bins.push(home.join(".local/tailscale/tailscale"));
            bins.push(home.join(".local/bin/tailscale"));
            bins.push(home.join("tailscale/tailscale"));
            bins.push(home.join("homebrew/plugins/tailscale-control/bin/tailscale"));
        }
    }
    bins
}

/// Online peers' Tailscale addresses on `port` from the local Tailscale daemon (`tailscale status --json`).
/// Returns empty cleanly if Tailscale is not installed or not running.
pub fn tailscale_peer_addrs(port: u16) -> Vec<SocketAddr> {
    tailscale_peer_addrs_cancellable(port, &AtomicBool::new(false))
}

fn tailscale_peer_addrs_cancellable(port: u16, cancel: &AtomicBool) -> Vec<SocketAddr> {
    for bin in tailscale_cli_candidates() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        if bin.is_absolute() && !bin.is_file() {
            continue;
        }
        let mut cmd = std::process::Command::new(&bin);
        cmd.args(["status", "--json"]);
        if let Some(out) = overlay_cli_output(&mut cmd, cancel) {
            return parse_tailscale_status_peers(&String::from_utf8_lossy(&out), port);
        }
    }
    Vec::new()
}

fn overlay_cli_output(cmd: &mut std::process::Command, cancel: &AtomicBool) -> Option<Vec<u8>> {
    use std::io::Read;
    use std::process::Stdio;

    let mut child = cmd.env_remove("LD_LIBRARY_PATH").env_remove("LD_PRELOAD")
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null())
        .spawn().ok()?;
    let mut stdout = child.stdout.take().unwrap();
    // Drain the pipe concurrently so a large peer list cannot block the CLI from exiting.
    let reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        stdout.read_to_end(&mut out).ok().map(|_| out)
    });
    let deadline = Instant::now() + Duration::from_millis(500);
    while !cancel.load(Ordering::Relaxed) && Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(status)) if !status.success() => return None,
            Ok(Some(_)) if reader.is_finished() => return reader.join().ok().flatten(),
            Ok(_) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    None
}

/// Broadcast immediately, independently of saved endpoints and any overlay CLI lookup.
pub fn discover_lan_hosts(
    port: u16,
    timeout: Duration,
    on_found: impl FnMut(&DiscoveredHost),
) -> Vec<DiscoveredHost> {
    let nonce: [u8; 16] = match streamdeck_proto::pairing::random_bytes() {
        Ok(n) => n,
        Err(e) => {
            log::warn!("No discovery nonce: {e}");
            return Vec::new();
        }
    };
    let sock = (|| -> Result<UdpSocket> {
        let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        sock.set_broadcast(true)?;
        sock.bind(&SocketAddr::from(([0, 0, 0, 0], 0)).into())?;
        Ok(sock.into())
    })();
    let sock = match sock {
        Ok(sock) => sock,
        Err(e) => {
            log::warn!("No socket for LAN discovery: {e}");
            return Vec::new();
        }
    };
    let mut targets = vec![SocketAddr::from(([255, 255, 255, 255], port))];
    targets.extend(local_ipv4_broadcasts().into_iter().map(|b| SocketAddr::from((b, port))));
    targets.extend(local_zerotier_broadcasts().into_iter().map(|b| SocketAddr::from((b, port))));
    targets.push(SocketAddr::from(([127, 0, 0, 1], port)));
    let req = encode_discover_req(&nonce);
    let send_all = || {
        for t in &targets {
            if let Err(e) = sock.send_to(&req, t) {
                log::debug!("Discovery to {t} not sent: {e}");
            }
        }
    };
    let start = Instant::now();
    send_all();
    collect_discover_replies(&sock, &nonce, start, start + timeout, send_all, |_| true, on_found)
}

fn local_zerotier_broadcasts() -> Vec<Ipv4Addr> {
    with_zerotier_networks(|zt| {
        zt.v4_subnets.iter()
            .filter(|(_, mask)| *mask < u32::MAX - 1)
            .map(|&(net, mask)| Ipv4Addr::from(net | !mask))
            .take(MAX_BROADCASTS)
            .collect()
    })
}

/// Probes online Tailscale peers and ZeroTier subnets for a paired PC whose saved endpoints are unreachable.
#[allow(dead_code)]
pub fn discover_remote_host(host_id_hex: &str, port: u16, timeout: Duration) -> Option<DiscoveredHost> {
    discover_remote_host_cancellable(host_id_hex, port, timeout, &AtomicBool::new(false))
}

#[allow(dead_code)]
pub fn discover_tailscale_host(host_id_hex: &str, port: u16, timeout: Duration) -> Option<DiscoveredHost> {
    discover_remote_host(host_id_hex, port, timeout)
}

pub fn discover_remote_host_cancellable(
    host_id_hex: &str, port: u16, timeout: Duration, cancel: &AtomicBool,
) -> Option<DiscoveredHost> {
    let peers: Vec<_> = tailscale_peer_addrs_cancellable(port, cancel).into_iter().map(to_v6_mapped).collect();
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    let broadcasts = local_zerotier_broadcasts();
    if peers.is_empty() && broadcasts.is_empty() {
        return None;
    }
    let nonce: [u8; 16] = streamdeck_proto::pairing::random_bytes().ok()?;
    let sock = create_dual_stack_client_socket()
        .inspect_err(|e| log::warn!("No socket for overlay discovery: {e}"))
        .ok()?;
    let may_broadcast = !broadcasts.is_empty() && sock.set_broadcast(true)
        .inspect_err(|e| log::warn!("Could not enable ZeroTier broadcast discovery: {e}")).is_ok();
    if peers.is_empty() && !may_broadcast {
        return None;
    }
    let req = encode_discover_req(&nonce);
    let send_all = || {
        for &t in &peers {
            let _ = sock.send_to(&req, t);
        }
        if may_broadcast {
            for &ip in &broadcasts {
                let _ = sock.send_to(&req, to_v6_mapped(SocketAddr::from((ip, port))));
            }
        }
    };
    let start = Instant::now();
    let deadline = start + timeout;
    send_all();
    let mut wave1 = false;
    let mut wave2 = false;
    let mut buf = [0u8; 1500];
    loop {
        let now = Instant::now();
        if now >= deadline || cancel.load(Ordering::Relaxed) {
            return None;
        }
        if !wave1 && start.elapsed() >= timeout / 3 {
            send_all();
            wave1 = true;
        }
        if !wave2 && start.elapsed() >= (timeout * 2) / 3 {
            send_all();
            wave2 = true;
        }
        let wait = deadline
            .saturating_duration_since(now)
            .min(CANCEL_POLL)
            .max(Duration::from_millis(1));
        if sock.set_read_timeout(Some(wait)).is_err() {
            return None;
        }
        let Ok((n, from)) = sock.recv_from(&mut buf) else { continue };
        if !(peers.contains(&to_v6_mapped(from))
            || (may_broadcast && from.ip().to_canonical().is_ipv4() && classify_path(from) == "ZEROTIER"))
        {
            continue;
        }
        if let Some(found) = parse_discover_reply(&buf[..n], from, &nonce, start.elapsed())
            && found.host_id_hex.eq_ignore_ascii_case(host_id_hex)
        {
            return Some(found);
        }
    }
}

/// Probes a saved host's known endpoints (LAN, Tailscale, ZeroTier, IPv6) with `DiscoverReq` so
/// saved PC cards can show live online/RTT badges even when broadcast discovery misses them.
pub fn probe_saved_hosts(
    endpoints: &[SocketAddr],
    timeout: Duration,
    on_found: impl FnMut(&DiscoveredHost),
) -> Vec<DiscoveredHost> {
    if endpoints.is_empty() {
        return Vec::new();
    }
    let Ok(nonce) = streamdeck_proto::pairing::random_bytes::<16>() else {
        return Vec::new();
    };
    let Ok(sock) = create_dual_stack_client_socket() else {
        return Vec::new();
    };
    let targets: Vec<SocketAddr> = endpoints.iter().copied().map(to_v6_mapped).collect();
    let req = encode_discover_req(&nonce);
    let send_all = || {
        for &t in &targets {
            let _ = sock.send_to(&req, t);
        }
    };
    let start = Instant::now();
    send_all();
    collect_discover_replies(&sock, &nonce, start, start + timeout, send_all, |from| {
        targets.contains(&to_v6_mapped(from))
    }, on_found)
}

/// Fallback `Ping(0)` check for manual address entry so the UI can distinguish a host that is alive
/// (with discovery disabled) from an unreachable address or blocked firewall.
pub fn ping_probe_alive(addr: SocketAddr, timeout: Duration) -> bool {
    let Ok(sock) = create_dual_stack_client_socket() else {
        return false;
    };
    let target = to_v6_mapped(addr);
    let start = Instant::now();
    let ping = encode_ping(0, 0);
    let _ = sock.send_to(&ping, target);
    let mut buf = [0u8; 512];
    while start.elapsed() < timeout {
        let wait = timeout.saturating_sub(start.elapsed()).max(Duration::from_millis(1));
        if sock.set_read_timeout(Some(wait)).is_err() {
            return false;
        }
        if let Ok((n, from)) = sock.recv_from(&mut buf)
            && to_v6_mapped(from) == target
            && matches!(parse_header(&buf[..n]), Ok((PacketType::Pong, 0, _)))
        {
            return true;
        }
    }
    false
}

/// Asks the one address `addr` (a typed-in IP, a Tailscale address, IPv4 or IPv6) whether a StreamDeck PC is there,
/// trying up to three times within `timeout`.
pub fn probe_direct_host(addr: SocketAddr, timeout: Duration) -> Option<DiscoveredHost> {
    let nonce: [u8; 16] = streamdeck_proto::pairing::random_bytes().ok()?;
    let sock = create_dual_stack_client_socket().inspect_err(|e| log::warn!("No socket to probe {addr}: {e}")).ok()?;
    let target = to_v6_mapped(addr);
    let req = encode_discover_req(&nonce);
    let start = Instant::now();
    for attempt in 0..3u32 {
        if let Err(e) = sock.send_to(&req, target) {
            log::debug!("Probe of {addr} not sent: {e}");
        }
        let deadline = start + timeout * (attempt + 1) / 3;
        let found =
            collect_discover_replies(&sock, &nonce, start, deadline, || {}, |from| to_v6_mapped(from) == target, |_| {});
        if let Some(first) = found.into_iter().next() {
            return Some(first);
        }
    }
    None
}

/// Sends a pairing request up to this many times, each with its own wait.
const PAIR_ATTEMPTS: u32 = 3;
const PAIR_ATTEMPT_WAIT: Duration = Duration::from_millis(700);

/// What a `PairInit` brought back.
#[derive(Debug)]
pub enum PairInitOutcome {
    /// The PC now shows a six-digit code: have the user type it and call `pair_confirm`.
    Challenge(PendingClientPair),
    /// The PC said no for now (locked after wrong codes, asked too soon, busy, pairing off).
    Refused { status: PairChallengeStatus, retry_after_secs: u32, message: String },
}

/// One pairing exchange waiting for its code. Its `Debug` leaves the secret out; dropping it wipes the secret.
pub struct PendingClientPair {
    pub addr: SocketAddr,
    pub host_id: [u8; 16],
    pub host_name: String,
    client_nonce: [u8; 16],
    shared_secret: [u8; 32],
    transcript: [u8; 32],
}

impl std::fmt::Debug for PendingClientPair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingClientPair")
            .field("addr", &self.addr)
            .field("host_id", &host_id_hex(&self.host_id))
            .field("host_name", &self.host_name)
            .field("shared_secret", &"<redacted>")
            .finish()
    }
}

impl Drop for PendingClientPair {
    fn drop(&mut self) {
        self.shared_secret.iter_mut().for_each(|b| *b = 0);
        std::hint::black_box(&mut self.shared_secret);
    }
}

/// What a `PairConfirm` brought back.
pub enum PairConfirmOutcome {
    /// Paired: `bundle` holds this device's key; `responder` is the PC's address that answered.
    Paired { bundle: PairBundle, responder: SocketAddr },
    WrongCode { tries_left: u8 },
    /// The code expired or was replaced: ask for a new one.
    NoCode,
    Locked { retry_after_secs: u32 },
    Failed { message: String },
}

impl std::fmt::Debug for PairConfirmOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            // `PairBundle`'s own `Debug` already leaves the key out.
            Self::Paired { bundle, responder } => write!(f, "Paired({bundle:?} from {responder})"),
            Self::WrongCode { tries_left } => write!(f, "WrongCode({tries_left} left)"),
            Self::NoCode => f.write_str("NoCode"),
            Self::Locked { retry_after_secs } => write!(f, "Locked({retry_after_secs} s)"),
            Self::Failed { message } => write!(f, "Failed({message})"),
        }
    }
}

/// Sends `packet(attempt)` to `target` up to `PAIR_ATTEMPTS` times and returns the first body of type `want` from
/// `target` that `accept` takes.
fn pair_exchange<T>(
    target: SocketAddr,
    want: PacketType,
    mut packet: impl FnMut(u32) -> Result<Vec<u8>>,
    mut accept: impl FnMut(&[u8]) -> Option<T>,
) -> Result<T> {
    let sock = create_dual_stack_client_socket().context("no socket for pairing")?;
    sock.set_read_timeout(Some(Duration::from_millis(25))).context("pairing socket timeout")?;
    let target = to_v6_mapped(target);
    let mut buf = [0u8; 2048];
    for attempt in 0..PAIR_ATTEMPTS {
        let pkt = packet(attempt)?;
        sock.send_to(&pkt, target).with_context(|| format!("sending to {target}"))?;
        let deadline = Instant::now() + PAIR_ATTEMPT_WAIT;
        while Instant::now() < deadline {
            let Ok((n, from)) = sock.recv_from(&mut buf) else { continue };
            if to_v6_mapped(from) != target {
                continue;
            }
            if let Ok((ptype, 0, body)) = parse_header(&buf[..n])
                && ptype == want
                && let Some(out) = accept(body)
            {
                return Ok(out);
            }
        }
    }
    bail!("the PC at {} did not answer", SocketAddr::new(target.ip().to_canonical(), target.port()))
}

/// Starts pairing with the PC at `addr`: the PC shows a code if it agrees. Each attempt carries a fresh nonce and only
/// the answer to the latest counts, so a late answer to an earlier attempt (whose exchange the PC has since replaced)
/// is never used.
pub fn pair_init(addr: SocketAddr, device_name: &str, device_kind: PairDeviceKind) -> Result<PairInitOutcome> {
    use streamdeck_proto::pairing::{PairKeypair, PairTranscriptParams, random_bytes};
    let keypair = PairKeypair::generate()?;
    let client_pubkey = keypair.public_bytes();
    let current = std::cell::Cell::new([0u8; 16]);
    let challenge = pair_exchange(
        addr,
        PacketType::PairChallenge,
        |_| {
            let nonce: [u8; 16] = random_bytes()?;
            current.set(nonce);
            Ok(encode_pair_init(&PairInit {
                client_nonce: nonce,
                client_pubkey,
                device_kind,
                device_name: device_name.to_string(),
            }))
        },
        |body| decode_pair_challenge(body).ok().filter(|ch| ch.client_nonce == current.get()),
    )?;
    let message = printable_name(&challenge.message);
    if challenge.status != PairChallengeStatus::Ok {
        return Ok(PairInitOutcome::Refused {
            status: challenge.status,
            retry_after_secs: challenge.retry_after_secs,
            message,
        });
    }
    let shared_secret = keypair.agree(&challenge.host_pubkey).context("the PC's pairing key is unusable")?;
    let transcript = PairTranscriptParams {
        client_nonce: challenge.client_nonce,
        host_id: challenge.host_id,
        client_pubkey,
        host_pubkey: challenge.host_pubkey,
        salt: challenge.salt,
    }
    .transcript_hash();
    let host_name = match printable_name(&challenge.host_name) {
        name if name.is_empty() => addr.ip().to_canonical().to_string(),
        name => name,
    };
    Ok(PairInitOutcome::Challenge(PendingClientPair {
        addr: SocketAddr::new(addr.ip().to_canonical(), addr.port()),
        host_id: challenge.host_id,
        host_name,
        client_nonce: challenge.client_nonce,
        shared_secret,
        transcript,
    }))
}

/// Proves the code `pin` the user read off the PC and, if it is right, opens the device's key. A wrong code costs
/// one of the PC's tries; the exchange stays usable until the PC says otherwise.
pub fn pair_confirm(pending: &PendingClientPair, pin: &str) -> Result<PairConfirmOutcome> {
    use streamdeck_proto::pairing::{decrypt_pair_bundle, derive_pair_keys, is_valid_pin};
    if !is_valid_pin(pin) {
        bail!("a pairing code is six digits");
    }
    let keys = derive_pair_keys(&pending.shared_secret, pin, &pending.transcript)?;
    let confirm = encode_pair_confirm(&PairConfirm {
        client_nonce: pending.client_nonce,
        client_proof: keys.client_proof(&pending.transcript),
    });
    let result = pair_exchange(
        pending.addr,
        PacketType::PairResult,
        |_| Ok(confirm.clone()),
        |body| decode_pair_result(body).ok().filter(|r| r.client_nonce == pending.client_nonce),
    )?;
    let message = printable_name(&result.message);
    Ok(match result.status {
        PairResultStatus::Paired => match decrypt_pair_bundle(&keys, &pending.transcript, &result.encrypted_bundle) {
            Ok(bundle) if pending.host_id != [0; 16] && !bundle.host_id.eq_ignore_ascii_case(&host_id_hex(&pending.host_id)) => {
                log::warn!("Pairing bundle from {} names another PC; refused", pending.addr);
                PairConfirmOutcome::Failed { message: "The PC's answer named a different PC".into() }
            }
            Ok(bundle) => PairConfirmOutcome::Paired { bundle, responder: pending.addr },
            Err(e) => {
                log::warn!("Pairing answer from {} did not verify: {e}", pending.addr);
                PairConfirmOutcome::Failed { message: "The PC's answer did not verify".into() }
            }
        },
        PairResultStatus::WrongCode => PairConfirmOutcome::WrongCode { tries_left: result.tries_left },
        PairResultStatus::NoCode => PairConfirmOutcome::NoCode,
        PairResultStatus::Locked => PairConfirmOutcome::Locked { retry_after_secs: result.retry_after_secs },
        PairResultStatus::Error => PairConfirmOutcome::Failed { message },
    })
}

/// The name and kind this device pairs as, from `/etc/os-release` text and the host name: SteamOS is a Steam Deck,
/// anything else a desktop named after its host name.
pub fn device_identity(os_release: &str, hostname: &str) -> (String, PairDeviceKind) {
    let field = |key: &str| {
        os_release.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('=')).map(|v| v.trim().trim_matches('"').to_ascii_lowercase())
    };
    let steamos = field("ID").is_some_and(|v| v == "steamos")
        || field("ID_LIKE").is_some_and(|v| v.split_whitespace().any(|w| w == "steamos"))
        || field("VARIANT_ID").is_some_and(|v| v == "steamdeck")
        || hostname.trim().eq_ignore_ascii_case("steamdeck");
    if steamos {
        return ("Steam Deck".to_string(), PairDeviceKind::SteamDeck);
    }
    let name = printable_name(hostname);
    let name = &name[..name.floor_char_boundary(MAX_PAIR_DEVICE_NAME)];
    let name = if name.trim().is_empty() { "StreamDeck Client" } else { name.trim() };
    (name.to_string(), PairDeviceKind::Desktop)
}

fn local_identity() -> (String, PairDeviceKind) {
    let os_release = std::fs::read_to_string("/etc/os-release").unwrap_or_default();
    let hostname = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .or_else(|_| std::fs::read_to_string("/etc/hostname"))
        .ok()
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .unwrap_or_default();
    device_identity(&os_release, &hostname)
}

/// The name this device asks to be paired as: "Steam Deck" on SteamOS, the host name elsewhere.
pub fn detect_device_name() -> String {
    local_identity().0
}

pub fn detect_device_kind() -> PairDeviceKind {
    local_identity().1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_update_query_requires_the_right_nonce_and_device_key() {
        for protocol in [PROTOCOL_VERSION, PROTOCOL_VERSION.wrapping_add(1)] {
            let host = UdpSocket::bind("127.0.0.1:0").unwrap();
            host.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let endpoint = host.local_addr().unwrap();
            let worker = std::thread::spawn(move || {
                let mut packet = [0; 1024];
                let (len, peer) = host.recv_from(&mut packet).unwrap();
                assert_eq!(&packet[..2], &MAGIC);
                assert_eq!(packet[2], protocol);
                assert_eq!(packet[3], PacketType::UpdateInfoReq as u8);
                assert_eq!(packet[4..8], [0; 4]);
                let psk = "paired-device-key";
                let request = decode_update_info_req(psk, &packet[HEADER_LEN..len]).unwrap();
                assert_eq!(request.client_version, "1.1.0");
                assert_eq!(request.target, "linux-x86_64");

                let mut reply = UpdateInfoReplyPayload {
                    host_version: "1.2.0".into(),
                    host_protocol: protocol,
                    latest_version: None,
                    ota_available: true,
                    ota_port: 8443,
                    ota_size: 100,
                    ota_blake3: [5; 32],
                    ota_cert_sha256: [6; 32],
                    nonce: request.nonce,
                    auth_tag: [0; 16],
                };
                let send = |key, reply: &UpdateInfoReplyPayload| {
                    let mut packet = encode_update_info_reply(key, reply).unwrap();
                    packet[2] = protocol;
                    host.send_to(&packet, peer).unwrap();
                };
                reply.nonce[0] ^= 1;
                send(psk, &reply);
                reply.nonce = request.nonce;
                send("another device", &reply);
                send(psk, &reply);
            });
            let reply = query_host_update_info_for_protocol(
                endpoint, "paired-device-key", "1.1.0", "linux-x86_64", protocol,
            ).unwrap();
            assert_eq!((reply.host_protocol, reply.ota_available, reply.ota_port), (protocol, true, 8443));
            worker.join().unwrap();
        }
    }

    #[test]
    fn zerotier_subnets_take_precedence_over_lan_path_labels() {
        let v4 = [(0x0a93_1400, 0xffff_ff00)];
        let v6 = [0xfd12_3456_789a_000b];
        for (addr, label) in [
            ("10.147.20.4:47998", "ZEROTIER"),
            ("[::ffff:10.147.20.4]:47998", "ZEROTIER"),
            ("[fd12:3456:789a:b::9]:47998", "ZEROTIER"),
            ("10.147.21.4:47998", "LAN"),
            ("[fd12:3456:789a:c::9]:47998", "LAN-V6"),
            ("100.64.16.1:47998", "TAILSCALE"),
        ] {
            assert_eq!(classify_path_with_zerotier(addr.parse().unwrap(), &v4, &v6), label);
        }
        assert!(is_overlay_path("ZEROTIER"));
        assert!(is_overlay_path("TAILSCALE"));
        assert!(!is_overlay_path("LAN") && !is_overlay_path("DIRECT-V6"));
    }

    fn cancel_during_request<T: Send + 'static>(
        expected: PacketType,
        work: impl FnOnce(&UdpSocket, SocketAddr, &AtomicBool) -> T + Send + 'static,
    ) -> (T, Vec<u8>) {
        let host = UdpSocket::bind("[::1]:0").unwrap();
        host.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let peer = host.local_addr().unwrap();
        let socket = UdpSocket::bind("[::1]:0").unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_worker = Arc::clone(&cancel);
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let result = work(&socket, peer, &cancel_worker);
            tx.send((result, socket.read_timeout().unwrap())).unwrap();
        });
        let mut buf = [0; 512];
        let (n, _) = host.recv_from(&mut buf).unwrap();
        let (ptype, _, body) = parse_header(&buf[..n]).unwrap();
        assert_eq!(ptype, expected);
        let now = Instant::now();
        cancel.store(true, Ordering::Relaxed);
        let (result, read_timeout) = rx.recv_timeout(Duration::from_millis(100)).unwrap();
        assert!(now.elapsed() < Duration::from_millis(100));
        assert_eq!(read_timeout, None);
        thread.join().unwrap();
        (result, body.to_vec())
    }

    #[test]
    fn endpoint_race_cancels_during_a_silent_probe() {
        let (result, _) = cancel_during_request(PacketType::Ping, |socket, peer, cancel| {
            race_endpoints_discovering_cancellable(socket, &[peer], cancel)
        });
        assert_eq!(result.unwrap_err().to_string(), "Request cancelled");
    }

    #[test]
    fn fetch_app_list_cancels_during_a_silent_request() {
        let (result, _) = cancel_during_request(PacketType::AppListReq, |socket, peer, cancel| {
            fetch_app_list_cancellable(socket, peer, "test-psk", cancel)
        });
        assert_eq!(result.err().unwrap().to_string(), "Request cancelled");
    }

    #[test]
    fn launch_cancels_during_a_silent_request() {
        let (result, _) = cancel_during_request(PacketType::LaunchApp, |socket, peer, cancel| {
            launch_remote_app_cancellable(socket, peer, "test-psk", 724, cancel)
        });
        assert!(matches!(result, Err(LaunchError::Cancelled)));
    }

    #[test]
    fn handshake_sends_probe_rtt_and_cancels_during_a_silent_request() {
        let (result, body) = cancel_during_request(PacketType::Hello, |socket, peer, cancel| {
            handshake_cancellable(socket, peer, "test-psk", 1920, 1080, 60, VideoCodec::Hevc, 65_000, Some(20_000), cancel)
        });
        assert_eq!(decode_hello_with_rtt(&body).unwrap().1, Some(20_000));
        assert_eq!(result.err().unwrap().to_string(), "Request cancelled");
    }

    #[test]
    fn launch_distinguishes_a_rejected_request_from_a_timeout() {
        let host = UdpSocket::bind("[::1]:0").unwrap();
        host.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let peer = host.local_addr().unwrap();
        let responder = std::thread::spawn(move || {
            let mut buf = [0; 512];
            let (n, from) = host.recv_from(&mut buf).unwrap();
            let (ptype, _, body) = parse_header(&buf[..n]).unwrap();
            assert_eq!(ptype, PacketType::LaunchApp);
            let (app_id, nonce, _) = decode_launch_app(body).unwrap();
            let tag = handshake_tag("test-psk", "LAUNCH_ACK", &nonce, &app_id.to_le_bytes());
            let reply = encode_launch_app_ack(app_id, false, &nonce, &tag, "Steam is offline");
            host.send_to(&reply, from).unwrap();
            host
        });
        let socket = UdpSocket::bind("[::1]:0").unwrap();
        let cancel = AtomicBool::new(false);
        let result = launch_remote_app_cancellable(&socket, peer, "test-psk", 724, &cancel);
        assert!(matches!(result, Err(LaunchError::Rejected(reason)) if reason == "Steam is offline"));
        let _silent_host = responder.join().unwrap();
        assert!(matches!(
            launch_remote_app_cancellable(&socket, peer, "test-psk", 724, &cancel),
            Err(LaunchError::TimedOut(_))
        ));
    }

    #[test]
    fn cover_cache_uses_sanitized_stable_host_identity() {
        let path = cover_cache_path(Some("../AB-cd/1234"), 724);
        assert!(path.ends_with("abcd1234_724.jpg"));
        assert_eq!(path, cover_cache_path(Some("abcd1234"), 724));
        assert_ne!(path, cover_cache_path(Some("abcd1235"), 724));
        assert!(cover_cache_path(None, 724).ends_with("default_724.jpg"));
        assert_eq!(cover_cache_path(Some("../"), 724), cover_cache_path(None, 724));
    }

    #[test]
    fn cover_queue_prioritizes_visible_games_on_both_paths() {
        let mut queue = CoverQueue {
            priority: vec![4, 3],
            cached: [1, 3].into(),
            missing: [2, 4].into(),
        };
        queue.reorder();
        assert_eq!(queue.next(false), Some(4));
        assert_eq!(queue.next(true), Some(3));
        assert_eq!(queue.next(false), Some(2));
        assert_eq!(queue.next(false), Some(1));
        assert_eq!(queue.next(true), None);
    }

    #[test]
    fn only_authenticated_disconnect_from_active_peer_ends_receive_loop() {
        let host = UdpSocket::bind("[::1]:0").unwrap();
        let stranger = UdpSocket::bind("[::1]:0").unwrap();
        let client = UdpSocket::bind("[::1]:0").unwrap();
        client.set_read_timeout(Some(Duration::from_millis(2))).unwrap();
        let addr = client.local_addr().unwrap();
        let stats = Arc::new(Mutex::new(TelemetryStats { connected: true, ..Default::default() }));
        let (tx, audio) = std::sync::mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let worker = run_recv_loop_auth(
            Arc::new(client), shared_peer(host.local_addr().unwrap()), vec![],
            42, "key".into(), [1; 16], [2; 16], VideoCodec::Hevc, |_, _| {},
            move |seq, _, _, _| tx.send(seq).unwrap(), |_, _, _| {}, stats.clone(), stop.clone(),
        );
        let valid = encode_disconnect_auth(42, "key", &[1; 16], &[2; 16]);
        stranger.send_to(&valid, addr).unwrap();
        host.send_to(&encode_disconnect(42), addr).unwrap();
        host.send_to(&encode_disconnect_auth(42, "key", &[1; 16], &[3; 16]), addr).unwrap();
        host.send_to(&encode_disconnect_auth(43, "key", &[1; 16], &[2; 16]), addr).unwrap();
        host.send_to(&encode_audio_frame(42, 7, 0, &[1]), addr).unwrap();
        assert_eq!(audio.recv_timeout(Duration::from_secs(1)), Ok(7));
        host.send_to(&valid, addr).unwrap();
        let ended = audio.recv_timeout(Duration::from_secs(1));
        stop.store(true, Ordering::Relaxed);
        worker.join().unwrap();
        assert_eq!(ended, Err(std::sync::mpsc::RecvTimeoutError::Disconnected));
        let st = stats.lock().unwrap();
        assert!(st.host_disconnected && !st.connected);
    }

    #[test]
    fn host_disconnect_requires_active_session_mac() {
        let nonces = ([1; 16], [2; 16]);
        let packet = encode_disconnect_auth(42, "key", &nonces.0, &nonces.1);
        let (_, _, tag) = parse_header(&packet).unwrap();
        assert!(valid_disconnect(tag, 42, "key", Some(&nonces)));
        assert!(!valid_disconnect(tag, 43, "key", Some(&nonces)));
        assert!(!valid_disconnect(tag, 42, "wrong", Some(&nonces)));
        assert!(!valid_disconnect(tag, 42, "key", Some(&([3; 16], nonces.1))));
        assert!(!valid_disconnect(tag, 42, "key", Some(&(nonces.0, [3; 16]))));
        assert!(!valid_disconnect(&[], 42, "key", Some(&nonces)));
        assert!(!valid_disconnect(&tag[..15], 42, "key", Some(&nonces)));
        assert!(valid_disconnect(&[], 42, "key", None));
    }

    struct MigrationHost {
        old: UdpSocket,
        candidate: UdpSocket,
        client: SocketAddr,
        active_peer: Arc<Mutex<SocketAddr>>,
        audio: std::sync::mpsc::Receiver<u32>,
        stop: Arc<AtomicBool>,
        worker: Option<std::thread::JoinHandle<()>>,
    }

    impl MigrationHost {
        const SID: u32 = 42;
        const KEY: &str = "test-psk";

        fn new() -> Self {
            Self::with_backup(None)
        }

        fn with_backup(backup: Option<SocketAddr>) -> Self {
            let old = UdpSocket::bind("[::1]:0").unwrap();
            let candidate = UdpSocket::bind("[::1]:0").unwrap();
            candidate.set_read_timeout(Some(Duration::from_millis(350))).unwrap();
            let client = UdpSocket::bind("[::1]:0").unwrap();
            client.set_read_timeout(Some(Duration::from_millis(2))).unwrap();
            let addr = client.local_addr().unwrap();
            let active_peer = shared_peer(old.local_addr().unwrap());
            let (audio_tx, audio) = std::sync::mpsc::channel();
            let stop = Arc::new(AtomicBool::new(false));
            let mut candidates = vec![candidate.local_addr().unwrap()];
            candidates.extend(backup);
            let worker = run_recv_loop_with_path(
                Arc::new(client), Arc::clone(&active_peer), candidates,
                Self::SID, Self::KEY.into(), None, VideoCodec::Hevc, |_, _| {},
                move |seq, _, _, _| { let _ = audio_tx.send(seq); },
                |_, _, _| {}, Arc::default(), Arc::clone(&stop), "ZEROTIER",
            );
            Self { old, candidate, client: addr, active_peer, audio, stop, worker: Some(worker) }
        }

        fn begin(&self) -> u64 {
            self.candidate.send_to(&encode_pong_with_endpoints(0, 0, &[]), self.client).unwrap();
            self.next_migration_ping()
        }

        fn next_migration_ping(&self) -> u64 {
            Self::recv_migration_ping(&self.candidate)
        }

        fn recv_migration_ping(socket: &UdpSocket) -> u64 {
            let mut buf = [0; 512];
            let (len, _) = socket.recv_from(&mut buf).unwrap();
            let (ptype, sid, body) = parse_header(&buf[..len]).unwrap();
            assert_eq!((ptype, sid), (PacketType::Ping, Self::SID));
            let (ts, flags, tag) = decode_ping_ex(body).unwrap();
            assert_eq!(flags, PING_FLAG_MIGRATE);
            assert!(verify_ping_migrate(Self::KEY, sid, ts, flags, &tag.unwrap()));
            ts
        }

        fn pong(&self, ts: u64, flags: u8) {
            self.candidate.send_to(&encode_pong_with_flags(Self::SID, ts, 600, flags), self.client).unwrap();
        }

        fn send_audio(&self, from: &UdpSocket, seq: u32) {
            from.send_to(&encode_audio_frame(Self::SID, seq, 0, &[1, 2, 3]), self.client).unwrap();
        }

        fn expect_audio(&self, seq: u32) {
            assert_eq!(self.audio.recv_timeout(Duration::from_millis(250)).unwrap(), seq);
        }

        fn expect_peer(&self, socket: &UdpSocket) {
            assert_eq!(*self.active_peer.lock().unwrap(), socket.local_addr().unwrap());
        }
    }

    impl Drop for MigrationHost {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            self.worker.take().unwrap().join().unwrap();
        }
    }

    #[test]
    fn early_migration_pong_keeps_the_old_path_and_retries() {
        let host = MigrationHost::new();
        let first = host.begin();
        host.pong(first, 0);
        host.send_audio(&host.old, 1);
        host.expect_audio(1);
        let retry = host.next_migration_ping();
        assert!(retry >= first + 100_000);
        host.pong(first, PONG_FLAG_ROUTE_ACTIVE);
        host.send_audio(&host.old, 2);
        host.expect_audio(2);
        host.expect_peer(&host.old);
        host.pong(retry, PONG_FLAG_ROUTE_ACTIVE);
        host.send_audio(&host.candidate, 3);
        host.expect_audio(3);
        host.expect_peer(&host.candidate);
    }

    #[test]
    fn live_failover_ignores_inactive_and_stale_backup_pongs_in_either_order() {
        for active_first in [false, true] {
            let active = UdpSocket::bind("[::1]:0").unwrap();
            active.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let host = MigrationHost::with_backup(Some(active.local_addr().unwrap()));
            host.candidate.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let stale_ts = host.next_migration_ping();
            host.pong(stale_ts, 0);
            let active_ts = MigrationHost::recv_migration_ping(&active);
            assert!(active_ts > stale_ts);

            let pong = |from: &UdpSocket, ts, flags| {
                let packet = encode_pong_with_flags(MigrationHost::SID, ts, 600, flags);
                from.send_to(&packet, host.client).unwrap();
            };
            pong(&active, stale_ts, PONG_FLAG_ROUTE_ACTIVE);
            pong(&active, active_ts, 0);
            pong(&host.candidate, stale_ts, PONG_FLAG_ROUTE_ACTIVE);
            host.send_audio(&host.old, 1);
            host.expect_audio(1);
            host.expect_peer(&host.old);

            if active_first {
                pong(&active, active_ts, PONG_FLAG_ROUTE_ACTIVE);
                pong(&host.candidate, active_ts, 0);
            } else {
                pong(&host.candidate, active_ts, 0);
                pong(&active, active_ts, PONG_FLAG_ROUTE_ACTIVE);
            }
            host.send_audio(&active, 2);
            host.expect_audio(2);
            host.expect_peer(&active);
        }
    }

    #[test]
    fn route_active_pong_switches_and_drains_old_media_for_700_ms() {
        let host = MigrationHost::new();
        let ts = host.begin();
        host.pong(ts, PONG_FLAG_ROUTE_ACTIVE);
        host.send_audio(&host.candidate, 1);
        host.expect_audio(1);
        host.expect_peer(&host.candidate);

        host.send_audio(&host.old, 2);
        host.expect_audio(2);
        std::thread::sleep(Duration::from_millis(710));
        host.send_audio(&host.candidate, 3);
        host.expect_audio(3);
        host.send_audio(&host.old, 4);
        host.send_audio(&host.candidate, 5);
        host.expect_audio(5);
        host.expect_peer(&host.candidate);
    }

    #[test]
    fn candidate_media_can_confirm_migration_before_pong() {
        let host = MigrationHost::new();
        host.begin();
        host.send_audio(&host.candidate, 1);
        host.expect_audio(1);
        host.expect_peer(&host.candidate);
    }

    #[test]
    fn unconfirmed_migration_expires_on_the_old_path() {
        let host = MigrationHost::new();
        let ts = host.begin();
        // Keep the primary live so this exercises explicit timeout independently of silent-path failover.
        for seq in 1..=3 {
            std::thread::sleep(Duration::from_millis(510));
            host.send_audio(&host.old, seq);
            host.expect_audio(seq);
        }
        host.pong(ts, PONG_FLAG_ROUTE_ACTIVE);
        host.send_audio(&host.old, 4);
        host.expect_audio(4);
        host.expect_peer(&host.old);
        // Discard packets queued before the previous migration expired. A fresh probe can start another.
        host.candidate.set_nonblocking(true).unwrap();
        let mut buf = [0; 512];
        while host.candidate.recv_from(&mut buf).is_ok() {}
        host.candidate.set_nonblocking(false).unwrap();
        assert!(host.begin() >= ts + PendingMigration::TIMEOUT.as_micros() as u64);
    }


    #[test]
    fn disconnect_goes_out_twice_only_on_wifi_or_lossy_links() {
        const SESSION: u32 = 0xD15C_0123;
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
        // Sent per link: (rtt_ms, loss_pct) and how many goodbyes the host should see.
        for (rtt_ms, loss_pct, expected) in [(0.5, 0.0, 1), (2.0, 0.3, 1), (5.0, 0.0, 2), (0.5, 1.0, 2)] {
            let stats = Arc::new(Mutex::new(TelemetryStats { rtt_ms, loss_pct, ..Default::default() }));
            let sender = InputSender::new(
                Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap()),
                Arc::new(Mutex::new(rx.local_addr().unwrap())),
                SESSION,
                "test-psk",
                &[1; 16],
                &[2; 16],
                stats,
            );
            sender.send_disconnect();
            let mut got = Vec::new();
            let mut buf = [0u8; 256];
            while let Ok((n, _)) = rx.recv_from(&mut buf) {
                got.push(buf[..n].to_vec());
            }
            assert_eq!(got.len(), expected, "rtt {rtt_ms} ms, loss {loss_pct}%");
            for pkt in &got {
                assert_eq!(pkt, &got[0], "the repeat is the same packet");
                let (ptype, session, body) = parse_header(pkt).unwrap();
                assert_eq!(ptype, PacketType::Disconnect);
                assert_eq!(session, SESSION);
                let tag = decode_disconnect_tag(body).unwrap().expect("authenticated tag");
                assert!(streamdeck_proto::crypto::verify_session_control_tag(
                    "test-psk",
                    "DISCONNECT",
                    SESSION,
                    &[1; 16],
                    &[2; 16],
                    b"",
                    &tag,
                ));
            }
        }
    }

    #[test]
    fn input_stops_at_the_last_sequence_number_instead_of_reusing_one() {
        const SESSION: u32 = 0x5E00_0001;
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
        let stats = Arc::new(Mutex::new(TelemetryStats::default()));
        let mut sender = InputSender::new(
            Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap()),
            Arc::new(Mutex::new(rx.local_addr().unwrap())),
            SESSION,
            "test-psk",
            &[1; 16],
            &[2; 16],
            stats,
        );
        let host = InputCipher::new_with_nonces("test-psk", SESSION, Some(&[1; 16]), Some(&[2; 16]));
        let key = InputEvent::Key { linux_keycode: 30, pressed: true };
        let received = || {
            let mut seqs = Vec::new();
            let mut buf = [0u8; 256];
            while let Ok((n, _)) = rx.recv_from(&mut buf) {
                let (ptype, session, body) = parse_header(&buf[..n]).unwrap();
                assert_eq!((ptype, session), (PacketType::InputEncrypted, SESSION));
                let (seq, ct) = decode_input_encrypted(body).unwrap();
                let plain = host.open(seq, SESSION, ct).unwrap();
                assert_eq!(InputEvent::decode(&plain).unwrap(), key);
                seqs.push(seq);
            }
            seqs
        };
        sender.send_input(key, false);
        assert_eq!(received(), [1]);
        sender.seq = u32::MAX - 1;
        sender.send_input(key, false);
        sender.send_input(key, false);
        assert_eq!(received(), [u32::MAX - 1, u32::MAX], "the last number is still used");
        // Neither 0 nor a new lap from 1: nothing goes out any more.
        for _ in 0..3 {
            sender.send_input(key, false);
        }
        assert_eq!(received(), Vec::<u32>::new());
        assert_eq!(sender.seq, 0);
    }

    #[test]
    fn slab_budget_caps_one_frame_and_all_frames_together() {
        assert!(slab_fits(MAX_INFLIGHT_SLAB_BYTES, 0), "a frame of exactly the per-frame budget fits");
        assert!(!slab_fits(MAX_INFLIGHT_SLAB_BYTES + 1, 0), "one byte over the per-frame budget");
        // The largest slab a header can ask for: 4096 data + 2048 parity shards of a full payload.
        assert!(!slab_fits((4096 + 2048) * streamdeck_proto::MAX_SHARD_PAYLOAD, 0));

        let frame = MAX_INFLIGHT_SLAB_BYTES;
        let mut in_flight = 0;
        let mut started = 0;
        while slab_fits(frame, in_flight) {
            in_flight += frame;
            started += 1;
        }
        assert_eq!(started, MAX_TOTAL_INFLIGHT_SLAB_BYTES / frame);
        assert_eq!(in_flight, MAX_TOTAL_INFLIGHT_SLAB_BYTES);
        assert!(!slab_fits(1, in_flight), "a full budget takes no new frame, however small");
        assert!(slab_fits(1, in_flight - 1), "exactly the total budget fits");
        assert!(!slab_fits(1, usize::MAX), "no overflow on absurd totals");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn batch_receiver_reuses_its_headers_across_batches() {
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
        let to = rx.local_addr().unwrap();
        let senders = [UdpSocket::bind("127.0.0.1:0").unwrap(), UdpSocket::bind("127.0.0.1:0").unwrap()];
        let mut batch = BatchReceiver::new();
        let mut next = 0u32;
        // Differing sizes, so a length left over from an earlier batch would show; 40 is more than one batch.
        for count in [5usize, 1, 12, 0, 40, 3] {
            let mut sent = Vec::new();
            for _ in 0..count {
                let from = &senders[(next as usize) % senders.len()];
                let payload: Vec<u8> = next.to_le_bytes().repeat(1 + (next as usize * 7) % 300);
                from.send_to(&payload, to).unwrap();
                sent.push((payload, from.local_addr().unwrap()));
                next += 1;
            }
            let mut got = Vec::new();
            loop {
                let n = batch.recv_batch(&rx);
                assert!(n <= BatchReceiver::BATCH);
                if n == 0 {
                    break;
                }
                for idx in 0..n {
                    let (bytes, from) = batch.packet(idx).expect("a received packet has an address");
                    got.push((bytes.to_vec(), from));
                }
            }
            assert_eq!(got, sent, "batch of {count}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn requests_go_out_marked_for_wifi_priority() {
        let sock = create_dual_stack_client_socket().unwrap();
        let sock = socket2::SockRef::from(&sock);
        assert_eq!(sock.tos().unwrap(), 34 << 2, "IPv4");
        assert_eq!(sock.tclass_v6().unwrap(), 34 << 2, "IPv6");
    }

    #[test]
    fn loss_tracker_handles_reordering_without_false_loss() {
        let mut lt = LossTracker::new();
        // Establish high packet rate (~150 pkts/window -> horizon adapts to 150)
        for seq in 1..=200 {
            lt.record(seq);
        }
        assert_eq!(lt.take_loss_permille(), 0);

        // Deliver 201..=350 while skipping seq 210..215, then deliver 210..215 late (within 150-pkt horizon!)
        for seq in 201..=340 {
            if !(210..=215).contains(&seq) {
                lt.record(seq);
            }
        }
        for seq in 210..=215 {
            lt.record(seq);
        }
        // Advance past them so they are all evaluated
        for seq in 341..=500 {
            lt.record(seq);
        }
        assert_eq!(lt.take_loss_permille(), 0);
    }

    #[test]
    fn loss_tracker_counts_exact_loss_once_per_seq() {
        let mut lt = LossTracker::new();
        // Drop exactly 10 out of 100 packets (10% = 100 permille)
        for seq in 1..=300 {
            if seq > 100 && seq <= 200 && seq % 10 == 0 {
                continue;
            }
            lt.record(seq);
        }
        let pm = lt.take_loss_permille();
        // 10 lost out of ~236 evaluated packets (~42 permille)
        assert!(pm > 25 && pm < 65, "unexpected loss permille: {pm}");
        // After 7 clean ticks (~140ms rolling window), loss returns to 0
        for tick in 0..7u32 {
            let base = 301 + tick * 60;
            for seq in base..base + 60 {
                lt.record(seq);
            }
            let _ = lt.take_loss_permille();
        }
        assert_eq!(lt.take_loss_permille(), 0);
    }

    #[test]
    fn owd_queue_tracker_measures_buildup_and_handles_u32_wrap() {
        let t0 = Instant::now();
        let mut owd = OwdQueueTracker::new(t0);
        // Simulate host send_time_us right near u32::MAX wraparound!
        let base_send = u32::MAX - 50_000;
        let q0 = owd.observe(base_send, t0);
        assert_eq!(q0, 0);

        // Clean packet 100ms later (wraps across u32::MAX cleanly!)
        let q1 = owd.observe(base_send.wrapping_add(100_000), t0 + Duration::from_millis(100));
        assert!(q1 < 500, "clean packet should have ~0 queue, got {q1}");

        // Congested packet sent 110ms after start, arriving 145ms after start -> 35ms queue buildup!
        let q2 = owd.observe(
            base_send.wrapping_add(110_000),
            t0 + Duration::from_millis(145),
        );
        assert!(
            (34_000..=36_000).contains(&q2),
            "expected ~35ms queue, got {q2}"
        );
    }

    /// Plays the host: frames go to a real receive loop over loopback.
    struct FakeHost {
        socket: UdpSocket,
        client: SocketAddr,
        fec: FecCodecCache,
        start: Instant,
        seq: u32,
        frame: u32,
        stop: Arc<AtomicBool>,
        stats: Arc<Mutex<TelemetryStats>>,
        delivered: Arc<Mutex<Vec<(u32, Instant)>>>,
        rx: Option<std::thread::JoinHandle<()>>,
    }

    impl FakeHost {
        const SESSION: u32 = 7;

        fn new() -> Self {
            let socket = UdpSocket::bind("[::1]:0").unwrap();
            socket.set_nonblocking(true).unwrap();
            let client = UdpSocket::bind("[::1]:0").unwrap();
            client.set_read_timeout(Some(Duration::from_millis(1))).unwrap();
            let addr = client.local_addr().unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let stats = Arc::new(Mutex::new(TelemetryStats::default()));
            let delivered = Arc::new(Mutex::new(Vec::new()));
            let log = delivered.clone();
            let rx = run_recv_loop(
                Arc::new(client),
                shared_peer(socket.local_addr().unwrap()),
                Vec::new(),
                Self::SESSION,
                "test-psk".into(),
                VideoCodec::Hevc,
                move |_, meta| log.lock().unwrap().push((meta.frame_id, Instant::now())),
                |_, _, _, _| {},
                |_, _, _| {},
                stats.clone(),
                stop.clone(),
            );
            Self {
                socket,
                client: addr,
                fec: FecCodecCache::new(),
                start: Instant::now(),
                seq: 1,
                frame: 1,
                stop,
                stats,
                delivered,
                rx: Some(rx),
            }
        }

        /// The packets of the next frame, stamped with the time they leave the host.
        fn encode(&mut self, keyframe: bool) -> Vec<Vec<u8>> {
            let data = vec![self.frame as u8; 12_000];
            let (k, p, shards) = self.fec.encode_frame(&data, 1).unwrap();
            let packets = shards
                .iter()
                .enumerate()
                .map(|(i, shard)| {
                    let hdr = VideoShardHeader {
                        frame_id: self.frame,
                        packet_seq: self.seq + i as u32,
                        send_time_us: self.start.elapsed().as_micros() as u32,
                        frame_len: data.len() as u32,
                        shard_idx: i as u16,
                        data_shards: k,
                        parity_shards: p,
                        flags: if keyframe { VIDEO_FLAG_KEYFRAME } else { 0 },
                    };
                    encode_video_shard(Self::SESSION, &hdr, shard)
                })
                .collect();
            self.seq += shards.len() as u32;
            self.frame += 1;
            packets
        }

        fn send(&self, packets: &[Vec<u8>]) {
            for p in packets {
                self.socket.send_to(p, self.client).unwrap();
            }
        }

        /// Streams `n` complete frames at about 90 fps.
        fn stream(&mut self, n: usize) {
            for _ in 0..n {
                let frame = self.encode(false);
                self.send(&frame);
                std::thread::sleep(Duration::from_millis(11));
            }
        }

        /// Requests that reached the host since the last call: (keyframes, resends).
        fn requests(&self) -> (usize, usize) {
            let mut buf = [0u8; 2048];
            let mut seen = (0, 0);
            while let Ok(n) = self.socket.recv(&mut buf) {
                match parse_header(&buf[..n]) {
                    Ok((PacketType::KeyframeReq, ..)) => seen.0 += 1,
                    Ok((PacketType::Nack, ..)) => seen.1 += 1,
                    _ => {}
                }
            }
            seen
        }

        /// Answers the first Ping sent from now on at once, so the client measures a short path.
        fn answer_next_ping(&self) {
            let mut buf = [0u8; 2048];
            while self.socket.recv(&mut buf).is_ok() {}
            let started = Instant::now();
            loop {
                assert!(started.elapsed() < Duration::from_millis(500), "no Ping arrived");
                while let Ok(n) = self.socket.recv(&mut buf) {
                    if let Ok((PacketType::Ping, _, body)) = parse_header(&buf[..n]) {
                        let sent_us = decode_ping_pong(body).unwrap();
                        let pong = encode_pong(Self::SESSION, sent_us, 0);
                        self.socket.send_to(&pong, self.client).unwrap();
                        return;
                    }
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }

        fn delivered(&self) -> Vec<u32> {
            self.delivered.lock().unwrap().iter().map(|&(id, _)| id).collect()
        }
    }

    impl Drop for FakeHost {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            let _ = self.rx.take().unwrap().join();
        }
    }

    /// A router that leaves its channel to scan holds everything back for ~210 ms, three times in a row, and
    /// then delivers it. Nothing is lost, so nothing may be thrown away.
    #[test]
    fn a_silent_radio_does_not_cost_a_frame() {
        let mut host = FakeHost::new();
        let key = host.encode(true);
        host.send(&key);
        host.stream(20);
        host.requests();
        for _ in 0..3 {
            let cut = host.encode(false);
            host.send(&cut[..4]);
            std::thread::sleep(Duration::from_millis(5));
            let queued = host.encode(false);
            std::thread::sleep(Duration::from_millis(205));
            host.send(&cut[4..]);
            host.send(&queued);
            host.stream(2);
        }
        host.stream(5);
        assert_eq!(host.requests().0, 0, "asked for a keyframe although nothing was lost");
        assert_eq!(host.stats.lock().unwrap().frames_dropped, 0);
        assert_eq!(host.delivered(), (1..host.frame).collect::<Vec<_>>());
    }

    /// What really was lost in the silence is asked for again afterwards, and that is enough.
    #[test]
    fn packets_lost_in_a_silence_are_resent() {
        let mut host = FakeHost::new();
        let key = host.encode(true);
        host.send(&key);
        host.stream(20);
        host.requests();
        let cut = host.encode(false);
        host.send(&cut[..4]);
        std::thread::sleep(Duration::from_millis(210));
        assert_eq!(host.requests(), (0, 0), "requests sent into the silence");
        let started = Instant::now();
        loop {
            host.stream(1);
            let (keyframes, resends) = host.requests();
            assert_eq!(keyframes, 0, "gave up instead of asking for the missing packets");
            if resends > 0 {
                break;
            }
            assert!(started.elapsed() < Duration::from_millis(100), "missing packets not asked for");
        }
        host.send(&cut[4..]);
        host.stream(3);
        assert_eq!(host.delivered(), (1..host.frame).collect::<Vec<_>>());
    }

    #[test]
    fn a_paused_video_tail_is_requested_without_audio_or_another_pong() {
        let mut host = FakeHost::new();
        let key = host.encode(true);
        host.send(&key);
        host.answer_next_ping();
        let cut = host.encode(false);
        let (_, _, body) = parse_header(&cut[0]).unwrap();
        let (header, _) = decode_video_shard(body).unwrap();
        let missing = usize::from(header.data_shards) - 1;
        host.send(&cut[..missing]);

        let started = Instant::now();
        loop {
            let (keyframes, resends) = host.requests();
            assert_eq!(keyframes, 0);
            if resends > 0 {
                break;
            }
            assert!(started.elapsed() < Duration::from_millis(100), "tail NACK did not arrive");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// The game freezes for almost a second while the sound goes on: nothing is lost, so the next frame is shown.
    #[test]
    fn a_frozen_game_does_not_cost_a_keyframe() {
        let mut host = FakeHost::new();
        let key = host.encode(true);
        host.send(&key);
        host.stream(20);
        host.requests();
        for i in 0..90 {
            host.send(&[encode_audio_frame(FakeHost::SESSION, i, 0, &[0; 100])]);
            std::thread::sleep(Duration::from_millis(10));
        }
        host.stream(3);
        assert_eq!(host.requests().0, 0);
        assert_eq!(host.delivered(), (1..host.frame).collect::<Vec<_>>());
    }

    /// With packets still arriving, a frame that cannot be completed must not hold up the stream for long.
    #[test]
    fn a_frame_that_stays_incomplete_is_given_up_quickly() {
        let mut host = FakeHost::new();
        let key = host.encode(true);
        host.send(&key);
        host.stream(20);
        host.requests();
        let cut = host.encode(false);
        host.send(&cut[..4]);
        let started = Instant::now();
        while host.requests().0 == 0 {
            assert!(started.elapsed() < Duration::from_millis(250), "no keyframe requested");
            host.stream(1);
        }
        let key_id = host.frame;
        let key = host.encode(true);
        host.send(&key);
        host.stream(5);
        assert_eq!(*host.delivered().last().unwrap(), host.frame - 1);
        assert!(host.delivered().contains(&key_id));
    }

    /// A Wi-Fi blackout makes `packet_seq` jump past the whole 256-packet bitmap. What was never seen in that
    /// jump is a discontinuity, not hundreds of measured losses, so the window must not read 100% loss.
    #[test]
    fn loss_tracker_blackout_jump_does_not_pin_100_percent_loss() {
        let mut lt = LossTracker::new();
        for seq in 1..=200 {
            lt.record(seq);
        }
        assert_eq!(lt.take_loss_permille(), 0);

        // The radio comes back 1,000 packets later and the stream carries on cleanly.
        for seq in 1_200..=1_260 {
            lt.record(seq);
        }
        let after_jump = lt.take_loss_permille();
        assert!(after_jump < 100, "blackout jump reported as {after_jump} permille loss");

        // Then a few sparse arrivals, each jumping past the bitmap again, with silent ticks between them.
        let mut seq = 1_260;
        for _ in 0..3 {
            seq += 300;
            lt.record(seq);
            let pm = lt.take_loss_permille();
            assert!(pm < 100, "sparse blackout arrival reported as {pm} permille loss");
            assert!(lt.take_loss_permille() < 100, "silent tick after a jump stayed at high loss");
        }

        // Real loss after the blackout is still measured.
        let base = seq + 1;
        for s in base..base + 300 {
            if s % 10 != 0 {
                lt.record(s);
            }
        }
        let pm = lt.take_loss_permille();
        assert!(pm > 25, "real 10% loss after a blackout went unmeasured: {pm}");
    }

    /// One Pong delayed by a stall drags the smoothed RTT far above the NACK cut-off, while the path itself
    /// is still short. Shards lost after that must still be asked for rather than turned into a keyframe.
    #[test]
    fn nacks_continue_after_transient_rtt_spike() {
        let mut host = FakeHost::new();
        let key = host.encode(true);
        host.send(&key);
        host.stream(20);
        host.answer_next_ping();
        host.stream(2);
        host.requests();

        // Pongs echoing the client's clock zero: as if answered after the whole session so far.
        let started = Instant::now();
        while host.stats.lock().unwrap().rtt_ms <= 200.0 {
            assert!(started.elapsed() < Duration::from_secs(3), "rtt never spiked");
            host.socket.send_to(&encode_pong(FakeHost::SESSION, 0, 0), host.client).unwrap();
            host.stream(1);
        }
        host.requests();

        let cut = host.encode(false);
        host.send(&cut[..4]);
        let started = Instant::now();
        loop {
            host.stream(1);
            let (keyframes, resends) = host.requests();
            assert_eq!(keyframes, 0, "gave up instead of asking for the missing packets");
            if resends > 0 {
                break;
            }
            assert!(started.elapsed() < Duration::from_millis(100), "no NACK after an RTT spike");
        }
        host.send(&cut[4..]);
        host.stream(3);
        assert_eq!(host.delivered(), (1..host.frame).collect::<Vec<_>>());
    }

    #[test]
    fn trackers_survive_i32_min_deltas_and_bracketed_ipv6_resolves() {
        let mut lt = LossTracker::new();
        lt.record(100);
        // Exact i32::MIN wrapping delta must not overflow-panic when negated.
        lt.record(100u32.wrapping_add(1u32 << 31));
        let _ = lt.take_loss_permille();

        let t0 = Instant::now();
        let mut owd = OwdQueueTracker::new(t0);
        let _ = owd.observe(1000, t0);
        let _ = owd.observe(
            1000u32.wrapping_add(1u32 << 31),
            t0 + Duration::from_millis(5),
        );

        let eps = resolve_endpoints(&["[::1]".to_string()], 47998);
        assert_eq!(eps.len(), 1);
        assert_eq!(eps[0].port(), 47998);
    }

    #[test]
    fn failover_switches_even_when_video_arrives_before_pong_and_stray_pong_cannot_hijack() {
        let primary = UdpSocket::bind("[::1]:0").unwrap();
        let backup = UdpSocket::bind("[::1]:0").unwrap();
        let attacker = UdpSocket::bind("[::1]:0").unwrap();
        let client = UdpSocket::bind("[::1]:0").unwrap();
        client
            .set_read_timeout(Some(Duration::from_millis(2)))
            .unwrap();
        let client_addr = client.local_addr().unwrap();
        let primary_addr = primary.local_addr().unwrap();
        let backup_addr = backup.local_addr().unwrap();

        let peer_shared = shared_peer(primary_addr);
        let stop = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(Mutex::new(TelemetryStats::default()));
        let rx = run_recv_loop(
            Arc::new(client),
            Arc::clone(&peer_shared),
            vec![primary_addr, backup_addr],
            99,
            "test-psk".into(),
            VideoCodec::Hevc,
            |_, _| {},
            |_, _, _, _| {},
            |_, _, _| {},
            Arc::clone(&stats),
            Arc::clone(&stop),
        );

        // Stray unauthenticated pkt_sid==0 Pong from an unknown peer must NOT hijack the session target.
        let spoof = streamdeck_proto::packet::encode_pong_with_endpoints(0, 0, &[]);
        attacker.send_to(&spoof, client_addr).unwrap();
        std::thread::sleep(Duration::from_millis(25));
        assert_eq!(*peer_shared.lock().unwrap(), to_v6_mapped(primary_addr));

        // Let primary go silent past the 650ms threshold, then send AudioFrame (not Pong) from backup!
        std::thread::sleep(Duration::from_millis(700));
        let audio = encode_audio_frame(99, 1, 0, &[1, 2, 3, 4]);
        backup.send_to(&audio, client_addr).unwrap();
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(
            *peer_shared.lock().unwrap(),
            to_v6_mapped(backup_addr),
            "uplink target must hot-swap to backup even if non-Pong arrives first"
        );

        stop.store(true, Ordering::Relaxed);
        let _ = rx.join();
    }

    #[test]
    fn ranked_handshake_falls_back_from_fast_probe_only_endpoint() {
        let fast = UdpSocket::bind("[::1]:0").unwrap();
        let healthy = UdpSocket::bind("[::1]:0").unwrap();
        let fast_addr = fast.local_addr().unwrap();
        let healthy_addr = healthy.local_addr().unwrap();
        let serve = |socket: UdpSocket, responds_to_hello| {
            socket.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
            std::thread::spawn(move || {
                let mut buf = [0; 512];
                let mut hellos = 0;
                loop {
                    let (len, peer) = socket.recv_from(&mut buf).unwrap();
                    let (ptype, _, body) = parse_header(&buf[..len]).unwrap();
                    match ptype {
                        PacketType::Ping => {
                            if responds_to_hello {
                                std::thread::sleep(Duration::from_millis(40));
                            }
                            let ts = decode_ping_pong(body).unwrap();
                            socket.send_to(&encode_pong_with_endpoints(0, ts, &[]), peer).unwrap();
                        }
                        PacketType::Hello => {
                            hellos += 1;
                            if responds_to_hello {
                                let hello = decode_hello(body).unwrap();
                                let nonce = [9; 16];
                                let mut extra = [0; 20];
                                extra[..4].copy_from_slice(&42u32.to_le_bytes());
                                extra[4..].copy_from_slice(&hello.nonce);
                                let welcome = WelcomePayload {
                                    session_id: 42,
                                    width: hello.width,
                                    height: hello.height,
                                    fps: hello.fps,
                                    codec: hello.preferred_codec,
                                    initial_bitrate_kbps: 10_000,
                                    nonce,
                                    auth_tag: handshake_tag("test-psk", "WELCOME", &nonce, &extra),
                                };
                                socket.send_to(&encode_welcome(&welcome), peer).unwrap();
                                return hellos;
                            }
                            if hellos == 2 {
                                return hellos;
                            }
                        }
                        _ => panic!("Unexpected packet {ptype:?}"),
                    }
                }
            })
        };
        let fast_worker = serve(fast, false);
        let healthy_worker = serve(healthy, true);
        let client = create_dual_stack_client_socket().unwrap();
        let cancel = AtomicBool::new(false);
        let failures = HandshakeFailures::default();
        let (mut ranked, _) =
            race_endpoints_ranked_cancellable(&client, &[fast_addr, healthy_addr], &cancel).unwrap();
        assert_eq!(ranked.iter().map(|&(peer, _)| peer).collect::<Vec<_>>(), [fast_addr, healthy_addr]);
        let ((peer, _), hs) = handshake_ranked_cancellable(
            &client, &ranked, &failures, "test-psk", 1920, 1080, 60, VideoCodec::Hevc, 65_000, &cancel,
        ).unwrap();
        assert_eq!(peer, healthy_addr);
        assert_eq!(hs.welcome.session_id, 42);
        assert_eq!(fast_worker.join().unwrap(), 2);
        assert_eq!(healthy_worker.join().unwrap(), 1);
        failures.deprioritize(&mut ranked);
        assert_eq!(ranked[0].0, healthy_addr);
    }

    #[test]
    fn race_endpoints_ignores_non_discovery_pongs() {
        let host = UdpSocket::bind("[::1]:0").unwrap();
        host.set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let host_addr = host.local_addr().unwrap();
        let client = create_dual_stack_client_socket().unwrap();

        let responder = std::thread::spawn(move || {
            let mut buf = [0u8; 512];
            if let Ok((n, from)) = host.recv_from(&mut buf)
                && let Ok((PacketType::Ping, 0, body)) = parse_header(&buf[..n])
                && let Ok(ts) = decode_ping_pong(body)
            {
                // First send a stray non-zero session Pong (must be ignored), then a valid discovery Pong (sid=0).
                let stray = encode_pong(42, ts, 90);
                let _ = host.send_to(&stray, from);
                std::thread::sleep(Duration::from_millis(5));
                let valid = encode_pong_with_endpoints(0, ts, &[]);
                let _ = host.send_to(&valid, from);
            }
        });

        let (picked, rtt) = race_endpoints(&client, &[host_addr]).unwrap();
        let _ = responder.join();
        assert_eq!(to_v6_mapped(picked), to_v6_mapped(host_addr));
        // Valid discovery Pong arrived after the 5ms sleep (proving the stray sid=42 Pong was ignored).
        assert!(
            rtt >= Duration::from_millis(4),
            "stray non-zero Pong was accepted: rtt={rtt:?}"
        );
    }

    #[test]
    fn discovered_endpoints_must_be_real_unicast_addresses() {
        let ok = |s: &str, lo: bool| is_valid_discovered_endpoint(s.parse().unwrap(), lo);
        assert!(ok("192.168.1.5:47998", false));
        assert!(ok("[::ffff:192.168.1.5]:47998", false));
        assert!(ok("[2001:db8::5]:47998", false));
        assert!(ok("100.101.102.103:47998", false));
        assert!(!ok("192.168.1.5:0", true), "port 0");
        assert!(!ok("0.0.0.0:47998", true), "unspecified");
        assert!(!ok("[::]:47998", true), "unspecified v6");
        assert!(!ok("224.0.0.1:47998", true), "multicast");
        assert!(!ok("[::ffff:239.1.2.3]:47998", true), "mapped multicast");
        assert!(!ok("[ff02::1]:47998", true), "multicast v6");
        assert!(!ok("255.255.255.255:47998", true), "broadcast");
        assert!(!ok("[::ffff:255.255.255.255]:47998", true), "mapped broadcast");
        // This machine only when the host was set up on it to begin with.
        for lo in ["127.0.0.1:47998", "[::ffff:127.0.0.1]:47998", "[::1]:47998"] {
            assert!(!ok(lo, false), "{lo}");
            assert!(ok(lo, true), "{lo}");
        }
    }

    #[test]
    fn discovered_endpoints_are_added_once_and_only_up_to_the_limit() {
        let mut probed = vec![to_v6_mapped("192.168.1.5:47998".parse().unwrap())];
        let advertised: Vec<SocketAddr> = ["192.168.1.5:47998", "255.255.255.255:47998", "10.0.0.2:47998"]
            .iter()
            .map(|s| s.parse().unwrap())
            .collect();
        let added = add_discovered_endpoints(&mut probed, advertised.clone(), false);
        assert_eq!(added, vec![to_v6_mapped("10.0.0.2:47998".parse().unwrap())]);
        assert_eq!(probed.len(), 2);
        assert!(add_discovered_endpoints(&mut probed, advertised, false).is_empty(), "added twice");

        let flood = (1..=200u16).map(|port| SocketAddr::from(([10, 0, 0, 3], port)));
        let added = add_discovered_endpoints(&mut probed, flood, false);
        assert_eq!(added.len(), MAX_PROBED_ENDPOINTS - 2);
        assert_eq!(probed.len(), MAX_PROBED_ENDPOINTS);
        let more = add_discovered_endpoints(&mut probed, ["10.0.0.4:47998".parse().unwrap()], false);
        assert!(more.is_empty() && probed.len() == MAX_PROBED_ENDPOINTS);
    }

    /// Runs `race_endpoints` against a host that first lets `forge` answer the client's first ping its own way
    /// (gets the socket to send from, the client and the ping's time), then answers itself 5 ms later.
    fn race_against_forged_reply(
        forge: impl FnOnce(&UdpSocket, SocketAddr, u64) + Send + 'static,
    ) -> (SocketAddr, SocketAddr, Duration) {
        let host = UdpSocket::bind("[::1]:0").unwrap();
        host.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
        let host_addr = host.local_addr().unwrap();
        let client = create_dual_stack_client_socket().unwrap();
        let responder = std::thread::spawn(move || {
            let mut buf = [0u8; 512];
            if let Ok((n, from)) = host.recv_from(&mut buf)
                && let Ok((PacketType::Ping, 0, body)) = parse_header(&buf[..n])
                && let Ok(ts) = decode_ping_pong(body)
            {
                forge(&host, from, ts);
                std::thread::sleep(Duration::from_millis(5));
                let _ = host.send_to(&encode_pong_with_endpoints(0, ts, &[]), from);
            }
        });
        let (picked, rtt) = race_endpoints(&client, &[host_addr]).unwrap();
        let _ = responder.join();
        (picked, host_addr, rtt)
    }

    #[test]
    fn race_endpoints_ignores_replies_from_addresses_it_did_not_ping() {
        let (picked, host_addr, rtt) = race_against_forged_reply(|_, client, ts| {
            let stranger = UdpSocket::bind("[::1]:0").unwrap();
            let _ = stranger.send_to(&encode_pong_with_endpoints(0, ts, &[]), client);
        });
        assert_eq!(to_v6_mapped(picked), to_v6_mapped(host_addr), "an unpinged address won the race");
        assert!(rtt >= Duration::from_millis(4), "the stranger's reply was timed: rtt={rtt:?}");
    }

    #[test]
    fn race_endpoints_ignores_replies_stamped_in_the_future() {
        let (picked, host_addr, rtt) = race_against_forged_reply(|host, client, _| {
            let _ = host.send_to(&encode_pong_with_endpoints(0, u64::MAX, &[]), client);
        });
        assert_eq!(to_v6_mapped(picked), to_v6_mapped(host_addr));
        assert!(rtt >= Duration::from_millis(4), "a reply from the future counted as zero RTT: rtt={rtt:?}");
    }

    #[test]
    fn race_endpoints_waits_for_slow_cold_start_reply() {
        // Simulate a cold Tailscale WireGuard handshake dropping the first two pings and answering wave 3.
        let host = UdpSocket::bind("[::1]:0").unwrap();
        host.set_read_timeout(Some(Duration::from_millis(1000))).unwrap();
        let host_addr = host.local_addr().unwrap();
        let client = create_dual_stack_client_socket().unwrap();
        let responder = std::thread::spawn(move || {
            let mut buf = [0u8; 512];
            let mut seen = 0u32;
            while let Ok((n, from)) = host.recv_from(&mut buf) {
                if let Ok((PacketType::Ping, 0, body)) = parse_header(&buf[..n])
                    && let Ok(ts) = decode_ping_pong(body)
                {
                    seen += 1;
                    if seen >= 3 {
                        let _ = host.send_to(&encode_pong_with_endpoints(0, ts, &[]), from);
                        break;
                    }
                }
            }
            seen
        });
        let (picked, _rtt) = race_endpoints(&client, &[host_addr]).unwrap();
        let seen = responder.join().unwrap();
        assert_eq!(to_v6_mapped(picked), to_v6_mapped(host_addr));
        assert!(seen >= 3, "expected at least 3 probe waves before answering, got {seen}");
    }

    #[test]
    fn parses_online_tailscale_peers_ipv4_first() {
        let json = r#"{
            "BackendState": "Running",
            "Peer": {
                "a": { "Online": true, "TailscaleIPs": ["100.84.178.10", "fd7a:115c:a1e0::4d30:b20b"] },
                "b": { "Online": false, "TailscaleIPs": ["100.81.60.43", "fd7a:115c:a1e0::b30:3c2c"] }
            }
        }"#;
        let peers = parse_tailscale_status_peers(json, 47998);
        assert_eq!(
            peers,
            vec![
                "100.84.178.10:47998".parse::<SocketAddr>().unwrap(),
                "[fd7a:115c:a1e0::4d30:b20b]:47998".parse::<SocketAddr>().unwrap(),
            ]
        );
        assert!(parse_tailscale_status_peers(r#"{"BackendState":"Stopped","Peer":{}}"#, 47998).is_empty());
        assert!(parse_tailscale_status_peers(r#"{"BackendState":"Running","Peer":null}"#, 47998).is_empty());
    }

    fn jpeg_of(width: u32, height: u32) -> Vec<u8> {
        let img = image::RgbImage::from_pixel(width, height, image::Rgb([10, 120, 240]));
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(std::io::Cursor::new(&mut out), 80)
            .encode_image(&img)
            .unwrap();
        out
    }

    #[test]
    fn covers_decode_only_within_their_size_limits() {
        let cover = decode_jpeg_to_rgb(7, &jpeg_of(200, 300)).expect("a real cover");
        assert_eq!((cover.app_id, cover.width, cover.height), (7, 200, 300));
        assert_eq!(cover.rgb.len(), 200 * 300 * 3);
        assert!(decode_jpeg_to_rgb(7, &jpeg_of(2048, 8)).is_some(), "the widest allowed");
        assert!(decode_jpeg_to_rgb(7, &jpeg_of(2049, 8)).is_none(), "too wide");
        assert!(decode_jpeg_to_rgb(7, &jpeg_of(8, 2049)).is_none(), "too tall");

        // A few hundred bytes whose header claims 65000x65000: 12 GB once decoded.
        let mut bomb = jpeg_of(16, 16);
        let sof = bomb.windows(2).position(|w| w == [0xFF, 0xC0]).expect("baseline frame header");
        bomb[sof + 5..sof + 9].copy_from_slice(&[0xFD, 0xE8, 0xFD, 0xE8]);
        assert!(decode_jpeg_to_rgb(7, &bomb).is_none());

        assert!(decode_jpeg_to_rgb(7, b"").is_none());
        assert!(decode_jpeg_to_rgb(7, b"not a jpeg at all").is_none());
        let truncated = jpeg_of(64, 64);
        assert!(decode_jpeg_to_rgb(7, &truncated[..truncated.len() / 3]).is_none());
    }

    /// One forged complete keyframe numbered far ahead used to be shown, and every real frame after it was then
    /// "already delivered".
    #[test]
    fn a_frame_id_far_ahead_does_not_freeze_the_stream() {
        let mut host = FakeHost::new();
        let key = host.encode(true);
        host.send(&key);
        host.stream(5);
        let next = host.frame;
        host.frame = u32::MAX - 1;
        let forged = host.encode(true);
        host.frame = next;
        host.send(&forged);
        host.stream(5);
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(host.delivered(), (1..host.frame).collect::<Vec<_>>());
    }

    /// Packets with the session's id from an address the client is not talking to are not the host's.
    #[test]
    fn media_from_another_address_is_ignored() {
        let mut host = FakeHost::new();
        let key = host.encode(true);
        host.send(&key);
        host.stream(5);
        let next = host.frame;
        let forged = host.encode(true);
        let stranger = UdpSocket::bind("[::1]:0").unwrap();
        for p in &forged {
            stranger.send_to(p, host.client).unwrap();
        }
        std::thread::sleep(Duration::from_millis(20));
        assert!(!host.delivered().contains(&next), "a stranger's frame was shown");
        host.frame = next;
        host.stream(5);
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(host.delivered(), (1..host.frame).collect::<Vec<_>>());
    }

    fn settings_reply(nonce: [u8; 16], web: bool, virtual_display: bool, challenge: u8) -> SettingsReply {
        SettingsReply {
            nonce,
            web,
            virtual_display,
            failed: false,
            stale: false,
            challenge: [challenge; 16],
            reason: String::new(),
        }
    }

    #[test]
    fn settings_are_read_at_once_and_a_silent_host_breaks_nothing() {
        let t0 = Instant::now();
        let mut ex = SettingsExchange::new(t0);
        let (first, none) = ex.poll(t0);
        let first = first.expect("a read goes out at once");
        assert_eq!((first.action, first.challenge, none), (SettingsAction::Get, [0; 16], None));
        assert_eq!(ex.poll(t0 + Duration::from_millis(100)), (None, None));
        // Retries, each with a fresh nonce, then silence: no event, so the launcher keeps showing `?`.
        let mut nonces = vec![first.nonce];
        let mut t = t0;
        for _ in 1..SETTINGS_ATTEMPTS {
            t += SETTINGS_ATTEMPT_GAP;
            let (retry, event) = ex.poll(t);
            let retry = retry.expect("an attempt");
            assert!(event.is_none() && !nonces.contains(&retry.nonce));
            nonces.push(retry.nonce);
        }
        t += SETTINGS_ATTEMPT_GAP;
        assert_eq!(ex.poll(t), (None, None));
        assert_eq!(ex.poll(t + SETTINGS_READ_EVERY - Duration::from_millis(1)), (None, None));
        assert_eq!(ex.poll(t + SETTINGS_READ_EVERY).0.map(|r| r.action), Some(SettingsAction::Get));
    }

    #[test]
    fn a_change_waits_for_the_challenge_of_a_read() {
        let t0 = Instant::now();
        let mut ex = SettingsExchange::new(t0);
        ex.want(SettingsAction::Web(false), t0);
        let read = ex.poll(t0).0.unwrap();
        assert_eq!(read.action, SettingsAction::Get);
        // A late reply to the first attempt still counts; one with a nonce never sent does not.
        let t1 = t0 + SETTINGS_ATTEMPT_GAP;
        assert!(ex.poll(t1).0.is_some());
        assert!(ex.on_reply(&settings_reply([0xAB; 16], false, false, 1), t1).is_empty());
        let events = ex.on_reply(&settings_reply(read.nonce, true, false, 7), t1);
        assert_eq!(events, vec![SettingsEvent::State { web: true, virtual_display: false }]);
        let change = ex.poll(t1).0.unwrap();
        assert_eq!((change.action, change.challenge), (SettingsAction::Web(false), [7; 16]));
        let applied = ex.on_reply(&settings_reply(change.nonce, false, false, 8), t1);
        assert_eq!(applied.last(), Some(&SettingsEvent::Applied(SettingsAction::Web(false))));
        // Nothing more until the next periodic read.
        assert_eq!(ex.poll(t1 + Duration::from_secs(1)), (None, None));
        assert!(ex.on_reply(&settings_reply(change.nonce, true, true, 9), t1).is_empty(), "answered twice");
    }

    #[test]
    fn a_failed_change_carries_the_reason_and_a_stale_one_is_asked_again_once() {
        let t0 = Instant::now();
        let mut ex = SettingsExchange::new(t0);
        let read = ex.poll(t0).0.unwrap();
        ex.on_reply(&settings_reply(read.nonce, false, false, 1), t0);

        ex.want(SettingsAction::Web(true), t0);
        let change = ex.poll(t0).0.unwrap();
        let failed = SettingsReply { failed: true, reason: "port taken".into(), ..settings_reply(change.nonce, false, false, 2) };
        assert_eq!(
            ex.on_reply(&failed, t0),
            vec![
                SettingsEvent::State { web: false, virtual_display: false },
                SettingsEvent::Failed(SettingsAction::Web(true), "port taken".into())
            ]
        );

        ex.want(SettingsAction::Virtual(true), t0);
        let change = ex.poll(t0).0.unwrap();
        let stale = |nonce, challenge| SettingsReply {
            failed: true,
            stale: true,
            reason: "expired".into(),
            ..settings_reply(nonce, false, false, challenge)
        };
        assert_eq!(ex.on_reply(&stale(change.nonce, 3), t0).len(), 1, "only the state, no failure yet");
        let again = ex.poll(t0).0.expect("asked again at once");
        assert_eq!((again.action, again.challenge), (SettingsAction::Virtual(true), [3; 16]));
        assert_ne!(again.nonce, change.nonce);
        // Stale a second time: given up with the reason.
        let events = ex.on_reply(&stale(again.nonce, 4), t0);
        assert_eq!(events.last(), Some(&SettingsEvent::Failed(SettingsAction::Virtual(true), "expired".into())));
    }

    #[test]
    fn reads_carry_a_fresh_challenge_and_an_old_one_is_read_again_before_a_change() {
        let t0 = Instant::now();
        let mut ex = SettingsExchange::new(t0);
        let read = ex.poll(t0).0.unwrap();
        ex.on_reply(&settings_reply(read.nonce, false, false, 5), t0);
        let t1 = t0 + SETTINGS_READ_EVERY;
        let again = ex.poll(t1).0.expect("the periodic read");
        assert_eq!((again.action, again.challenge), (SettingsAction::Get, [5; 16]));
        ex.on_reply(&settings_reply(again.nonce, false, false, 6), t1);
        // Past its freshness the challenge is not sent: a read goes without it, a change waits for that read.
        let t2 = t1 + SETTINGS_CHALLENGE_FRESH;
        ex.want(SettingsAction::Web(true), t2);
        let first = ex.poll(t2).0.unwrap();
        assert_eq!((first.action, first.challenge), (SettingsAction::Get, [0; 16]));
        ex.on_reply(&settings_reply(first.nonce, false, false, 7), t2);
        let change = ex.poll(t2).0.unwrap();
        assert_eq!((change.action, change.challenge), (SettingsAction::Web(true), [7; 16]));
    }

    #[test]
    fn a_change_nobody_answers_ends_in_no_answer() {
        let t0 = Instant::now();
        let mut ex = SettingsExchange::new(t0);
        // Before any reply: the read it waits for is never answered either.
        ex.want(SettingsAction::Virtual(false), t0);
        let mut t = t0;
        let mut sent = 0;
        let mut event = None;
        while event.is_none() && t < t0 + Duration::from_secs(10) {
            let (req, e) = ex.poll(t);
            sent += usize::from(req.is_some());
            event = e;
            t += Duration::from_millis(50);
        }
        assert_eq!(event, Some(SettingsEvent::NoAnswer(SettingsAction::Virtual(false))));
        assert_eq!(sent, SETTINGS_ATTEMPTS);
    }

    /// The thread and its socket against a host on loopback: one that answers, and one that never does.
    #[test]
    fn the_settings_link_talks_to_a_host_and_survives_a_silent_one() {
        const PSK: &str = "link key";
        let host = UdpSocket::bind("[::1]:0").unwrap();
        host.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let link = spawn_settings_link(host.local_addr().unwrap(), PSK.into());
        let mut buf = [0u8; 512];
        let (n, from) = host.recv_from(&mut buf).expect("the link reads the settings at once");
        let (pt, _, body) = parse_header(&buf[..n]).unwrap();
        assert_eq!(pt, PacketType::SettingsReq);
        let req = decode_settings_req(PSK, body).unwrap();
        assert_eq!(req.action, SettingsAction::Get);
        // A reply under another key is ignored, the real one shown.
        let forged = encode_settings_reply("another key", &settings_reply(req.nonce, false, false, 1));
        host.send_to(&forged, from).unwrap();
        host.send_to(&encode_settings_reply(PSK, &settings_reply(req.nonce, true, false, 1)), from).unwrap();
        let event = link.events.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(event, SettingsEvent::State { web: true, virtual_display: false });
        drop(link);

        // A host that never answers (older than settings): asked a few times, no event, no wait for the launcher.
        let silent = UdpSocket::bind("[::1]:0").unwrap();
        silent.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
        let link = spawn_settings_link(silent.local_addr().unwrap(), PSK.into());
        let asked = Instant::now();
        link.request(SettingsAction::Web(false));
        assert!(asked.elapsed() < Duration::from_millis(50));
        assert!(silent.recv_from(&mut buf).is_ok());
        assert!(link.events.recv_timeout(Duration::from_millis(300)).is_err());
    }

    /// A stand-in PC on loopback for discovery and pairing: it answers what `reply` makes of each packet, for
    /// `packets` packets or until `life` runs out.
    fn fake_pc(
        packets: usize,
        reply: impl Fn(usize, PacketType, &[u8]) -> Vec<Vec<u8>> + Send + 'static,
    ) -> (SocketAddr, std::thread::JoinHandle<()>) {
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        sock.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
        let addr = sock.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(6);
            let mut buf = [0u8; 2048];
            let mut seen = 0;
            while seen < packets && Instant::now() < deadline {
                let Ok((n, from)) = sock.recv_from(&mut buf) else { continue };
                let Ok((ptype, _, body)) = parse_header(&buf[..n]) else { continue };
                for out in reply(seen, ptype, body) {
                    sock.send_to(&out, from).unwrap();
                }
                seen += 1;
            }
        });
        (addr, handle)
    }

    fn discover_reply(nonce: [u8; 16], host_id: [u8; 16], name: &str, endpoints: Vec<SocketAddr>) -> Vec<u8> {
        encode_discover_reply(&DiscoverReply {
            nonce,
            host_id,
            udp_port: 47998,
            web_port: 8443,
            flags: DISCOVER_FLAG_PAIRING_AVAILABLE,
            host_name: name.into(),
            endpoints,
        })
    }

    #[test]
    fn lan_discovery_finds_a_pc_once_and_ignores_stale_replies() {
        let (addr, pc) = fake_pc(1, |_, ptype, body| {
            assert_eq!(ptype, PacketType::DiscoverReq);
            let nonce = decode_discover_req(body).unwrap();
            vec![
                // An answer to some other request, then junk endpoints, then the same PC again.
                discover_reply([0xEE; 16], [1; 16], "Stale", vec![]),
                discover_reply(nonce, [7; 16], "Den\u{7}PC", vec![
                    "192.168.5.13:47998".parse().unwrap(),
                    "224.0.0.1:47998".parse().unwrap(),
                    "0.0.0.0:47998".parse().unwrap(),
                ]),
                discover_reply(nonce, [7; 16], "Den PC", vec![]),
            ]
        });
        let mut published = Vec::new();
        let found = discover_lan_hosts(addr.port(), Duration::from_millis(400), |host| published.push(host.host_id));
        assert_eq!(published.iter().filter(|&&id| id == [7; 16]).count(), 1);
        pc.join().unwrap();
        let ours: Vec<_> = found.iter().filter(|h| h.host_id == [7; 16]).collect();
        assert_eq!(ours.len(), 1, "{found:?}");
        let h = ours[0];
        assert!(!found.iter().any(|h| h.host_id == [1; 16]), "the stale reply counts for nothing");
        assert_eq!((h.host_name.as_str(), h.addr), ("DenPC", addr), "control characters are dropped");
        assert_eq!(h.host_id_hex, "07".repeat(16));
        assert_eq!(h.endpoints, ["192.168.5.13:47998".parse::<SocketAddr>().unwrap()]);
        assert!(h.pairing_available() && !h.is_streaming());
        assert!(h.rtt < Duration::from_millis(400));
    }

    #[test]
    fn a_typed_in_address_is_probed_directly() {
        let (addr, pc) = fake_pc(1, |_, _, body| {
            vec![discover_reply(decode_discover_req(body).unwrap(), [9; 16], "Office", vec![])]
        });
        let found = probe_direct_host(addr, Duration::from_millis(600)).expect("the PC answers");
        pc.join().unwrap();
        assert_eq!((found.host_id, found.addr, found.host_name.as_str()), ([9; 16], addr, "Office"));
        // Nobody there: nothing, within the time given.
        let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
        let started = Instant::now();
        assert!(probe_direct_host(silent.local_addr().unwrap(), Duration::from_millis(300)).is_none());
        assert!(started.elapsed() < Duration::from_millis(900));
    }

    /// The PC's half of a pairing, as `streamdeck-host` does it, with code `pin`; drops the first `PairInit` (a lost
    /// packet) and keeps up to 5 tries.
    fn pairing_pc(pin: &'static str, packets: usize) -> (SocketAddr, std::thread::JoinHandle<()>) {
        use streamdeck_proto::pairing::*;
        /// The client nonce, host nonce and shared secret of the exchange under way.
        type Exchange = ([u8; 16], [u8; 32], [u8; 32]);
        let state: Mutex<Option<Exchange>> = Mutex::new(None);
        let tries = Mutex::new(5u8);
        let host_id = [0xAB; 16];
        fake_pc(packets, move |seen, ptype, body| match ptype {
            PacketType::PairInit if seen == 0 => vec![],
            PacketType::PairInit => {
                let init = decode_pair_init(body).unwrap();
                assert_eq!(init.device_name, "Steam Deck");
                let kp = PairKeypair::generate().unwrap();
                let host_pubkey = kp.public_bytes();
                let salt = [3; 16];
                let transcript = PairTranscriptParams {
                    client_nonce: init.client_nonce,
                    host_id,
                    client_pubkey: init.client_pubkey,
                    host_pubkey,
                    salt,
                }
                .transcript_hash();
                *state.lock().unwrap() = Some((init.client_nonce, kp.agree(&init.client_pubkey).unwrap(), transcript));
                vec![encode_pair_challenge(&PairChallenge {
                    client_nonce: init.client_nonce,
                    status: PairChallengeStatus::Ok,
                    retry_after_secs: 0,
                    host_id,
                    host_pubkey,
                    salt,
                    host_name: "Den PC".into(),
                    message: String::new(),
                })]
            }
            PacketType::PairConfirm => {
                let confirm = decode_pair_confirm(body).unwrap();
                let (nonce, secret, transcript) = state.lock().unwrap().unwrap();
                assert_eq!(confirm.client_nonce, nonce, "the confirm answers the latest exchange");
                let keys = derive_pair_keys(&secret, pin, &transcript).unwrap();
                let mut tries = tries.lock().unwrap();
                let result = if keys.verify_client_proof(&transcript, &confirm.client_proof) {
                    let bundle = PairBundle {
                        device_id: "dev-42".into(),
                        device_key: "the-device-key".into(),
                        host_id: host_id_hex(&host_id),
                        host_name: "Den PC".into(),
                        endpoints: vec!["192.168.5.13:47998".parse().unwrap()],
                    };
                    PairResult {
                        client_nonce: nonce,
                        status: PairResultStatus::Paired,
                        tries_left: *tries,
                        retry_after_secs: 0,
                        message: String::new(),
                        encrypted_bundle: encrypt_pair_bundle(&keys, &transcript, &bundle).unwrap(),
                    }
                } else {
                    *tries -= 1;
                    PairResult {
                        client_nonce: nonce,
                        status: PairResultStatus::WrongCode,
                        tries_left: *tries,
                        retry_after_secs: 0,
                        message: "Wrong code".into(),
                        encrypted_bundle: Vec::new(),
                    }
                };
                vec![encode_pair_result(&result).unwrap()]
            }
            other => panic!("unexpected {other:?}"),
        })
    }

    #[test]
    fn pairing_survives_a_lost_packet_counts_wrong_codes_and_opens_the_key() {
        let (addr, pc) = pairing_pc("123456", 4);
        let PairInitOutcome::Challenge(pending) = pair_init(addr, "Steam Deck", PairDeviceKind::SteamDeck).unwrap()
        else {
            panic!("no challenge")
        };
        assert_eq!((pending.host_name.as_str(), pending.host_id), ("Den PC", [0xAB; 16]));
        let debug = format!("{pending:?}");
        assert!(debug.contains("<redacted>") && !debug.contains(&format!("{:?}", pending.shared_secret)), "{debug}");

        assert!(pair_confirm(&pending, "12345").is_err(), "five digits never reach the PC");
        assert!(pair_confirm(&pending, "12345a").is_err());
        match pair_confirm(&pending, "000000").unwrap() {
            PairConfirmOutcome::WrongCode { tries_left, .. } => assert_eq!(tries_left, 4),
            other => panic!("{other:?}"),
        }
        match pair_confirm(&pending, "123456").unwrap() {
            PairConfirmOutcome::Paired { bundle, responder } => {
                assert_eq!((bundle.device_id.as_str(), bundle.device_key.as_str()), ("dev-42", "the-device-key"));
                assert_eq!(responder, addr);
                assert!(!format!("{:?}", PairConfirmOutcome::Paired { bundle, responder }).contains("the-device-key"));
            }
            other => panic!("{other:?}"),
        }
        pc.join().unwrap();
    }

    #[test]
    fn a_refusing_or_silent_pc_ends_pairing_cleanly() {
        let (addr, pc) = fake_pc(1, |_, _, body| {
            let init = decode_pair_init(body).unwrap();
            vec![encode_pair_challenge(&PairChallenge {
                client_nonce: init.client_nonce,
                status: PairChallengeStatus::Locked,
                retry_after_secs: 300,
                host_id: [1; 16],
                host_pubkey: [0; 32],
                salt: [0; 16],
                host_name: "Den PC".into(),
                message: "Too many wrong codes".into(),
            })]
        });
        match pair_init(addr, "Deck", PairDeviceKind::SteamDeck).unwrap() {
            PairInitOutcome::Refused { status, retry_after_secs, message } => {
                assert_eq!((status, retry_after_secs, message.as_str()), (PairChallengeStatus::Locked, 300, "Too many wrong codes"));
            }
            other => panic!("{other:?}"),
        }
        pc.join().unwrap();
        let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
        let err = pair_init(silent.local_addr().unwrap(), "Deck", PairDeviceKind::SteamDeck).unwrap_err();
        assert!(err.to_string().contains("did not answer"), "{err}");
    }

    #[test]
    fn this_device_names_itself_by_platform() {
        let steamos = "NAME=\"SteamOS\"\nID=steamos\nID_LIKE=arch\nVARIANT_ID=steamdeck\n";
        assert_eq!(device_identity(steamos, "steamdeck"), ("Steam Deck".to_string(), PairDeviceKind::SteamDeck));
        assert_eq!(device_identity("ID=arch\n", "steamdeck\n").1, PairDeviceKind::SteamDeck);
        assert_eq!(device_identity("ID=cachyos\nID_LIKE=arch\n", "gaming-rig\n"), ("gaming-rig".to_string(), PairDeviceKind::Desktop));
        assert_eq!(device_identity("", "  \n").0, "StreamDeck Client");
        let long = "a-very-long-host-name-that-goes-on-and-on-and-on-forever.example.org";
        assert!(device_identity("", long).0.len() <= MAX_PAIR_DEVICE_NAME);
    }
}
