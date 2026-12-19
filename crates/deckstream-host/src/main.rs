mod audio;
#[cfg(target_os = "linux")]
mod config;
#[cfg(target_os = "linux")]
mod control;
#[cfg(target_os = "linux")]
mod display;
mod input;
#[cfg(target_os = "linux")]
mod kwin_capture;
mod log_file;
mod network;
#[cfg(target_os = "linux")]
mod portal;
mod rate_gate;
#[cfg(target_os = "linux")]
mod remote_settings;
mod steam;
#[cfg(target_os = "linux")]
mod va_live;
mod video;
#[cfg(target_os = "linux")]
mod vram_guard;
#[cfg(target_os = "linux")]
mod web;

use anyhow::{Context, Result, bail};
use clap::{Parser, ValueEnum};
use deckstream_proto::{
    DEFAULT_PORT, MAX_SHARD_PAYLOAD, VIDEO_SHARD_OVERHEAD,
    abr::AbrController,
    crypto::{InputCipher, handshake_tag, verify_handshake_tag},
    fec::{FecCodecCache, parity_for},
    pacer::FramePacer,
    packet::*,
    wifi::WifiLink,
};
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::{HashMap, VecDeque};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6, UdpSocket};
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, ValueEnum)]
enum SourceMode {
    /// Zero-popup KWin primary monitor capture on KDE Plasma 6 (falls back to Portal automatically!)
    Auto,
    /// Direct KWin Wayland primary monitor capture (zero confirmation dialog, ever!)
    Kwin,
    /// KDE Plasma 6 xdg-desktop-portal ScreenCast (supports physical monitor OR Virtual Display)
    Portal,
    /// Dedicated KDE Virtual Display via portal (like Apollo on Windows)
    Virtual,
    /// Direct PipeWire node id
    Pipewire,
    /// Built-in animated test pattern (1280x800@90Hz) for zero-setup benchmarking
    Test,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CodecArg {
    Hevc10,
    Av1,
    Hevc,
    H264,
}

impl From<CodecArg> for VideoCodec {
    fn from(c: CodecArg) -> Self {
        match c {
            CodecArg::Hevc10 => VideoCodec::Hevc10,
            CodecArg::Av1 => VideoCodec::Av1,
            CodecArg::Hevc => VideoCodec::Hevc,
            CodecArg::H264 => VideoCodec::H264,
        }
    }
}

#[derive(Parser, Debug)]
#[command(name = "deckstream-host", about = "Ultra-low-latency Linux/AMD VA-API host for Steam Deck")]
struct Args {
    /// UDP port to listen on (dual-stack IPv4 + IPv6)
    #[arg(short, long, default_value_t = DEFAULT_PORT)]
    port: u16,

    /// Capture source mode (default: auto -> zero-popup KWin main monitor, fallback to Portal)
    #[arg(short, long, value_enum, default_value_t = SourceMode::Auto)]
    source: SourceMode,

    /// Optional Wayland monitor name to capture in auto/kwin mode (e.g. DP-2; defaults to main monitor)
    #[arg(long)]
    monitor: Option<String>,

    /// PipeWire node ID (used when --source pipewire)
    #[arg(long)]
    pipewire_node: Option<u32>,

    /// Reset saved KDE ScreenCast portal restore_token and prompt again
    #[arg(long)]
    reset_portal: bool,

    /// Preferred hardware codec (HEVC10 10-bit Main10 eliminates OLED shadow banding; falls back cleanly)
    #[arg(short, long, value_enum, default_value_t = CodecArg::Hevc10)]
    codec: CodecArg,

    /// Target maximum bitrate in kbps (LAN auto-ramps here; WAN ABR scales below it)
    #[arg(long, default_value_t = 120_000)]
    max_bitrate: u32,

    /// Minimum bitrate floor in kbps under extreme Wi-Fi congestion
    #[arg(long, default_value_t = 2_500)]
    min_bitrate: u32,

    /// Pre-shared pairing key (defaults to ~/.config/deckstream/psk, auto-generated if absent)
    #[arg(long)]
    psk: Option<String>,

    /// Benchmarking: stream this raw GStreamer source description instead of the screen
    #[arg(long, hide = true)]
    test_source: Option<String>,

    /// Benchmarking: accept connections from this machine only, and leave the router's port mappings alone
    #[arg(long, hide = true)]
    local_only: bool,

    /// Disable audio streaming
    #[arg(long)]
    no_audio: bool,

    /// Disable kernel uinput controller/mouse/keyboard injection
    #[arg(long)]
    no_input: bool,

    /// TCP port of the browser client (https://<this PC>:PORT on a TV or any browser on the local network)
    #[cfg(target_os = "linux")]
    #[arg(long, default_value_t = web::DEFAULT_PORT)]
    web_port: u16,

    /// Do not serve the browser client
    #[cfg(target_os = "linux")]
    #[arg(long)]
    no_web: bool,
}

fn load_or_create_psk(cli_psk: Option<String>) -> Result<String> {
    if let Some(p) = cli_psk {
        return Ok(p);
    }
    #[cfg(target_os = "windows")]
    let path = {
        let base = std::env::var("APPDATA")
            .or_else(|_| std::env::var("USERPROFILE"))
            .unwrap_or_else(|_| ".".into());
        PathBuf::from(base).join("deckstream").join("psk")
    };
    #[cfg(not(target_os = "windows"))]
    let path = {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                let home = std::env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("."));
                home.join(".config")
            });
        base.join("deckstream").join("psk")
    };
    if let Ok(existing) = std::fs::read_to_string(&path) {
        let trimmed = existing.trim().to_string();
        if !trimmed.is_empty() {
            return Ok(trimmed);
        }
    }
    let bytes: [u8; 12] = rand::random();
    let generated: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).write(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let mut f = opts.open(&path)?;
        f.write_all(format!("{generated}\n").as_bytes())?;
    }
    log::info!("Generated new pairing key at {:?}", path);
    Ok(generated)
}

fn bind_dual_stack_udp(port: u16, local_only: bool) -> Result<UdpSocket> {
    let sock = match Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP)) {
        Ok(s) => {
            s.set_only_v6(false)?;
            let ip = if local_only {
                Ipv4Addr::LOCALHOST.to_ipv6_mapped()
            } else {
                Ipv6Addr::UNSPECIFIED
            };
            let addr = SocketAddrV6::new(ip, port, 0, 0);
            // Keep SO_SNDBUF moderate (2 MB) so Wi-Fi stalls don't queue seconds of stale video in kernel buffers.
            let _ = s.set_send_buffer_size(2 * 1024 * 1024);
            let _ = s.set_recv_buffer_size(4 * 1024 * 1024);
            mark_for_wifi_priority(&s);
            // Without SO_REUSEADDR: two hosts on one port would both start, and only one of them would get the Deck's packets.
            match s.bind(&addr.into()) {
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => bail!(
                    "DeckStream is already running (port {port} is taken), so the Deck can connect as it is.\n\
                     To start it anew, first close the other one: the terminal it runs in, or\n  \
                     systemctl --user stop deckstream-host"
                ),
                result => result.with_context(|| {
                    format!("Failed to bind dual-stack UDP socket on port {port}")
                })?,
            }
            s
        }
        Err(_) => {
            let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
            let _ = s.set_send_buffer_size(2 * 1024 * 1024);
            let _ = s.set_recv_buffer_size(4 * 1024 * 1024);
            mark_for_wifi_priority(&s);
            let ip = if local_only {
                Ipv4Addr::LOCALHOST
            } else {
                Ipv4Addr::UNSPECIFIED
            };
            let addr = std::net::SocketAddrV4::new(ip, port);
            match s.bind(&addr.into()) {
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => bail!(
                    "DeckStream is already running (port {port} is taken), so the Deck can connect as it is.\n\
                     To start it anew, first close the other one: the terminal it runs in, or\n  \
                     systemctl --user stop deckstream-host"
                ),
                result => result
                    .with_context(|| format!("Failed to bind IPv4 UDP socket on port {port}"))?,
            }
            s
        }
    };
    let std_sock: UdpSocket = sock.into();
    // Short, so that the rumble poll below answers a game's force feedback upload soon: the game's thread waits in
    // ioctl(EVIOCSFF) until we have.
    std_sock.set_read_timeout(Some(Duration::from_millis(2)))?;
    Ok(std_sock)
}

/// Ahead of downloads on the Wi-Fi: see `wifi::priority_tos`. IPv4 (the Deck reaches us as `::ffff:a.b.c.d`) and
/// IPv6 have separate settings. Best effort: Windows ignores both unless a policy allows it.
fn mark_for_wifi_priority(sock: &Socket) {
    let Some(tos) = deckstream_proto::wifi::priority_tos() else { return };
    let _ = sock.set_tos(tos);
    #[cfg(unix)]
    let _ = sock.set_tclass_v6(tos);
}

/// Largest size inside the client's request with the monitor's own shape, never above its resolution. Bars are
/// the client's job: encoding them wastes bits, and stretching to the requested shape distorts the game.
#[cfg(target_os = "linux")]
fn fit_stream_size(requested: (u16, u16), source: (u32, u32)) -> (u16, u16) {
    let (w, h) = (source.0 as f64, source.1 as f64);
    let scale = (requested.0 as f64 / w).min(requested.1 as f64 / h).min(1.0);
    let even = |v: f64| ((v / 2.0).round() as u16 * 2).max(2);
    (even(w * scale), even(h * scale))
}

/// Points absolute touches and mouse moves at the captured monitor's place on the desktop, as KWin lays it out now.
/// Without a layout (no KWin capture, or KWin did not answer) touches span the whole desktop.
#[cfg(target_os = "linux")]
fn update_pointer_area(
    virtual_input: &mut Option<input::VirtualInput>,
    kwin_guard: &Option<kwin_capture::KwinCapture>,
) {
    let Some(inp) = virtual_input.as_mut() else {
        return;
    };
    let monitor = kwin_guard.as_ref().map(|k| k.output_name.as_str());
    let area = match monitor.and_then(|name| kwin_capture::desktop_layout(name).map(|l| (name, l))) {
        Some((name, (monitor, desktop))) => {
            log::info!(
                "Touches on the Deck land on {name} at {},{} {}x{} of the {}x{} desktop",
                monitor[0],
                monitor[1],
                monitor[2],
                monitor[3],
                desktop[2],
                desktop[3]
            );
            input::PointerArea { monitor, desktop }
        }
        None => {
            log::info!("Where the picture lies on the desktop is unknown: touches assume it is all of it");
            input::PointerArea::default()
        }
    };
    inp.set_pointer_area(area);
}

/// Fixed-size ring cache of recent video shards for <1ms selective NACK retransmission. Shards are shared, so a NACK
/// takes its handles and lets go of the lock before it sends. `Arc<Vec<u8>>` rather than `Arc<[u8]>`: the encoded
/// datagram moves in without copying its bytes.
struct ShardRetransmitCache {
    map: HashMap<(u32, u16), Arc<Vec<u8>>>,
    order: VecDeque<(u32, u16)>,
    capacity: usize,
}

impl ShardRetransmitCache {
    fn new(capacity: usize) -> Self {
        Self {
            map: HashMap::with_capacity(capacity),
            order: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    fn insert_batch(&mut self, frame_id: u32, packets: Vec<(u16, Arc<Vec<u8>>)>) {
        for (shard_idx, datagram) in packets {
            let key = (frame_id, shard_idx);
            if self.order.len() >= self.capacity
                && let Some(old) = self.order.pop_front()
            {
                self.map.remove(&old);
            }
            self.order.push_back(key);
            self.map.insert(key, datagram);
        }
    }

    fn get(&self, frame_id: u32, shard_idx: u16) -> Option<Arc<Vec<u8>>> {
        self.map.get(&(frame_id, shard_idx)).cloned()
    }
}

/// How many shards a session keeps for retransmission: about a second of video at 65-100 Mbps.
const RETRANSMIT_CACHE_SHARDS: usize = 8192;

/// Something to do at most once per `period`, checked from a loop that wakes far more often.
struct Every {
    period: Duration,
    next: Instant,
}

impl Every {
    fn new(period: Duration, now: Instant) -> Self {
        Self { period, next: now }
    }

    /// True at most once per period, the first time at `now` of `new`.
    fn due(&mut self, now: Instant) -> bool {
        if now < self.next {
            return false;
        }
        self.next = now + self.period;
        true
    }
}

/// Launcher work from an authenticated client: disk scans, image transcoding and starting games take milliseconds
/// to seconds, which the UDP loop does not have.
enum LauncherJob {
    AppList { peer: SocketAddr, nonce: [u8; 16] },
    CoverArt { peer: SocketAddr, app_id: u32, want_chunk: u16 },
    Launch { peer: SocketAddr, app_id: u32, nonce: [u8; 16] },
}

/// Room for a burst of cover requests from the launcher grid; beyond it requests are dropped and the client asks again.
const LAUNCHER_QUEUE: usize = 32;

/// Serves launcher jobs on their own thread until every sender is gone.
fn spawn_launcher(
    mut steam_lib: steam::SteamLibrary,
    socket: Arc<UdpSocket>,
    psk: String,
) -> Result<(mpsc::SyncSender<LauncherJob>, std::thread::JoinHandle<()>)> {
    let (tx, rx) = mpsc::sync_channel::<LauncherJob>(LAUNCHER_QUEUE);
    let handle = std::thread::Builder::new()
        .name("ds-launcher".into())
        .spawn(move || {
            for job in rx {
                serve_launcher_job(&mut steam_lib, &socket, &psk, job);
            }
            log::debug!("Launcher thread exited");
        })
        .context("spawn launcher thread")?;
    Ok((tx, handle))
}

fn serve_launcher_job(steam_lib: &mut steam::SteamLibrary, socket: &UdpSocket, psk: &str, job: LauncherJob) {
    match job {
        LauncherJob::AppList { peer, nonce } => {
            let list = steam_lib.build_app_list();
            let payload = list.encode();
            let total_chunks = payload.len().div_ceil(LAUNCHER_CHUNK_SIZE).max(1) as u16;
            for (idx, chunk) in payload.chunks(LAUNCHER_CHUNK_SIZE).enumerate() {
                let pkt = encode_app_list_chunk(&nonce, idx as u16, total_chunks, chunk);
                let _ = socket.send_to(&pkt, peer);
            }
            log::info!(
                "Served launcher catalog to {peer}: {} apps ({} chunks, running_app={})",
                list.apps.len(),
                total_chunks,
                list.running_app_id
            );
        }
        LauncherJob::CoverArt { peer, app_id, want_chunk } => {
            if let Some(jpeg) = steam_lib.get_cover_jpeg(app_id) {
                let total_len = jpeg.len() as u32;
                let total_chunks = jpeg.len().div_ceil(LAUNCHER_CHUNK_SIZE).max(1) as u16;
                if want_chunk == COVER_WANT_ALL {
                    for (idx, chunk) in jpeg.chunks(LAUNCHER_CHUNK_SIZE).enumerate() {
                        let pkt = encode_cover_art_chunk(app_id, idx as u16, total_chunks, total_len, chunk);
                        let _ = socket.send_to(&pkt, peer);
                        if idx % 4 == 3 {
                            std::thread::sleep(Duration::from_micros(250));
                        }
                    }
                } else if (want_chunk as usize) < (total_chunks as usize) {
                    let start_off = want_chunk as usize * LAUNCHER_CHUNK_SIZE;
                    let end_off = (start_off + LAUNCHER_CHUNK_SIZE).min(jpeg.len());
                    let pkt = encode_cover_art_chunk(
                        app_id,
                        want_chunk,
                        total_chunks,
                        total_len,
                        &jpeg[start_off..end_off],
                    );
                    let _ = socket.send_to(&pkt, peer);
                }
            } else {
                // Signal "no cover available" cleanly so client stops requesting
                let pkt = encode_cover_art_chunk(app_id, 0, 0, 0, &[]);
                let _ = socket.send_to(&pkt, peer);
            }
        }
        LauncherJob::Launch { peer, app_id, nonce } => {
            let (ok, msg) = match steam_lib.launch_app(app_id, nonce) {
                Ok(m) => (true, m),
                Err(e) => {
                    log::error!("Failed to launch app_id={app_id}: {e:?}");
                    (false, format!("Launch failed: {e}"))
                }
            };
            let ack_tag = handshake_tag(psk, "LAUNCH_ACK", &nonce, &app_id.to_le_bytes());
            let ack = encode_launch_app_ack(app_id, ok, &nonce, &ack_tag, &msg);
            let _ = socket.send_to(&ack, peer);
        }
    }
}

/// Hands an authenticated launcher request to the worker without waiting for it.
fn queue_launcher_job(launcher: &mpsc::SyncSender<LauncherJob>, job: LauncherJob, peer: SocketAddr) {
    match launcher.try_send(job) {
        Ok(()) => {}
        Err(mpsc::TrySendError::Full(_)) => {
            log::warn!("Launcher busy: dropped a request from {peer} ({LAUNCHER_QUEUE} waiting)");
        }
        Err(mpsc::TrySendError::Disconnected(_)) => {
            log::error!("Launcher thread is gone: dropped a request from {peer}");
        }
    }
}

/// Sends a Wi-Fi 6 A-MPDU micro-batch of UDP datagrams in ONE single Linux `sendmmsg` syscall
/// with ZERO heap allocations (fixed stack arrays)!
#[cfg(target_os = "linux")]
fn send_udp_batch(sock: &UdpSocket, dst: SocketAddr, packets: &[&[u8]]) -> usize {
    if packets.is_empty() {
        return 0;
    }
    let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let addr_len: libc::socklen_t = match dst {
        SocketAddr::V4(v4) => {
            let sin = unsafe { &mut *(&mut storage as *mut _ as *mut libc::sockaddr_in) };
            sin.sin_family = libc::AF_INET as libc::sa_family_t;
            sin.sin_port = v4.port().to_be();
            sin.sin_addr = libc::in_addr {
                s_addr: u32::from_ne_bytes(v4.ip().octets()),
            };
            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t
        }
        SocketAddr::V6(v6) => {
            let sin6 = unsafe { &mut *(&mut storage as *mut _ as *mut libc::sockaddr_in6) };
            sin6.sin6_family = libc::AF_INET6 as libc::sa_family_t;
            sin6.sin6_port = v6.port().to_be();
            sin6.sin6_flowinfo = v6.flowinfo().to_be();
            sin6.sin6_addr = libc::in6_addr {
                s6_addr: v6.ip().octets(),
            };
            sin6.sin6_scope_id = v6.scope_id();
            std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t
        }
    };

    const MAX_STACK_BATCH: usize = 16;
    let mut sent_bytes = 0usize;
    for chunk in packets.chunks(MAX_STACK_BATCH) {
        let mut iovs: [libc::iovec; MAX_STACK_BATCH] = unsafe { std::mem::zeroed() };
        let mut msgs: [libc::mmsghdr; MAX_STACK_BATCH] = unsafe { std::mem::zeroed() };
        for (i, p) in chunk.iter().enumerate() {
            iovs[i].iov_base = p.as_ptr() as *mut libc::c_void;
            iovs[i].iov_len = p.len();
            msgs[i].msg_hdr.msg_name = &mut storage as *mut _ as *mut libc::c_void;
            msgs[i].msg_hdr.msg_namelen = addr_len;
            msgs[i].msg_hdr.msg_iov = &mut iovs[i] as *mut libc::iovec;
            msgs[i].msg_hdr.msg_iovlen = 1;
        }
        let mut offset = 0usize;
        while offset < chunk.len() {
            let rc = unsafe {
                libc::sendmmsg(
                    sock.as_raw_fd(),
                    msgs[offset..].as_mut_ptr(),
                    (chunk.len() - offset) as libc::c_uint,
                    0,
                )
            };
            if rc > 0 {
                let n = rc as usize;
                for p in &chunk[offset..offset + n] {
                    sent_bytes += p.len();
                }
                offset += n;
            } else if rc < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
            {
                continue;
            } else {
                break;
            }
        }
    }
    sent_bytes
}

#[cfg(not(target_os = "linux"))]
fn send_udp_batch(sock: &UdpSocket, dst: SocketAddr, packets: &[&[u8]]) -> usize {
    let mut sent_bytes = 0usize;
    for p in packets {
        if sock.send_to(p, dst).is_ok() {
            sent_bytes += p.len();
        }
    }
    sent_bytes
}

/// What one look at a pipeline that restarts itself off the calling thread did.
#[derive(Debug)]
enum HealStep {
    /// Nothing needed doing, or a restart is still running.
    Idle,
    /// A restart began on its own thread.
    Started,
    /// A finished restart was put in place.
    Healed,
    /// A restart failed, or could not begin; the next try waits for the retry interval.
    Failed(anyhow::Error),
}

/// One watchdog step for a pipeline whose teardown and start both block for tens of milliseconds, on a thread
/// that must not: puts a finished restart in place, and otherwise starts one on a `name` thread when `current`
/// is missing or `needs_restart`, none is running, and the last try is at least `retry` ago. That
/// thread drops the old pipeline first, then runs what `restart` returns. Never waits for either.
fn heal_in_background<T, R>(
    name: &str,
    current: &mut Option<T>,
    pending: &mut Option<mpsc::Receiver<Result<T>>>,
    last_try: &mut Instant,
    retry: Duration,
    needs_restart: impl FnOnce(&T) -> bool,
    restart: impl FnOnce() -> R,
) -> HealStep
where
    T: Send + 'static,
    R: FnOnce() -> Result<T> + Send + 'static,
{
    if let Some(rx) = pending {
        let result = match rx.try_recv() {
            Err(mpsc::TryRecvError::Empty) => return HealStep::Idle,
            Ok(result) => result,
            Err(mpsc::TryRecvError::Disconnected) => Err(anyhow::anyhow!("{name} thread ended without a result")),
        };
        *pending = None;
        return match result {
            Ok(healed) => {
                *current = Some(healed);
                HealStep::Healed
            }
            Err(e) => {
                *last_try = Instant::now();
                HealStep::Failed(e)
            }
        };
    }
    if !current.as_ref().is_none_or(needs_restart) || last_try.elapsed() < retry {
        return HealStep::Idle;
    }
    *last_try = Instant::now();
    let old = current.take();
    let job = restart();
    let (tx, rx) = mpsc::sync_channel(1);
    let spawned = std::thread::Builder::new().name(name.into()).spawn(move || {
        drop(old);
        if tx.send(job()).is_err() {
            // The session ended meanwhile: what was built is dropped here, off the loop, too.
            log::debug!("A pipeline restart finished after its session ended");
        }
    });
    match spawned {
        Ok(_) => {
            *pending = Some(rx);
            HealStep::Started
        }
        Err(e) => HealStep::Failed(anyhow::Error::new(e).context(format!("starting the {name} thread"))),
    }
}

struct ActiveSession {
    session_id: u32,
    client_nonce: [u8; 16],
    welcome_packet: Vec<u8>,
    client_addr: Arc<Mutex<SocketAddr>>,
    cipher: InputCipher,
    abr: Arc<Mutex<AbrController>>,
    encoder: Arc<Mutex<video::VideoEncoder>>,
    frame_tx: video::FrameSender,
    frame_id_counter: Arc<std::sync::atomic::AtomicU32>,
    width: u16,
    height: u16,
    fps: u16,
    codec: VideoCodec,
    retransmit_cache: Arc<Mutex<ShardRetransmitCache>>,
    audio: Option<audio::AudioEncoder>,
    audio_tx: Option<mpsc::SyncSender<Vec<u8>>>,
    last_audio_heal: Instant,
    /// Result of an audio restart running on its own thread, while one is.
    audio_heal_rx: Option<mpsc::Receiver<Result<audio::AudioEncoder>>>,
    stop_flag: Arc<AtomicBool>,
    video_thread: Option<std::thread::JoinHandle<()>>,
    audio_thread: Option<std::thread::JoinHandle<()>>,
    started_at: Instant,
    last_activity: Instant,
    path: ClientPath,
    last_heal_attempt: Instant,
    input_window: InputReplayWindow,
    /// Sequence numbers of the newest gamepad and held-input snapshots applied: an older one arriving late would
    /// undo a newer state.
    last_gamepad_seq: Option<u32>,
    last_held_seq: Option<u32>,
    last_input_at: Instant,
    /// The client keeps repeating what is held, so its silence means something.
    repeats_input: bool,
    report: QualityReport,
}

/// Which of the client's addresses the stream goes to. After 0.8 s without packets the client pings the host on
/// its other paths too (Tailscale, IPv6) and keeps its own path until one of those answers. Following each of
/// those pings sent the stream back and forth between paths dozens of times a minute while the Wi-Fi was bad.
struct ClientPath {
    /// Last packet of the session from the address the stream goes to.
    heard_at: Instant,
    /// Client clock of the newest ping from the address the stream goes to, or of the ping that moved it there. A
    /// ping from elsewhere that does not move the stream leaves it alone, so a stray one stamped far ahead cannot
    /// keep the real client from moving later.
    newest_ping_us: u64,
}

impl ClientPath {
    /// Far longer than between two pings (60 ms), shorter than the client's patience before it reconnects.
    const QUIET: Duration = Duration::from_millis(500);

    fn new(now: Instant) -> Self {
        Self { heard_at: now, newest_ping_us: 0 }
    }

    /// Any packet of the session from the address the stream goes to.
    fn heard(&mut self, now: Instant) {
        self.heard_at = now;
    }

    /// A ping of the session, sent at `sent_us` on the client's clock, from another address when `elsewhere`.
    /// True when the stream should go there: the old address has gone quiet, and this is the newest ping rather
    /// than one held up on the way.
    fn ping(&mut self, now: Instant, sent_us: u64, elsewhere: bool) -> bool {
        if !elsewhere {
            self.newest_ping_us = self.newest_ping_us.max(sent_us);
            return false;
        }
        if sent_us >= self.newest_ping_us && now.saturating_duration_since(self.heard_at) >= Self::QUIET {
            self.newest_ping_us = sent_us;
            self.heard_at = now;
            return true;
        }
        false
    }
}

/// Nonces of the Hellos that started a session. A Hello carries no time, so a copy of an old one would otherwise
/// end the running session and start a stream to whoever sent the copy. The oldest are forgotten first; the client
/// draws a fresh random nonce for every handshake.
#[derive(Debug, Default)]
struct NonceHistory {
    seen: VecDeque<[u8; 16]>,
}

impl NonceHistory {
    const CAPACITY: usize = 256;

    fn contains(&self, nonce: &[u8; 16]) -> bool {
        self.seen.contains(nonce)
    }

    fn insert(&mut self, nonce: [u8; 16]) {
        if self.contains(&nonce) {
            return;
        }
        if self.seen.len() >= Self::CAPACITY {
            self.seen.pop_front();
        }
        self.seen.push_back(nonce);
    }
}

/// Which of the client's input packets have arrived, as in IPsec's anti-replay window: the newest sequence number
/// and the 63 before it. Wi-Fi reorders packets, and a key or click overtaken by a later packet must still count;
/// a packet seen before, or one too old to tell, must not.
///
/// Sequence numbers are compared without wrapping: the client starts at 1 and stops at `u32::MAX` rather than
/// reuse a nonce, so a number below the window is old, never a new lap.
#[derive(Debug, Default, Clone, Copy)]
struct InputReplayWindow {
    highest: u32,
    /// Bit `i` set: `highest - i` has arrived.
    seen_mask: u64,
    initialized: bool,
}

impl InputReplayWindow {
    const SPAN: u32 = u64::BITS;

    /// Whether `seq` is new to the window. Cheap, so duplicates are turned away before decrypting.
    fn would_accept(&self, seq: u32) -> bool {
        if seq == 0 {
            return false;
        }
        if !self.initialized || seq > self.highest {
            return true;
        }
        let behind = self.highest - seq;
        behind < Self::SPAN && self.seen_mask & (1u64 << behind) == 0
    }

    /// Records `seq` as arrived, if it is new; false otherwise. Call only once the packet has been authenticated,
    /// so that a forged one moves nothing.
    fn accept(&mut self, seq: u32) -> bool {
        if !self.would_accept(seq) {
            return false;
        }
        if !self.initialized {
            *self = Self { highest: seq, seen_mask: 1, initialized: true };
        } else if seq > self.highest {
            let ahead = seq - self.highest;
            self.seen_mask = if ahead < Self::SPAN { (self.seen_mask << ahead) | 1 } else { 1 };
            self.highest = seq;
        } else {
            self.seen_mask |= 1u64 << (self.highest - seq);
        }
        true
    }
}

/// Decrypts one input packet, unless it is a replay, too old, forged or malformed; only an authentic, decodable
/// packet enters the window.
fn open_input(
    window: &mut InputReplayWindow,
    cipher: &InputCipher,
    session_id: u32,
    seq: u32,
    ct: &[u8],
) -> Option<InputEvent> {
    if !window.would_accept(seq) {
        return None;
    }
    let plain = cipher.open(seq, session_id, ct).ok()?;
    let ev = InputEvent::decode(&plain).ok()?;
    window.accept(seq).then_some(ev)
}

/// Whether authentic input `ev`, packet `seq`, should be applied. Gamepad and held-input packets each carry the
/// whole state, so one overtaken by a later one of its kind is out of date; key and mouse events are changes, and
/// count whatever their order.
fn input_is_current(
    ev: &InputEvent,
    seq: u32,
    last_gamepad_seq: &mut Option<u32>,
    last_held_seq: &mut Option<u32>,
) -> bool {
    match ev {
        InputEvent::Gamepad(_) => newer_snapshot(last_gamepad_seq, seq),
        InputEvent::Held(_) => newer_snapshot(last_held_seq, seq),
        InputEvent::Key { .. } | InputEvent::Mouse { .. } => true,
    }
}

/// True when snapshot `seq` is newer than the last one applied, which it then becomes.
fn newer_snapshot(last: &mut Option<u32>, seq: u32) -> bool {
    if last.is_some_and(|last| (seq.wrapping_sub(last) as i32) <= 0) {
        return false;
    }
    *last = Some(seq);
    true
}

/// What the client reported since the last line in the log.
struct QualityReport {
    since: Instant,
    frames_at_start: u32,
    worst_queue_us: u32,
    worst_loss_permille: u16,
    lowest_target_kbps: u32,
    silent_windows: u32,
    received_bytes: Option<u64>,
}

impl QualityReport {
    const EVERY: Duration = Duration::from_secs(5);

    fn new(frame_id: u32) -> Self {
        Self {
            since: Instant::now(),
            frames_at_start: frame_id,
            worst_queue_us: 0,
            worst_loss_permille: 0,
            lowest_target_kbps: u32::MAX,
            silent_windows: 0,
            received_bytes: deckstream_proto::wifi::received_bytes(),
        }
    }

    fn add(&mut self, fb: &FeedbackPayload, target_kbps: u32, frame_id: u32, encoder: &Mutex<video::VideoEncoder>) {
        self.worst_queue_us = self.worst_queue_us.max(fb.queue_min_us.unwrap_or(0));
        self.worst_loss_permille = self.worst_loss_permille.max(fb.loss_permille);
        self.lowest_target_kbps = self.lowest_target_kbps.min(target_kbps);
        self.silent_windows += u32::from(fb.queue_min_us.is_none());
        let elapsed = self.since.elapsed();
        if elapsed < Self::EVERY {
            return;
        }
        let r = std::mem::replace(self, Self::new(frame_id));
        let fps = frame_id.wrapping_sub(r.frames_at_start) as f32 / elapsed.as_secs_f32();
        let rtt_ms = fb.rtt_us as f32 / 1000.0;
        let received_mbps = r
            .received_bytes
            .zip(self.received_bytes)
            .map(|(then, now)| now.saturating_sub(then) as f32 * 8.0 / elapsed.as_secs_f32() / 1e6);
        let (game_fps, worst) = {
            let e = encoder.lock().unwrap();
            (e.game_fps(), e.take_worst_delays())
        };
        // Asking the system about Wi-Fi takes milliseconds, which this loop does not have.
        static REPORT_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
        if REPORT_IN_FLIGHT.swap(true, Ordering::AcqRel) {
            return;
        }
        std::thread::spawn(move || {
            struct Guard;
            impl Drop for Guard {
                fn drop(&mut self) {
                    REPORT_IN_FLIGHT.store(false, Ordering::Release);
                }
            }
            let _guard = Guard;
            #[cfg(target_os = "linux")]
            if vram_guard::protect() {
                log::info!("Asked the kernel to keep the encoder in video memory again");
            }
            log::info!(
                "quality: game {game_fps} fps, stream {fps:.0} fps, target {:.0}M (low {:.0}M), rtt {rtt_ms:.1} ms, queue {} ms, loss {:.1}%, \
                 {} silent | longest wait: game {} ms, capture {} ms, GPU {} ms, {} held back | host {}{}",
                target_kbps as f32 / 1000.0,
                r.lowest_target_kbps as f32 / 1000.0,
                r.worst_queue_us / 1000,
                r.worst_loss_permille as f32 / 10.0,
                r.silent_windows,
                worst.new_picture.as_millis(),
                worst.capture.as_millis(),
                worst.gpu.as_millis(),
                worst.held_back,
                WifiLink::current().map_or("no Wi-Fi".into(), |w| w.to_string()),
                // Downloads share the radio with the stream.
                received_mbps.map_or(String::new(), |m| format!(", receiving {m:.0} Mbps")),
            );
        });
    }
}

impl ActiveSession {
    fn stop(&self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        self.encoder.lock().unwrap().stop();
    }

    /// Whether a packet of this session comes from the address the stream goes to.
    fn sent_by(&self, pkt_sid: u32, peer: SocketAddr) -> bool {
        from_session_client(self.session_id, &self.client_addr, pkt_sid, peer)
    }
}

/// The session id travels in the clear, so it alone does not show who sent a packet: anyone who saw one could end
/// the session, cap its bitrate or have retransmissions sent elsewhere. Control packets must also come from the
/// client's address; a client that moved is followed through its pings (`ClientPath`).
fn from_session_client(session_id: u32, client_addr: &Mutex<SocketAddr>, pkt_sid: u32, peer: SocketAddr) -> bool {
    session_id == pkt_sid && *client_addr.lock().unwrap() == peer
}

impl Drop for ActiveSession {
    fn drop(&mut self) {
        self.stop();
        // A restart still running drops what it builds on its own thread once it finds nobody waiting.
        self.audio_heal_rx = None;
        self.audio = None;
        self.audio_tx = None;
        if let Some(h) = self.video_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.audio_thread.take() {
            let _ = h.join();
        }
    }
}

#[cfg(unix)]
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn handle_shutdown_signal(_sig: libc::c_int) {
    SHUTDOWN.store(true, Ordering::Relaxed);
}

#[cfg(unix)]
fn install_signal_handlers() {
    unsafe {
        libc::signal(
            libc::SIGINT,
            handle_shutdown_signal as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGTERM,
            handle_shutdown_signal as *const () as libc::sighandler_t,
        );
    }
}

#[cfg(not(unix))]
fn install_signal_handlers() {}

fn shutdown_requested() -> bool {
    #[cfg(unix)]
    {
        SHUTDOWN.load(Ordering::Relaxed)
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Opens a portal screencast as a video source. `None` when a stop signal arrived while the portal was still
/// waiting (its dialog open): the host then ends cleanly instead of with an error.
#[cfg(target_os = "linux")]
async fn open_portal_source(virtual_only: bool, reset_token: bool) -> Result<Option<video::VideoSource>> {
    match portal::open_portal_screencast(virtual_only, reset_token, shutdown_requested).await {
        Ok(cap) => Ok(Some(video::VideoSource::PipeWirePortal(Arc::new(cap)))),
        Err(e) if shutdown_requested() => {
            log::info!("Shutdown signal received while opening the screencast portal ({e:#})");
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

#[cfg(target_os = "windows")]
#[link(name = "winmm")]
unsafe extern "system" {
    fn timeBeginPeriod(u_period: u32) -> u32;
}

/// What browsers capture. With a KWin capture each gets one of its own, of `web_monitor`: the output the Deck sees,
/// which follows the virtual display. Other sources are shared.
#[cfg(target_os = "linux")]
fn web_source(
    kwin: bool,
    web_monitor: &Arc<Mutex<Option<String>>>,
    video_source: &video::VideoSource,
) -> web::WebSource {
    if kwin {
        web::WebSource::Kwin { monitor: Arc::clone(web_monitor) }
    } else {
        web::WebSource::Fixed(video_source.clone())
    }
}

/// The output browsers capture next to `kwin`: a virtual display of ours by its name, else `--monitor` (or the main
/// one).
#[cfg(target_os = "linux")]
fn web_monitor_for(args: &Args, kwin: Option<&kwin_capture::KwinCapture>) -> Option<String> {
    kwin.filter(|k| k.virtual_output).map(|k| k.output_name.clone()).or_else(|| args.monitor.clone())
}

/// KWin's main output now.
#[cfg(target_os = "linux")]
fn kwin_main_output() -> Option<String> {
    kwin_capture::list_outputs().and_then(|list| list.order.into_iter().next())
}

/// `kscreen-doctor` on a short-lived thread of its own, which logs how it went: the main loop does not wait for it.
#[cfg(target_os = "linux")]
fn make_primary_in_background(output: &str) -> Result<()> {
    let output = output.to_owned();
    std::thread::Builder::new()
        .name("ds-primary".into())
        .spawn(move || {
            // A monitor back in the meantime keeps its place: the virtual output is about to go anyway.
            if kwin_capture::list_outputs().is_some_and(|list| display::monitor_listed(&list.names, &output)) {
                log::info!("A monitor is back: {output} is not made the main display");
                return;
            }
            match display::kscreen_make_primary(&output) {
                Ok(()) => log::info!("{output} is now the main display"),
                Err(e) => log::warn!("Could not make {output} the main display: {e:#}"),
            }
        })
        .context("could not start a thread for kscreen-doctor")?;
    Ok(())
}

/// The Deck's KWin capture at start: the monitor, or none yet when KWin lists no monitor (see `display::Start`).
#[cfg(target_os = "linux")]
fn open_deck_capture(args: &Args) -> Result<display::Start<kwin_capture::KwinCapture>> {
    display::open_at_start(args.monitor.as_deref(), kwin_capture::open_kwin_screencast, || {
        kwin_capture::list_outputs().map(|list| list.names)
    })
}

/// What `handle_control` reports of monitors-off streaming.
#[cfg(target_os = "linux")]
fn fallback_status(kwin_source: bool, kwin_guard: Option<&kwin_capture::KwinCapture>) -> display::Status {
    match kwin_guard {
        _ if !kwin_source => display::Status::Unavailable,
        Some(k) if k.virtual_output => display::Status::Active,
        _ => display::Status::Ready,
    }
}

/// Monitors-off streaming in the main loop (see `display`).
#[cfg(target_os = "linux")]
struct MonitorsOff {
    fallback: display::Fallback,
    /// Which outputs KWin has, asked on a thread of its own. Without it the host reopens a closed capture as before.
    watch: Option<display::OutputWatch>,
    check: Every,
    /// The capture was closed at the last check: a new close asks the watch for a fresh list.
    was_closed: bool,
    /// The output browsers capture: the Deck's.
    web_monitor: Arc<Mutex<Option<String>>>,
    /// A virtual output that was let go, and when: touches are fitted again once KWin no longer lists it.
    leaving: Option<(String, Instant)>,
}

#[cfg(target_os = "linux")]
impl MonitorsOff {
    fn new(args: &Args, kwin_source: bool, kwin_guard: Option<&kwin_capture::KwinCapture>) -> Self {
        let watch = if kwin_source {
            display::OutputWatch::start(kwin_capture::list_outputs)
                .inspect_err(|e| log::warn!("Monitors-off streaming unavailable: {e:#}"))
                .ok()
        } else {
            None
        };
        MonitorsOff {
            fallback: display::Fallback::default(),
            watch,
            check: Every::new(Duration::from_millis(100), Instant::now()),
            // Started without a capture (no monitor): nothing closed, nothing to announce.
            was_closed: kwin_guard.is_none(),
            web_monitor: Arc::new(Mutex::new(web_monitor_for(args, kwin_guard))),
            leaving: None,
        }
    }

    /// The virtual output that was let go is off KWin's list (or 3 s have passed): the desktop has its new layout.
    fn layout_settled(&mut self) -> bool {
        let Some((name, since)) = &self.leaving else { return false };
        let latest = self.watch.as_ref().and_then(|w| w.latest());
        let gone = latest.is_some_and(|(at, list)| at > *since && !list.names.contains(name));
        if gone || since.elapsed() >= Duration::from_secs(3) {
            self.leaving = None;
            return true;
        }
        false
    }
}

/// One look at the Deck's capture and KWin's outputs, and what follows from it (`display::Fallback`). True when the
/// capture was replaced: the Deck's encoder needs restarting on it, and touches the new layout.
#[cfg(target_os = "linux")]
fn follow_outputs(
    m: &mut MonitorsOff,
    args: &Args,
    config: &config::HostConfig,
    streaming: bool,
    kwin_guard: &mut Option<kwin_capture::KwinCapture>,
    video_source: &mut video::VideoSource,
) -> bool {
    let now = Instant::now();
    let showing = match kwin_guard.as_ref() {
        Some(k) if k.virtual_output => display::Showing::Virtual { name: &k.output_name, closed: k.is_closed() },
        Some(k) => display::Showing::Monitor { name: &k.output_name, closed: k.is_closed() },
        None => display::Showing::Nothing,
    };
    // A list taken after the close tells standby from a monitor switched off: ask for one now.
    if showing.closed() && !m.was_closed {
        log::warn!("KWin screencast stream closed (display sleep, mode change or monitor off)");
        if let Some(watch) = m.watch.as_ref() {
            watch.refresh();
        }
    }
    m.was_closed = showing.closed();
    let latest = m.watch.as_ref().and_then(|w| w.latest());
    let view = display::View {
        outputs: latest.as_ref().map(|(at, list)| (*at, list.names.as_slice())),
        order: latest.as_ref().map_or(&[], |(_, list)| list.order.as_slice()),
        pinned: args.monitor.as_deref(),
        showing,
        fallback_on: config.virtual_display,
        streaming,
    };
    let action = m.fallback.step(now, &view);
    let leaving = kwin_guard.as_ref().filter(|k| k.virtual_output).map(|k| k.output_name.clone());
    let result = display::carry_out(
        &action,
        kwin_guard.as_ref(),
        args.monitor.as_deref(),
        config.virtual_size,
        kwin_capture::open_kwin_screencast,
        kwin_main_output,
        make_primary_in_background,
    );
    m.fallback.done(&action, result.is_ok(), now);
    match result {
        Ok(Some(display::Change::Replace(new_kwin))) => {
            log::info!(
                "{action:?}: the Deck now sees {} '{}' (PipeWire node_id={})",
                if new_kwin.virtual_output { "the virtual display" } else { "monitor" },
                new_kwin.output_name,
                new_kwin.node_id
            );
            *video_source = video::VideoSource::PipeWireNode(new_kwin.node_id);
            *m.web_monitor.lock().unwrap_or_else(|p| p.into_inner()) = web_monitor_for(args, Some(&new_kwin));
            if !new_kwin.virtual_output
                && let Some(name) = leaving
            {
                m.leaving = Some((name, now));
            }
            // Dropping the old capture closes it, and a virtual output with it: KWin moves the windows back.
            *kwin_guard = Some(new_kwin);
            true
        }
        Ok(Some(display::Change::Drop)) => {
            log::info!("Monitors-off streaming: the virtual display goes, with no monitor to show instead");
            *kwin_guard = None;
            *m.web_monitor.lock().unwrap_or_else(|p| p.into_inner()) = args.monitor.clone();
            false
        }
        Ok(None) => false,
        Err(e) => {
            log::warn!("{action:?} failed (tries again later): {e:#}");
            false
        }
    }
}

/// Starts the browser server with this run's options.
#[cfg(target_os = "linux")]
fn start_web_server(args: &Args, source: web::WebSource) -> Result<web::WebServer> {
    match web::start(web::WebOptions {
        port: args.web_port,
        local_only: args.local_only,
        source,
        audio: !args.no_audio,
        input: !args.no_input,
    }) {
        Ok(server) => {
            log::info!("Browser client     : https://<this PC>:{} (TCP)", args.web_port);
            Ok(server)
        }
        Err(e) => {
            log::warn!("Browser client unavailable: {e:#}");
            Err(e)
        }
    }
}

/// Carries out one control socket command and gives its one-line answer. A browser server that is turned off stops
/// on a thread of its own (ending a stream can take a moment); one turned on again waits for that stop first, so the
/// port is free. `virtual` turns monitors-off streaming on or off; the main loop acts on it (`display::Fallback`).
#[cfg(target_os = "linux")]
fn handle_control(
    command: control::ControlCommand,
    config: &mut config::HostConfig,
    web_server: &mut Option<web::WebServer>,
    web_stopping: &mut Option<std::thread::JoinHandle<()>>,
    fallback: display::Status,
    start_web: impl FnOnce() -> Result<web::WebServer>,
) -> String {
    use control::ControlCommand;
    let finish_stopping = |stopping: &mut Option<std::thread::JoinHandle<()>>| {
        if let Some(thread) = stopping.take()
            && thread.join().is_err()
        {
            log::error!("Browser server stop thread panicked");
        }
    };
    // What runs, not what is saved: --no-web or a port that was taken can leave the two apart.
    let status = |config: &config::HostConfig, web_server: &Option<web::WebServer>| {
        let on_off = |on: bool| if on { "on" } else { "off" };
        let active = if fallback == display::Status::Active { " fallback=active" } else { "" };
        format!("web={} virtual={}{active}", on_off(web_server.is_some()), on_off(config.virtual_display))
    };
    let mut note = "";
    match command {
        ControlCommand::Status => return format!("ok {}", status(config, web_server)),
        ControlCommand::Web(switch) => {
            let want = switch.apply(web_server.is_some());
            if want && web_server.is_none() {
                finish_stopping(web_stopping);
                match start_web() {
                    Ok(server) => *web_server = Some(server),
                    Err(e) => return format!("err the browser server did not start: {e:#}"),
                }
                log::info!("Browser client turned on from the control socket");
            } else if !want && let Some(server) = web_server.take() {
                finish_stopping(web_stopping);
                let stopping = std::thread::Builder::new().name("ds-web-stop".into()).spawn(move || drop(server));
                match stopping {
                    Ok(thread) => *web_stopping = Some(thread),
                    // A failed spawn drops the closure, and the server in it, right here on the main loop.
                    Err(e) => log::warn!("Stopped the browser server on the main loop ({e})"),
                }
                log::info!("Browser client turned off from the control socket");
            }
            config.web_enabled = want;
        }
        ControlCommand::Virtual(switch) => {
            config.virtual_display = switch.apply(config.virtual_display);
            log::info!(
                "Monitors-off streaming (virtual display) set {} from the control socket",
                if config.virtual_display { "on" } else { "off" }
            );
            if fallback == display::Status::Unavailable {
                note = " note: saved; it applies when the host captures through KWin (--source auto or kwin)";
            }
        }
    }
    match config.save() {
        Ok(()) => format!("ok {}{note}", status(config, web_server)),
        Err(e) => {
            log::warn!("{e:#}");
            format!("err applied but not saved ({e:#}); now {}", status(config, web_server))
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    if args.min_bitrate > args.max_bitrate {
        bail!(
            "--min-bitrate ({}) must not exceed --max-bitrate ({})",
            args.min_bitrate,
            args.max_bitrate
        );
    }
    #[cfg(target_os = "windows")]
    unsafe {
        timeBeginPeriod(1);
    }
    install_signal_handlers();

    // Bind the single-instance UDP port BEFORE opening/rotating host.log so a second accidental launch
    // fails cleanly without rotating the active daemon's log file!
    let socket = Arc::new(bind_dual_stack_udp(args.port, args.local_only)?);
    log_file::init();
    gstreamer::init().context("Failed to initialize GStreamer")?;
    #[cfg(target_os = "linux")]
    if vram_guard::protect() {
        log::info!("The kernel will keep the encoder in video memory when a game fills the card");
    }

    let psk = load_or_create_psk(args.psk.clone())?;

    log::info!("=== DeckStream Host ===");
    log::info!(
        "Listening UDP port : {} (dual-stack IPv4 + IPv6)",
        args.port
    );
    // For the person at the terminal only: the key has no business in a log file or the journal.
    if std::io::IsTerminal::is_terminal(&std::io::stderr()) {
        eprintln!("Pairing Key (PSK)  : {psk}");
    }
    log::info!(
        "Bitrate envelope   : {} - {} kbps (live ABR + Adaptive FEC)",
        args.min_bitrate,
        args.max_bitrate
    );

    // Prepare capture source up front (Linux: zero-popup KWin / Portal; Windows: DXGI Desktop Duplication!)
    #[cfg(target_os = "linux")]
    let mut kwin_guard: Option<kwin_capture::KwinCapture> = None;

    #[cfg(target_os = "windows")]
    let video_source = match args.source {
        SourceMode::Test => match args.test_source.clone() {
            Some(desc) => video::VideoSource::Custom(desc),
            None => video::VideoSource::TestPattern,
        },
        _ => {
            log::info!("Windows host capture active: DXGI Desktop Duplication (d3d11screencapturesrc)");
            video::VideoSource::WindowsDesktop
        }
    };

    #[cfg(target_os = "linux")]
    let mut host_config = config::HostConfig::load();
    // Captures through KWin itself (auto or kwin), so monitors-off streaming can act; also with no capture yet.
    #[cfg(target_os = "linux")]
    let mut kwin_source = false;
    // The source the Deck's encoder never uses while KWin has no monitor yet: a Hello then finds no capture.
    #[cfg(target_os = "linux")]
    let no_capture_yet = video::VideoSource::TestPattern;
    #[cfg(target_os = "linux")]
    let mut video_source = match args.source {
        SourceMode::Auto => match open_deck_capture(&args) {
            Ok(display::Start::Capture(kwin)) => {
                let node_id = kwin.node_id;
                log::info!(
                    "Auto-selected main monitor '{}' directly via KWin (zero confirmation dialog!)",
                    kwin.output_name
                );
                kwin_guard = Some(kwin);
                kwin_source = true;
                video::VideoSource::PipeWireNode(node_id)
            }
            Ok(display::Start::NoMonitor) => {
                kwin_source = true;
                no_capture_yet
            }
            Err(e) => {
                log::warn!("Direct KWin screencast unavailable ({e}); falling back to xdg-desktop-portal");
                let Some(src) = open_portal_source(false, args.reset_portal).await? else {
                    return Ok(());
                };
                src
            }
        },
        SourceMode::Kwin => {
            kwin_source = true;
            match open_deck_capture(&args)? {
                display::Start::Capture(kwin) => {
                    let node_id = kwin.node_id;
                    kwin_guard = Some(kwin);
                    video::VideoSource::PipeWireNode(node_id)
                }
                display::Start::NoMonitor => no_capture_yet,
            }
        }
        SourceMode::Portal => {
            let Some(src) = open_portal_source(false, args.reset_portal).await? else {
                return Ok(());
            };
            src
        }
        SourceMode::Virtual => {
            let Some(src) = open_portal_source(true, args.reset_portal).await? else {
                return Ok(());
            };
            src
        }
        SourceMode::Pipewire => {
            let node = args
                .pipewire_node
                .context("--pipewire-node <ID> is required when --source pipewire")?;
            video::VideoSource::PipeWireNode(node)
        }
        SourceMode::Test => match args.test_source.clone() {
            Some(desc) => video::VideoSource::Custom(desc),
            None => video::VideoSource::TestPattern,
        },
    };

    let mut virtual_input = if args.no_input {
        None
    } else {
        match input::VirtualInput::new() {
            Ok(v) => Some(v),
            Err(e) => {
                log::warn!("Virtual input disabled (/dev/uinput error: {e})");
                None
            }
        }
    };

    #[cfg(target_os = "linux")]
    let kwin_source = kwin_source;
    #[cfg(target_os = "linux")]
    let mut monitors_off = MonitorsOff::new(&args, kwin_source, kwin_guard.as_ref());
    #[cfg(target_os = "linux")]
    let mut web_server = if args.no_web || !host_config.web_enabled {
        if !args.no_web {
            log::info!("Browser client     : off (host.conf web=off)");
        }
        None
    } else {
        start_web_server(&args, web_source(kwin_source, &monitors_off.web_monitor, &video_source)).ok()
    };
    // A browser server being stopped on a thread of its own, so the main loop does not wait on it.
    #[cfg(target_os = "linux")]
    let mut web_stopping: Option<std::thread::JoinHandle<()>> = None;
    // Benchmarks and tests (--local-only) leave the user's runtime socket alone.
    #[cfg(target_os = "linux")]
    let (control_server, control_rx) = if args.local_only {
        (None, None)
    } else {
        let (tx, rx) = std::sync::mpsc::sync_channel::<control::ControlRequest>(control::QUEUE);
        match control::ControlServer::start(control::default_socket_path(), tx) {
            Ok(server) => {
                log::info!("Control socket     : {}", server.path().display());
                (Some(server), Some(rx))
            }
            Err(e) => {
                log::warn!("Control socket unavailable: {e:#}");
                (None, None)
            }
        }
    };

    let host_endpoints = if args.local_only {
        network::HostEndpoints::none()
    } else {
        network::HostEndpoints::start_background_discovery(args.port)
    };
    let mut steam_lib = steam::SteamLibrary::new();
    let initial_apps = steam_lib.build_app_list();
    log::info!(
        "Steam Launcher ready on '{}': {} installed games (+ Desktop)",
        initial_apps.host_name,
        initial_apps.apps.len().saturating_sub(1)
    );
    let (launcher, launcher_thread) = spawn_launcher(steam_lib, Arc::clone(&socket), psk.clone())?;
    let epoch = Instant::now();
    // Each packet wakes the loop; the checks below need far less often than that.
    // A game's force feedback upload waits for this poll in ioctl(EVIOCSFF), on the game's own thread.
    let mut rumble_poll = Every::new(Duration::from_millis(2), epoch);
    let mut watchdog = Every::new(Duration::from_millis(200), epoch);
    let mut recv_buf = vec![0u8; 65536];
    let mut session: Option<ActiveSession> = None;
    let mut seen_hello_nonces = NonceHistory::default();
    #[cfg(target_os = "linux")]
    let mut settings_gate = remote_settings::RemoteSettings::new(Instant::now());
    let mut told_mismatch: Option<Instant> = None;

    log::info!("Ready for Steam Deck / Windows DeckStream connections (LAN + Remote IPv6/Tailscale/UPnP)...");

    // This loop wakes for input, resend requests and pings; the default 50 µs timer slack would delay each wakeup.
    // Threads started from here on inherit it.
    #[cfg(target_os = "linux")]
    // SAFETY: PR_SET_TIMERSLACK takes a plain integer and changes only the calling thread's timer slack; the
    // unused arguments are zero, as prctl(2) asks.
    if unsafe { libc::prctl(libc::PR_SET_TIMERSLACK, 1, 0, 0, 0) } != 0 {
        log::warn!("Could not shorten the main loop's timer slack: {}", std::io::Error::last_os_error());
    }

    while !shutdown_requested() {
        // A new KWin capture (reopened, or the virtual display switched) needs the Deck's encoder restarted on it.
        #[cfg(target_os = "linux")]
        let mut kwin_reopened = false;
        #[cfg(target_os = "linux")]
        if let Some(ref rx) = control_rx {
            while let Ok((command, reply)) = rx.try_recv() {
                let web_source = web_source(kwin_source, &monitors_off.web_monitor, &video_source);
                let answer = handle_control(
                    command,
                    &mut host_config,
                    &mut web_server,
                    &mut web_stopping,
                    fallback_status(kwin_source, kwin_guard.as_ref()),
                    || start_web_server(&args, web_source),
                );
                // The client may have given up waiting; nothing more to do then.
                let _ = reply.try_send(answer);
            }
        }

        // Reopen the KWin capture after standby or a mode change; move the Deck to the virtual display when the
        // monitors are switched off, and back when one returns (`display::Fallback`).
        #[cfg(target_os = "linux")]
        if kwin_source && monitors_off.check.due(Instant::now()) {
            let streaming = session.is_some() || web_server.as_ref().is_some_and(|w| w.is_streaming());
            if follow_outputs(&mut monitors_off, &args, &host_config, streaming, &mut kwin_guard, &mut video_source) {
                kwin_reopened = true;
                // The new output may lie elsewhere on the desktop: touches follow it.
                update_pointer_area(&mut virtual_input, &kwin_guard);
            }
            // Back on a monitor: the layout changes again once the virtual output has gone.
            if monitors_off.layout_settled() {
                update_pointer_area(&mut virtual_input, &kwin_guard);
            }
        }
        #[cfg(target_os = "linux")]
        let kwin_is_closed = kwin_source && kwin_guard.as_ref().is_none_or(|k| k.is_closed());
        #[cfg(not(target_os = "linux"))]
        let (kwin_reopened, kwin_is_closed) = (false, false);

        let now = Instant::now();
        // A reopened capture needs its new encoder at once; everything else waits for its turn.
        let watchdog_due = watchdog.due(now) || kwin_reopened;

        // Forward any hardware game Force Feedback (FF_RUMBLE) events straight to Steam Deck HD haptics!
        if rumble_poll.due(now)
            && let Some(ref mut inp) = virtual_input
        {
            let rumbles = inp.poll_rumble();
            if !rumbles.is_empty()
                && let Some(ref s) = session
            {
                let dst = *s.client_addr.lock().unwrap();
                for (low, high, dur) in rumbles {
                    let pkt = encode_rumble(s.session_id, low, high, dur);
                    let _ = socket.send_to(&pkt, dst);
                    // A lost stop would leave the Deck shaking for the rest of the effect, up to a minute: it goes
                    // out twice.
                    if (low, high, dur) == (0, 0, 0) {
                        let _ = socket.send_to(&pkt, dst);
                    }
                }
            }
        }

        // Self-healing video pipeline watchdog: if KWin renegotiates a DRM modifier or PipeWire stalls
        // for >1.5s, restart ONLY the VideoEncoder seamlessly in <50ms (zero disconnect, zero audio drop!)
        if watchdog_due
            && let Some(ref mut s) = session
            && !kwin_is_closed
            && (kwin_reopened || s.last_heal_attempt.elapsed() >= Duration::from_secs(2))
        {
            let needs_heal = kwin_reopened || s.encoder.lock().unwrap().needs_restart();
            if needs_heal {
                s.last_heal_attempt = Instant::now();
                let cur_br = s.abr.lock().unwrap().decision(Instant::now()).target_bitrate_kbps;
                log::warn!(
                    "Video pipeline stalled/errored for session {} — auto-restarting hardware encoder ({}x{}@{}Hz {} @ {} kbps)...",
                    s.session_id,
                    s.width,
                    s.height,
                    s.fps,
                    s.codec.name(),
                    cur_br
                );
                // Stop old pipeline first so its PipeWire consumer & VA-API context release cleanly!
                s.encoder.lock().unwrap().stop();
                match video::VideoEncoder::start(
                    &video_source,
                    s.codec,
                    s.width,
                    s.height,
                    s.fps,
                    cur_br,
                    s.frame_tx.clone(),
                    Arc::clone(&s.frame_id_counter),
                    Arc::clone(&s.abr),
                ) {
                    Ok(mut new_enc) => {
                        new_enc.request_keyframe();
                        *s.encoder.lock().unwrap() = new_enc;
                        log::info!("Hardware video encoder self-healed cleanly!");
                    }
                    Err(e) => {
                        log::error!("Encoder self-heal failed (will retry in 2s): {e:?}");
                    }
                }
            }
        }

        // Self-healing audio pipeline watchdog (handles output device switch, DPMS, or PipeWire restart). Tearing
        // the pipeline down and starting it again (`pactl`, bus waits) blocks for 50-150 ms, which input, resend
        // requests and pings must not wait out, so both happen on a thread of their own.
        if watchdog_due
            && let Some(ref mut s) = session
            && let Some(ref audio_tx) = s.audio_tx
        {
            let test_tone = matches!(args.source, SourceMode::Test);
            match heal_in_background(
                "ds-audio-heal",
                &mut s.audio,
                &mut s.audio_heal_rx,
                &mut s.last_audio_heal,
                Duration::from_secs(2),
                audio::AudioEncoder::needs_restart,
                || {
                    let audio_tx = audio_tx.clone();
                    move || audio::AudioEncoder::start(test_tone, audio_tx)
                },
            ) {
                HealStep::Idle => {}
                HealStep::Started => log::debug!("Restarting the audio capture pipeline in the background"),
                HealStep::Healed => log::info!("Audio capture pipeline self-healed cleanly!"),
                HealStep::Failed(e) => log::warn!("Audio self-heal failed (will retry in 2s): {e:#}"),
            }
        }

        // Let go of everything when the input stops coming: whoever sits at this PC needs its mouse, and no game
        // character should run on for the eight seconds below. The client's next message restores what is held.
        if watchdog_due
            && let Some(ref mut s) = session
            && s.repeats_input
            && s.last_input_at.elapsed() > Duration::from_millis(700)
        {
            s.repeats_input = false;
            if let Some(ref mut inp) = virtual_input {
                inp.reset_all();
            }
        }

        // Expire idle session after 8s of client silence (survives brief mesh Wi-Fi roams!)
        if watchdog_due
            && let Some(ref s) = session
            && s.last_activity.elapsed() > Duration::from_secs(8)
        {
            log::info!(
                "Client {} timed out (sleep/disconnect) — pausing encoder until reconnect",
                *s.client_addr.lock().unwrap()
            );
            s.stop();
            if let Some(ref mut inp) = virtual_input {
                inp.reset_all();
            }
            session = None;
        }

        let (n, peer) = match socket.recv_from(&mut recv_buf) {
            Ok(x) => x,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(e) => {
                log::warn!("UDP recv error: {e}");
                continue;
            }
        };

        let pkt = &recv_buf[..n];
        let (ptype, pkt_sid, body) = match parse_header(pkt) {
            Ok(h) => h,
            Err(_) => {
                if let Some(theirs) = foreign_protocol_version(pkt) {
                    if told_mismatch.is_none_or(|t| t.elapsed() >= Duration::from_secs(30)) {
                        told_mismatch = Some(Instant::now());
                        log::warn!(
                            "{peer} runs a different DeckStream build (protocol v{theirs}, this host v{}): \
                             redeploy the client (scripts/deploy-to-steamdeck.sh) and restart the host so both match",
                            deckstream_proto::PROTOCOL_VERSION
                        );
                    }
                    // A probe gets an empty reply in our version, so a client newer than v2 can say what is wrong.
                    if pkt[4..8] == [0; 4] {
                        let _ = socket.send_to(&encode_pong_with_endpoints(0, 0, &[]), peer);
                    }
                }
                continue;
            }
        };
        if let Some(ref mut s) = session
            && s.session_id == pkt_sid
            && *s.client_addr.lock().unwrap() == peer
        {
            s.path.heard(Instant::now());
        }

        match ptype {
            PacketType::Ping => {
                if let Ok(ts) = decode_ping_pong(body) {
                    // Advertise live direct endpoints during pre-session probe (pkt_sid == 0).
                    // Never reply to unknown/expired non-zero session IDs so a client after host restart
                    // or session timeout sees silence immediately and reconnects cleanly.
                    if pkt_sid == 0 {
                        let pong = encode_pong_with_endpoints(0, ts, &host_endpoints.snapshot());
                        let _ = socket.send_to(&pong, peer);
                    } else if let Some(ref mut s) = session
                        && s.session_id == pkt_sid
                    {
                        let game_fps = s.encoder.lock().unwrap().game_fps();
                        let pong = encode_pong(pkt_sid, ts, game_fps);
                        let _ = socket.send_to(&pong, peer);
                        let now = Instant::now();
                        s.last_activity = now;
                        // A new address (another path, or the Deck's Wi-Fi got another one) takes the stream once
                        // the old one has gone quiet.
                        let mut cur = s.client_addr.lock().unwrap();
                        if s.path.ping(now, ts, *cur != peer) {
                            log::info!("Client moved: {} -> {}", *cur, peer);
                            *cur = peer;
                        }
                    }
                }
            }

            PacketType::Hello => {
                let hello = match decode_hello(body) {
                    Ok(h) => h,
                    Err(e) => {
                        log::warn!("Malformed Hello from {peer}: {e}");
                        continue;
                    }
                };
                if !verify_handshake_tag(&psk, "HELLO", &hello.nonce, b"", &hello.auth_tag) {
                    log::warn!("Rejected unauthorized Hello from {peer} (bad PSK)");
                    continue;
                }

                // A retry of the Hello that started this session gets its Welcome again, but only at the address
                // that sent the Hello: a copy from anywhere else must not take the stream.
                if let Some(ref mut cur) = session
                    && cur.client_nonce == hello.nonce
                {
                    if *cur.client_addr.lock().unwrap() == peer {
                        cur.last_activity = Instant::now();
                        cur.path.heard(Instant::now());
                        let _ = socket.send_to(&cur.welcome_packet, peer);
                    } else {
                        log::warn!("Ignored a copy of the running session's Hello from {peer}");
                    }
                    continue;
                }
                if seen_hello_nonces.contains(&hello.nonce) {
                    log::warn!("Rejected a replayed Hello from {peer}: its nonce already started a session");
                    continue;
                }
                // Remembered before anything is torn down, so that a copy can never end a session either.
                seen_hello_nonces.insert(hello.nonce);

                // Stop and fully join any existing session BEFORE starting the new encoder!
                if let Some(prev) = session.take() {
                    drop(prev);
                    if let Some(ref mut inp) = virtual_input {
                        inp.reset_all();
                    }
                }
                // With every monitor off, the virtual display is made now, so the encoder starts at its size.
                #[cfg(target_os = "linux")]
                if kwin_source {
                    follow_outputs(&mut monitors_off, &args, &host_config, true, &mut kwin_guard, &mut video_source);
                    if kwin_guard.is_none() {
                        log::warn!(
                            "No picture for {peer}: no monitor, and no virtual display (monitors-off streaming {})",
                            if host_config.virtual_display { "could not make one yet" } else { "is off" }
                        );
                        continue;
                    }
                }

                let width = hello.width.clamp(640, 2560);
                let height = hello.height.clamp(400, 1600);
                #[cfg(target_os = "linux")]
                let (width, height) = match kwin_guard.as_ref().and_then(|k| k.size) {
                    Some(source) => fit_stream_size((width, height), source),
                    None => (width, height),
                };
                let fps = hello.fps.clamp(30, 120);
                let mut codec = hello.preferred_codec;
                let max_br = hello.max_bitrate_kbps.min(args.max_bitrate).max(args.min_bitrate);
                // Start cleanly at <=24 Mbps so next-room Wi-Fi never floods on frame 1;
                // fast LAN/Wired ramps up to full max_br smoothly in ~2s!
                let init_cap = 24_000u64.clamp(args.min_bitrate as u64, max_br as u64);
                let init_br = ((max_br as u64 * 50) / 100)
                    .clamp(args.min_bitrate as u64, init_cap) as u32;
                let session_id: u32 = rand::random::<u32>().max(1);
                let server_nonce: [u8; 16] = rand::random();
                let mut welcome_extra = [0u8; 20];
                welcome_extra[..4].copy_from_slice(&session_id.to_le_bytes());
                welcome_extra[4..20].copy_from_slice(&hello.nonce);
                let auth_tag = handshake_tag(&psk, "WELCOME", &server_nonce, &welcome_extra);

                let (frame_tx, frame_rx) = video::frame_channel();
                let frame_id_counter = Arc::new(std::sync::atomic::AtomicU32::new(1));
                let abr = Arc::new(Mutex::new(AbrController::new(init_br, args.min_bitrate, max_br, fps)));
                let encoder = match video::VideoEncoder::start(
                    &video_source,
                    codec,
                    width,
                    height,
                    fps,
                    init_br,
                    frame_tx.clone(),
                    Arc::clone(&frame_id_counter),
                    Arc::clone(&abr),
                ) {
                    Ok(enc) => Arc::new(Mutex::new(enc)),
                    Err(e) if codec == VideoCodec::Hevc10 => {
                        log::warn!("10-bit HEVC10 unavailable on host ({e}); falling back cleanly to 8-bit HEVC");
                        codec = VideoCodec::Hevc;
                        match video::VideoEncoder::start(
                            &video_source,
                            codec,
                            width,
                            height,
                            fps,
                            init_br,
                            frame_tx.clone(),
                            Arc::clone(&frame_id_counter),
                            Arc::clone(&abr),
                        ) {
                            Ok(enc) => Arc::new(Mutex::new(enc)),
                            Err(e2) => {
                                log::error!("Failed to start fallback HEVC encoder: {e2:?}");
                                continue;
                            }
                        }
                    }
                    Err(e) => {
                        log::error!("Failed to start video encoder: {e:?}");
                        continue;
                    }
                };

                log::info!(
                    "Authenticated client {peer}: session={session_id} {width}x{height}@{fps}Hz codec={} max={}kbps init={}kbps",
                    codec.name(),
                    max_br,
                    init_br
                );

                // Asked anew each time: monitors may have been moved around since the last session.
                #[cfg(target_os = "linux")]
                update_pointer_area(&mut virtual_input, &kwin_guard);

                let retransmit_cache = Arc::new(Mutex::new(ShardRetransmitCache::new(RETRANSMIT_CACHE_SHARDS)));
                let stop_flag = Arc::new(AtomicBool::new(false));
                let client_addr_shared = Arc::new(Mutex::new(peer));

                // Spawn A-MPDU-batched, zero-spin `sendmmsg` video sender thread + immediate per-batch NACK cache
                let video_thread = {
                    let sock = Arc::clone(&socket);
                    let abr_c = Arc::clone(&abr);
                    let cache_c = Arc::clone(&retransmit_cache);
                    let stop_c = Arc::clone(&stop_flag);
                    let peer_c = Arc::clone(&client_addr_shared);
                    std::thread::Builder::new()
                        .name("ds-video-tx".into())
                        .spawn(move || {
                            // Eliminate Linux default 50µs timer coalescing slack for microsecond-accurate A-MPDU pacing!
                            #[cfg(target_os = "linux")]
                            unsafe {
                                libc::prctl(libc::PR_SET_TIMERSLACK, 1, 0, 0, 0);
                            }
                            let mut fec = FecCodecCache::new();
                            let pacer = FramePacer::new(fps);
                            let mut packet_seq = 1u32;

                            while !stop_c.load(Ordering::Relaxed) {
                                let frame = match frame_rx.recv_timeout(Duration::from_millis(50)) {
                                    Ok(f) => f,
                                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                                };
                                let frame_id = frame.frame_id;

                                let decision = abr_c.lock().unwrap().decision(Instant::now());
                                let parity = parity_for(
                                    frame.data.len().div_ceil(MAX_SHARD_PAYLOAD),
                                    decision.protect_loss,
                                    frame.is_keyframe,
                                );

                                let (data_shards, parity_shards, shards) = match fec
                                    .encode_frame_with_headroom(
                                        &frame.data,
                                        parity,
                                        VIDEO_SHARD_OVERHEAD,
                                    ) {
                                    Ok(x) => x,
                                    Err(e) => {
                                        log::warn!("FEC encode error: {e}");
                                        continue;
                                    }
                                };

                                let total = shards.len();
                                let plan = pacer.plan_frame(total, decision.link_class, frame.is_keyframe);
                                let dst = *peer_c.lock().unwrap();
                                let flags = if frame.is_keyframe {
                                    VIDEO_FLAG_KEYFRAME
                                } else {
                                    0
                                };
                                let frame_len = frame.data.len() as u32;

                                let mut next_send = Instant::now();
                                let mut sent_bytes = 0usize;

                                // Shards come with room for the headers in front: each becomes its datagram in place.
                                let batch_size = plan.batch_size.max(1);
                                let mut shard_iter = shards.into_iter().enumerate();
                                for batch_i in 0..total.div_ceil(batch_size) {
                                    if stop_c.load(Ordering::Relaxed) {
                                        break;
                                    }
                                    if batch_i > 0 && !plan.batch_spacing.is_zero() {
                                        next_send += plan.batch_spacing;
                                        FramePacer::sleep_until(next_send);
                                        if stop_c.load(Ordering::Relaxed) {
                                            break;
                                        }
                                    }
                                    let send_time_us = epoch.elapsed().as_micros() as u32;
                                    let mut batch_pkts: Vec<(u16, Arc<Vec<u8>>)> =
                                        Vec::with_capacity(batch_size.min(total));
                                    for (i, mut shard) in shard_iter.by_ref().take(batch_size) {
                                        let idx = i as u16;
                                        let hdr = VideoShardHeader {
                                            frame_id,
                                            packet_seq,
                                            send_time_us,
                                            frame_len,
                                            shard_idx: idx,
                                            data_shards,
                                            parity_shards,
                                            flags,
                                        };
                                        write_video_shard_header(&mut shard, session_id, &hdr);
                                        batch_pkts.push((idx, Arc::new(shard)));
                                        packet_seq = packet_seq.wrapping_add(1);
                                    }
                                    let mut slices: [&[u8]; 16] = [&[]; 16];
                                    for group in batch_pkts.chunks(slices.len()) {
                                        for (slot, (_, datagram)) in slices.iter_mut().zip(group) {
                                            *slot = &datagram[..];
                                        }
                                        sent_bytes +=
                                            send_udp_batch(&sock, dst, &slices[..group.len()]);
                                    }
                                    // Insert IMMEDIATELY after sending each batch so early NACKs NEVER miss the cache!
                                    cache_c.lock().unwrap().insert_batch(frame_id, batch_pkts);
                                }
                                if sent_bytes > 0 {
                                    abr_c.lock().unwrap().on_frame_sent(
                                        packet_seq.wrapping_sub(1),
                                        sent_bytes,
                                        Instant::now(),
                                    );
                                }
                            }
                            log::debug!("Video sender thread exited for session {session_id}");
                        })?
                };

                // Spawn low-latency 10ms 160kbps Opus audio sender thread with RFC-2198 previous-frame piggyback
                let mut audio_tx_opt = None;
                let mut audio_thread = None;
                let audio_enc = if !args.no_audio {
                    let (audio_tx, audio_rx) = mpsc::sync_channel::<Vec<u8>>(16);
                    // The sender runs even when capture cannot start yet: the audio watchdog keeps retrying, and
                    // the pipeline it starts sends into this same channel.
                    let aenc = match audio::AudioEncoder::start(
                        matches!(args.source, SourceMode::Test),
                        audio_tx.clone(),
                    ) {
                        Ok(aenc) => Some(aenc),
                        Err(e) => {
                            log::warn!("Audio capture unavailable ({e:#}); retrying in the background");
                            None
                        }
                    };
                    audio_tx_opt = Some(audio_tx);
                    let sock = Arc::clone(&socket);
                    let stop_c = Arc::clone(&stop_flag);
                    let peer_c = Arc::clone(&client_addr_shared);
                    audio_thread = Some(
                        std::thread::Builder::new()
                            .name("ds-audio-tx".into())
                            .spawn(move || {
                                let mut seq = 1u32;
                                let mut prev_opus: Option<Vec<u8>> = None;
                                while !stop_c.load(Ordering::Relaxed) {
                                    let opus = match audio_rx
                                        .recv_timeout(Duration::from_millis(50))
                                    {
                                        Ok(d) => d,
                                        Err(mpsc::RecvTimeoutError::Timeout) => {
                                            prev_opus = None;
                                            continue;
                                        }
                                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                                    };
                                    let ts = epoch.elapsed().as_micros() as u32;
                                    let pkt = encode_audio_frame_redundant(
                                        session_id,
                                        seq,
                                        ts,
                                        &opus,
                                        prev_opus.as_deref(),
                                    );
                                    let dst = *peer_c.lock().unwrap();
                                    let _ = sock.send_to(&pkt, dst);
                                    prev_opus = Some(opus);
                                    seq = seq.wrapping_add(1);
                                }
                            })?,
                    );
                    aenc
                } else {
                    None
                };

                // Send Welcome!
                let welcome = WelcomePayload {
                    session_id,
                    width,
                    height,
                    fps,
                    codec,
                    initial_bitrate_kbps: init_br,
                    nonce: server_nonce,
                    auth_tag,
                };
                let welcome_packet = encode_welcome(&welcome);
                let _ = socket.send_to(&welcome_packet, peer);

                session = Some(ActiveSession {
                    session_id,
                    client_nonce: hello.nonce,
                    welcome_packet,
                    client_addr: client_addr_shared,
                    cipher: InputCipher::new_with_nonces(
                        &psk,
                        session_id,
                        Some(&hello.nonce),
                        Some(&server_nonce),
                    ),
                    abr,
                    encoder,
                    frame_tx,
                    frame_id_counter,
                    width,
                    height,
                    fps,
                    codec,
                    retransmit_cache,
                    audio: audio_enc,
                    audio_tx: audio_tx_opt,
                    last_audio_heal: Instant::now(),
                    audio_heal_rx: None,
                    stop_flag,
                    video_thread: Some(video_thread),
                    audio_thread,
                    started_at: Instant::now(),
                    last_activity: Instant::now(),
                    path: ClientPath::new(Instant::now()),
                    last_heal_attempt: Instant::now(),
                    input_window: InputReplayWindow::default(),
                    last_gamepad_seq: None,
                    last_held_seq: None,
                    last_input_at: Instant::now(),
                    repeats_input: false,
                    report: QualityReport::new(0),
                });
            }

            PacketType::Feedback => {
                if let Some(ref mut s) = session
                    && s.sent_by(pkt_sid, peer)
                    && let Ok(fb) = decode_feedback(body)
                {
                    s.last_activity = Instant::now();
                    web::rate::note_deck_feedback(fb.queue_min_us);
                    let decision = s.abr.lock().unwrap().on_feedback(&fb, Instant::now());
                    s.encoder
                        .lock()
                        .unwrap()
                        .update_rate(decision.target_bitrate_kbps);
                    let frame_id = s.frame_id_counter.load(Ordering::Relaxed);
                    s.report.add(&fb, decision.target_bitrate_kbps, frame_id, &s.encoder);
                    log::trace!(
                        "fb queue={:?}us recv={}kbps loss={}permille -> target={} kbps protect={:.3} {:?}",
                        fb.queue_min_us,
                        fb.recv_bitrate_kbps,
                        fb.loss_permille,
                        decision.target_bitrate_kbps,
                        decision.protect_loss,
                        decision.state
                    );
                }
            }

            PacketType::KeyframeReq => {
                if let Some(ref mut s) = session
                    && s.sent_by(pkt_sid, peer)
                {
                    s.last_activity = Instant::now();
                    // Requests in the first moments are just the client waiting for its first frame.
                    if s.started_at.elapsed() >= Duration::from_millis(1500) {
                        s.abr.lock().unwrap().on_keyframe_request();
                    }
                    s.encoder.lock().unwrap().request_keyframe();
                }
            }

            PacketType::Nack => {
                // Only to the client's own address: a request is a few bytes, the shards it asks for up to hundreds
                // of times as many.
                if let Some(ref mut s) = session
                    && s.sent_by(pkt_sid, peer)
                    && let Ok((frame_id, missing_shards)) = decode_nack(body)
                {
                    s.last_activity = Instant::now();
                    let dst = peer;
                    // Only the handles under the lock: the video thread inserts into it after every batch.
                    let shards: Vec<Arc<Vec<u8>>> = {
                        let cache = s.retransmit_cache.lock().unwrap();
                        missing_shards.into_iter().filter_map(|idx| cache.get(frame_id, idx)).collect()
                    };
                    let resent = shards.len();
                    if resent > 0 {
                        let to_send: Vec<&[u8]> = shards.iter().map(|p| &p[..]).collect();
                        let bytes = send_udp_batch(&socket, dst, &to_send);
                        if bytes > 0 {
                            s.abr.lock().unwrap().on_retransmit(bytes);
                        }
                    }
                    log::debug!("NACK frame={frame_id}: retransmitted {resent} shards");
                }
            }

            PacketType::SetBitrateCap => {
                if let Some(ref mut s) = session
                    && s.sent_by(pkt_sid, peer)
                    && let Ok(new_cap) = decode_set_bitrate_cap(body)
                {
                    s.last_activity = Instant::now();
                    let clamped = new_cap.clamp(args.min_bitrate, args.max_bitrate);
                    let decision = {
                        let mut abr = s.abr.lock().unwrap();
                        abr.set_max_bitrate_kbps(clamped);
                        abr.decision(Instant::now())
                    };
                    s.encoder
                        .lock()
                        .unwrap()
                        .force_update_rate(decision.target_bitrate_kbps);
                    log::info!("Client adjusted live bitrate cap -> {clamped} kbps");
                }
            }

            // Authenticated here, so that only the paired client's requests take a place in the launcher's queue.
            PacketType::AppListReq => {
                if let Ok((nonce, auth_tag)) = decode_app_list_req(body) {
                    if !verify_handshake_tag(&psk, "APPLIST", &nonce, b"", &auth_tag) {
                        log::warn!("Rejected unauthorized AppListReq from {peer} (bad PSK)");
                        continue;
                    }
                    queue_launcher_job(&launcher, LauncherJob::AppList { peer, nonce }, peer);
                }
            }

            PacketType::CoverArtReq => {
                if let Ok((app_id, want_chunk, nonce, auth_tag)) = decode_cover_art_req(body) {
                    if !verify_handshake_tag(
                        &psk,
                        "COVERART",
                        &nonce,
                        &app_id.to_le_bytes(),
                        &auth_tag,
                    ) {
                        log::warn!("Rejected unauthorized CoverArtReq from {peer} (bad PSK)");
                        continue;
                    }
                    queue_launcher_job(&launcher, LauncherJob::CoverArt { peer, app_id, want_chunk }, peer);
                }
            }

            PacketType::LaunchApp => {
                if let Ok((app_id, nonce, auth_tag)) = decode_launch_app(body) {
                    if !verify_handshake_tag(
                        &psk,
                        "LAUNCH",
                        &nonce,
                        &app_id.to_le_bytes(),
                        &auth_tag,
                    ) {
                        log::warn!("Rejected unauthorized LaunchApp from {peer} (bad PSK)");
                        continue;
                    }
                    queue_launcher_job(&launcher, LauncherJob::Launch { peer, app_id, nonce }, peer);
                }
            }

            // Host settings from the launcher take the control socket's path through `handle_control`.
            #[cfg(target_os = "linux")]
            PacketType::SettingsReq => {
                let now = Instant::now();
                let req = match decode_settings_req(&psk, body) {
                    Ok(req) => req,
                    Err(e) => {
                        settings_gate.turn_away(peer, &e, now);
                        continue;
                    }
                };
                let answer = match settings_gate.check(&req, now) {
                    remote_settings::Verdict::Drop(why) => {
                        settings_gate.turn_away(peer, &why, now);
                        continue;
                    }
                    remote_settings::Verdict::Stale => None,
                    remote_settings::Verdict::Run(command) => {
                        let web_source = web_source(kwin_source, &monitors_off.web_monitor, &video_source);
                        let answer = handle_control(
                            command,
                            &mut host_config,
                            &mut web_server,
                            &mut web_stopping,
                            fallback_status(kwin_source, kwin_guard.as_ref()),
                            || start_web_server(&args, web_source),
                        );
                        if command != control::ControlCommand::Status {
                            log::info!("{peer} changed a host setting from the launcher ({command:?}): {answer}");
                        }
                        Some(answer)
                    }
                };
                let challenge = settings_gate.challenge(now);
                let reply = remote_settings::reply(
                    req.nonce,
                    challenge,
                    answer.as_deref(),
                    web_server.is_some(),
                    host_config.virtual_display,
                );
                let _ = socket.send_to(&encode_settings_reply(&psk, &reply), peer);
            }

            PacketType::InputEncrypted => {
                if let Some(ref mut s) = session
                    && s.session_id == pkt_sid
                    && let Ok((seq, ct)) = decode_input_encrypted(body)
                    && let Some(ev) = open_input(&mut s.input_window, &s.cipher, s.session_id, seq, ct)
                {
                    let now = Instant::now();
                    s.last_activity = now;
                    s.last_input_at = now;
                    s.repeats_input |= matches!(ev, InputEvent::Held(_));
                    if input_is_current(&ev, seq, &mut s.last_gamepad_seq, &mut s.last_held_seq)
                        && let Some(ref mut inp) = virtual_input
                    {
                        let _ = inp.apply(ev);
                    }
                }
            }

            PacketType::Disconnect => {
                if let Some(ref s) = session
                    && s.sent_by(pkt_sid, peer)
                {
                    log::info!("Client {peer} disconnected cleanly");
                    session = None;
                    if let Some(ref mut inp) = virtual_input {
                        inp.reset_all();
                    }
                }
            }

            _ => {}
        }
    }

    log::info!("Shutdown signal received — releasing virtual input and capture cleanly");
    drop(session);
    #[cfg(target_os = "linux")]
    {
        drop(control_server);
        drop(web_server);
        if let Some(stopping) = web_stopping
            && stopping.join().is_err()
        {
            log::error!("Browser server stop thread panicked");
        }
    }
    if let Some(ref mut inp) = virtual_input {
        inp.reset_all();
    }
    // The worker finishes what is queued, then sees the channel closed.
    drop(launcher);
    if launcher_thread.join().is_err() {
        log::error!("Launcher thread panicked");
    }
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::{
        Every, HealStep, InputReplayWindow, LauncherJob, NonceHistory, ShardRetransmitCache, bind_dual_stack_udp,
        fit_stream_size, from_session_client, heal_in_background, input_is_current, open_input, queue_launcher_job,
        spawn_launcher,
    };
    use super::{config, control, display, handle_control};
    use deckstream_proto::crypto::InputCipher;
    use deckstream_proto::packet::{
        GamepadState, HeldInput, InputEvent, PacketType, decode_app_list_chunk, parse_header,
    };
    use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
    use std::os::fd::AsRawFd;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// A pipeline stand-in that reports which thread dropped it.
    struct Pipeline {
        generation: u32,
        dropped_on: std::sync::mpsc::Sender<Option<String>>,
    }

    impl Drop for Pipeline {
        fn drop(&mut self) {
            let _ = self.dropped_on.send(std::thread::current().name().map(str::to_owned));
        }
    }

    /// Steps the watchdog until the background restart is done, as the main loop would every 200 ms.
    fn step_until_done(
        current: &mut Option<Pipeline>,
        pending: &mut Option<std::sync::mpsc::Receiver<anyhow::Result<Pipeline>>>,
        last_try: &mut Instant,
    ) -> HealStep {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let step = heal_in_background(
                "ds-test-heal",
                current,
                pending,
                last_try,
                Duration::ZERO,
                |_| true,
                || -> Box<dyn FnOnce() -> anyhow::Result<Pipeline> + Send> { panic!("restarted twice") },
            );
            if !matches!(step, HealStep::Idle) {
                return step;
            }
            assert!(Instant::now() < deadline, "the restart never finished");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn audio_heal_never_blocks_the_loop_and_runs_one_restart_at_a_time() {
        let (dropped_tx, dropped_rx) = std::sync::mpsc::channel();
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let mut current = Some(Pipeline { generation: 1, dropped_on: dropped_tx.clone() });
        let mut pending = None;
        let mut last_try = Instant::now() - Duration::from_secs(10);

        // A healthy pipeline is left alone.
        let step = heal_in_background(
            "ds-test-heal",
            &mut current,
            &mut pending,
            &mut last_try,
            Duration::from_secs(2),
            |p: &Pipeline| p.generation != 1,
            || -> Box<dyn FnOnce() -> anyhow::Result<Pipeline> + Send> { panic!("healthy pipeline restarted") },
        );
        assert!(matches!(step, HealStep::Idle), "{step:?}");
        assert!(pending.is_none());

        // A stale one is restarted on its own thread, which first drops the old pipeline.
        let restart_dropped_on = dropped_tx.clone();
        let started_at = Instant::now();
        let step = heal_in_background(
            "ds-test-heal",
            &mut current,
            &mut pending,
            &mut last_try,
            Duration::from_secs(2),
            |p: &Pipeline| p.generation == 1,
            move || {
                move || {
                    // Stands for pactl and the bus waits: blocks until the test lets it go.
                    gate.recv().unwrap();
                    Ok(Pipeline { generation: 2, dropped_on: restart_dropped_on })
                }
            },
        );
        assert!(matches!(step, HealStep::Started), "{step:?}");
        assert!(current.is_none());
        assert!(pending.is_some());
        assert_eq!(dropped_rx.recv_timeout(Duration::from_secs(5)).unwrap().as_deref(), Some("ds-test-heal"));

        // While it runs, the loop is never held up, and asking again starts nothing new (the restart closure
        // panics if called), even with no retry interval.
        for _ in 0..20 {
            let step = heal_in_background(
                "ds-test-heal",
                &mut current,
                &mut pending,
                &mut last_try,
                Duration::ZERO,
                |_| true,
                || -> Box<dyn FnOnce() -> anyhow::Result<Pipeline> + Send> { panic!("restarted twice") },
            );
            assert!(matches!(step, HealStep::Idle), "{step:?}");
            assert!(current.is_none());
        }
        assert!(started_at.elapsed() < Duration::from_secs(1), "the loop waited for the restart");

        release.send(()).unwrap();
        let step = step_until_done(&mut current, &mut pending, &mut last_try);
        assert!(matches!(step, HealStep::Healed), "{step:?}");
        assert_eq!(current.as_ref().map(|p| p.generation), Some(2));
        assert!(pending.is_none());

        // A failed restart is reported, leaves nothing in place, and the next try waits for the interval.
        let failed_at = Instant::now();
        let step = heal_in_background(
            "ds-test-heal",
            &mut current,
            &mut pending,
            &mut last_try,
            Duration::ZERO,
            |_| true,
            || || -> anyhow::Result<Pipeline> { anyhow::bail!("no audio device") },
        );
        assert!(matches!(step, HealStep::Started), "{step:?}");
        assert_eq!(dropped_rx.recv_timeout(Duration::from_secs(5)).unwrap().as_deref(), Some("ds-test-heal"));
        let step = step_until_done(&mut current, &mut pending, &mut last_try);
        assert!(matches!(&step, HealStep::Failed(e) if e.to_string() == "no audio device"), "{step:?}");
        assert!(current.is_none() && pending.is_none());
        assert!(last_try >= failed_at, "a failure restarts the retry interval");
        let step = heal_in_background(
            "ds-test-heal",
            &mut current,
            &mut pending,
            &mut last_try,
            Duration::from_secs(3600),
            |_| true,
            || -> Box<dyn FnOnce() -> anyhow::Result<Pipeline> + Send> { panic!("retried too soon") },
        );
        assert!(matches!(step, HealStep::Idle), "{step:?}");
    }

    #[test]
    fn audio_that_failed_to_start_with_the_session_is_started_by_the_watchdog() {
        let (dropped_tx, _dropped_rx) = std::sync::mpsc::channel();
        // The session began without audio: capture could not start at Hello.
        let mut current: Option<Pipeline> = None;
        let mut pending = None;
        let mut last_try = Instant::now();

        // Not before the retry interval has passed since the session started.
        let step = heal_in_background(
            "ds-test-heal",
            &mut current,
            &mut pending,
            &mut last_try,
            Duration::from_secs(3600),
            |_| false,
            || -> Box<dyn FnOnce() -> anyhow::Result<Pipeline> + Send> { panic!("started before the interval") },
        );
        assert!(matches!(step, HealStep::Idle), "{step:?}");
        assert!(current.is_none() && pending.is_none());

        // Then a missing pipeline is started even though nothing reports it as needing a restart.
        let step = heal_in_background(
            "ds-test-heal",
            &mut current,
            &mut pending,
            &mut last_try,
            Duration::ZERO,
            |_| false,
            move || move || Ok(Pipeline { generation: 1, dropped_on: dropped_tx }),
        );
        assert!(matches!(step, HealStep::Started), "{step:?}");
        let step = step_until_done(&mut current, &mut pending, &mut last_try);
        assert!(matches!(step, HealStep::Healed), "{step:?}");
        assert_eq!(current.as_ref().map(|p| p.generation), Some(1));

        // Once running and healthy, it is left alone.
        let step = heal_in_background(
            "ds-test-heal",
            &mut current,
            &mut pending,
            &mut last_try,
            Duration::ZERO,
            |_| false,
            || -> Box<dyn FnOnce() -> anyhow::Result<Pipeline> + Send> { panic!("healthy pipeline restarted") },
        );
        assert!(matches!(step, HealStep::Idle), "{step:?}");
    }

    /// A socket on `addr` that is told the traffic class of what arrives.
    fn receiver(addr: &str) -> UdpSocket {
        let rx = UdpSocket::bind(addr).unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let on: libc::c_int = 1;
        let (level, name) = if addr.starts_with('[') {
            (libc::IPPROTO_IPV6, libc::IPV6_RECVTCLASS)
        } else {
            (libc::IPPROTO_IP, libc::IP_RECVTOS)
        };
        let set = unsafe {
            libc::setsockopt(rx.as_raw_fd(), level, name, (&on as *const libc::c_int).cast(), size_of_val(&on) as _)
        };
        assert_eq!(set, 0);
        rx
    }

    /// Traffic class of the next datagram, as the receiving kernel saw it in the IP header.
    fn received_class(rx: &UdpSocket) -> u8 {
        let mut data = [0u8; 64];
        let mut control = [0u64; 16];
        let mut iov = libc::iovec { iov_base: data.as_mut_ptr().cast(), iov_len: data.len() };
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = size_of_val(&control) as _;
        assert!(unsafe { libc::recvmsg(rx.as_raw_fd(), &mut msg, 0) } > 0, "nothing arrived");
        let mut cmsg = unsafe { libc::CMSG_FIRSTHDR(&msg) };
        while !cmsg.is_null() {
            let (level, kind, value) = unsafe { ((*cmsg).cmsg_level, (*cmsg).cmsg_type, libc::CMSG_DATA(cmsg)) };
            match (level, kind) {
                (libc::IPPROTO_IP, libc::IP_TOS) => return unsafe { *value },
                (libc::IPPROTO_IPV6, libc::IPV6_TCLASS) => return unsafe { value.cast::<i32>().read_unaligned() } as u8,
                _ => cmsg = unsafe { libc::CMSG_NXTHDR(&msg, cmsg) },
            }
        }
        panic!("the datagram came without its traffic class");
    }

    #[test]
    fn the_stream_stays_while_the_client_probes_other_paths() {
        let t0 = std::time::Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut path = super::ClientPath::new(t0);
        // Pings on the LAN every 60 ms; after a bad moment the client also pings over Tailscale and IPv6.
        for n in 1..20u64 {
            path.heard(ms(n * 60));
            assert!(!path.ping(ms(n * 60), n * 60_000, false));
            assert!(!path.ping(ms(n * 60 + 5), n * 60_000 + 1, true), "followed a probe at {} ms", n * 60);
        }
    }

    #[test]
    fn the_stream_follows_a_client_that_moved_and_not_its_late_packets() {
        let t0 = std::time::Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut path = super::ClientPath::new(t0);
        path.heard(ms(100));
        assert!(!path.ping(ms(100), 100_000, false));
        // Nothing more on the old address; the client's pings arrive from the new one.
        assert!(!path.ping(ms(400), 400_000, true), "too early: the old path may only have stalled");
        assert!(path.ping(ms(700), 700_000, true));
        path.heard(ms(760));
        assert!(!path.ping(ms(760), 760_000, false));
        // A ping that sat in the old path's queue for a second.
        assert!(!path.ping(ms(1_400), 300_000, true));
    }

    #[test]
    fn a_stray_ping_stamped_far_ahead_does_not_pin_the_stream() {
        let t0 = std::time::Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut path = super::ClientPath::new(t0);
        path.heard(ms(100));
        assert!(!path.ping(ms(100), 100_000, false));
        // A forged ping from another address while the client is busy on its own.
        assert!(!path.ping(ms(150), u64::MAX, true));
        for n in 2..6u64 {
            path.heard(ms(n * 60 + 100));
            assert!(!path.ping(ms(n * 60 + 100), n * 60_000 + 100_000, false));
        }
        // The client really moves: once the old address is quiet, its next ping takes the stream.
        assert!(!path.ping(ms(500), 500_000, true), "too early: the old path may only have stalled");
        assert!(path.ping(ms(900), 900_000, true), "the forged ping kept the client from moving");
        // And an older ping from yet another address does not take it back.
        assert!(!path.ping(ms(1_500), 800_000, true));
    }

    #[test]
    fn control_packets_count_only_from_the_clients_address() {
        let client: SocketAddr = "[::ffff:192.168.1.20]:40000".parse().unwrap();
        let addr = std::sync::Mutex::new(client);
        assert!(from_session_client(7, &addr, 7, client));
        // Same session id, copied by someone else on the network.
        assert!(!from_session_client(7, &addr, 7, "[::ffff:192.168.1.66]:40000".parse().unwrap()));
        assert!(!from_session_client(7, &addr, 7, "[::ffff:192.168.1.20]:40001".parse().unwrap()));
        // The client's address with another session's id.
        assert!(!from_session_client(7, &addr, 8, client));
        // After the client moved, its new address counts and the old one no longer does.
        let moved: SocketAddr = "[fd7a:115c:a1e0::5]:40000".parse().unwrap();
        *addr.lock().unwrap() = moved;
        assert!(from_session_client(7, &addr, 7, moved));
        assert!(!from_session_client(7, &addr, 7, client));
    }

    #[test]
    fn hello_nonces_are_remembered_and_the_oldest_forgotten_first() {
        let nonce = |i: u32| {
            let mut n = [0u8; 16];
            n[..4].copy_from_slice(&i.to_le_bytes());
            n
        };
        let mut history = NonceHistory::default();
        assert!(!history.contains(&nonce(0)));
        history.insert(nonce(0));
        assert!(history.contains(&nonce(0)), "a replayed Hello was not recognized");
        // Inserting it again does not use up another place.
        history.insert(nonce(0));
        for i in 1..NonceHistory::CAPACITY as u32 {
            history.insert(nonce(i));
        }
        assert_eq!(history.seen.len(), NonceHistory::CAPACITY);
        assert!(history.contains(&nonce(0)) && history.contains(&nonce(255)));
        // One more pushes out the oldest, and never more than the capacity is kept.
        history.insert(nonce(256));
        assert_eq!(history.seen.len(), NonceHistory::CAPACITY);
        assert!(!history.contains(&nonce(0)));
        assert!(history.contains(&nonce(1)) && history.contains(&nonce(256)));
    }

    #[test]
    fn packets_leave_marked_for_wifi_priority() {
        let host = bind_dual_stack_udp(0, false).unwrap();
        let (v4, v6) = (receiver("127.0.0.1:0"), receiver("[::1]:0"));
        let v4_port = v4.local_addr().unwrap().port();
        // How a Deck on the LAN looks to the host's socket: an IPv4 address in IPv6 form.
        host.send_to(b"frame", SocketAddr::from((Ipv4Addr::LOCALHOST.to_ipv6_mapped(), v4_port))).unwrap();
        host.send_to(b"frame", v6.local_addr().unwrap()).unwrap();
        let af41 = 34 << 2;
        assert_eq!(received_class(&v4), af41, "IPv4");
        assert_eq!(received_class(&v6), af41, "IPv6");
    }

    #[test]
    fn retransmit_cache_evicts_oldest_and_returns_shared_slices() {
        let shard = |n: u8| -> Arc<Vec<u8>> { Arc::new(vec![n; 3]) };
        let mut cache = ShardRetransmitCache::new(4);
        cache.insert_batch(1, vec![(0, shard(10)), (1, shard(11)), (2, shard(12))]);
        let held = cache.get(1, 1).expect("cached shard");
        assert_eq!(&held[..], [11, 11, 11]);
        // Three more push out the two oldest, and the cache never grows past its capacity.
        cache.insert_batch(2, vec![(0, shard(20)), (1, shard(21)), (2, shard(22))]);
        assert_eq!((cache.map.len(), cache.order.len()), (4, 4));
        assert!(cache.get(1, 0).is_none());
        assert!(cache.get(1, 1).is_none());
        assert_eq!(cache.get(1, 2).as_deref().map(Vec::as_slice), Some(&[12u8, 12, 12][..]));
        assert_eq!(cache.get(2, 1).as_deref().map(Vec::as_slice), Some(&[21u8, 21, 21][..]));
        assert!(cache.get(3, 0).is_none());
        // A NACK holding a shard keeps it whole after the cache let go of it, without a copy.
        assert_eq!(&held[..], [11, 11, 11]);
        assert_eq!(Arc::strong_count(&held), 1);
        let again = cache.get(2, 0).unwrap();
        assert!(Arc::ptr_eq(&again, &cache.get(2, 0).unwrap()));
        // The encoded datagram moves into the cache: the bytes a NACK sends are the ones the encoder wrote.
        let datagram = vec![7u8; 1200];
        let bytes_at = datagram.as_ptr();
        cache.insert_batch(3, vec![(0, Arc::new(datagram))]);
        assert_eq!(cache.get(3, 0).expect("cached shard").as_ptr(), bytes_at);
    }

    #[test]
    fn housekeeping_runs_at_most_once_per_period() {
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut every = Every::new(Duration::from_millis(200), t0);
        // Packets every millisecond: the check runs on the first and then once per 200 ms.
        let ran: Vec<u64> = (0..=450).filter(|&n| every.due(ms(n))).collect();
        assert_eq!(ran, [0, 200, 400]);
        // After a quiet spell it runs at once, and the next period starts from then.
        assert!(every.due(ms(1_000)));
        assert!(!every.due(ms(1_199)));
        assert!(every.due(ms(1_200)));
    }

    #[test]
    fn the_launcher_answers_on_its_own_thread_and_stops_with_the_host() {
        let host = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let deck = UdpSocket::bind("127.0.0.1:0").unwrap();
        deck.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let (launcher, thread) =
            spawn_launcher(crate::steam::SteamLibrary::new(), Arc::clone(&host), "psk".into()).unwrap();
        let nonce = [7u8; 16];
        let peer = deck.local_addr().unwrap();
        queue_launcher_job(&launcher, LauncherJob::AppList { peer, nonce }, peer);
        let mut buf = [0u8; 2048];
        let n = deck.recv(&mut buf).expect("the catalog arrives");
        let (ptype, _, body) = parse_header(&buf[..n]).unwrap();
        assert!(matches!(ptype, PacketType::AppListChunk));
        let (got_nonce, idx, total, _) = decode_app_list_chunk(body).unwrap();
        assert_eq!((got_nonce, idx), (nonce, 0));
        assert!(total >= 1);
        // Once the host lets go of its end, the worker returns.
        drop(launcher);
        thread.join().unwrap();
    }

    #[test]
    fn stream_keeps_the_monitor_shape() {
        assert_eq!(fit_stream_size((1280, 800), (1920, 1080)), (1280, 720));
        assert_eq!(fit_stream_size((1920, 1080), (1920, 1080)), (1920, 1080));
        assert_eq!(fit_stream_size((1920, 1080), (2560, 1440)), (1920, 1080));
        assert_eq!(fit_stream_size((1920, 1080), (3440, 1440)), (1920, 804));
        assert_eq!(fit_stream_size((1920, 1200), (1280, 800)), (1280, 800));
    }

    #[test]
    fn replay_window_takes_each_packet_once_in_any_order_within_64() {
        let mut w = InputReplayWindow::default();
        assert!(!w.would_accept(0) && !w.accept(0), "the client starts at 1");
        for seq in 1..=5 {
            assert!(w.accept(seq), "in order: {seq}");
        }
        assert!(!w.accept(5) && !w.accept(3), "duplicates");
        assert!(!w.would_accept(0) && !w.accept(0), "0 never counts, after the start either");
        // 7 overtaken by 9: all three count, each once.
        assert!(w.accept(6) && w.accept(9) && w.accept(7) && w.accept(8));
        assert!(!w.accept(7) && !w.accept(8) && !w.accept(9));
        // Jump ahead: 63 behind the newest is the oldest that still counts, 64 behind is too old to tell.
        assert!(w.accept(200));
        assert!(!w.would_accept(136) && !w.accept(136), "64 behind");
        assert!(w.accept(137), "63 behind");
        assert!(!w.accept(137));
        assert!(w.accept(199) && !w.accept(199));
        // A jump of more than the window forgets all before it.
        assert!(w.accept(1000));
        assert!(!w.accept(200) && !w.accept(900));
        assert!(w.accept(999) && w.accept(937) && !w.accept(936));
        // The last sequence number counts once, and nothing after it starts a new lap.
        assert!(w.accept(u32::MAX) && !w.accept(u32::MAX));
        assert!(!w.accept(1) && !w.accept(1001));
    }

    #[test]
    fn only_authentic_input_enters_the_replay_window() {
        const SESSION: u32 = 0x5E55_0001;
        let deck = InputCipher::new_with_nonces("psk", SESSION, Some(&[1; 16]), Some(&[2; 16]));
        let host = InputCipher::new_with_nonces("psk", SESSION, Some(&[1; 16]), Some(&[2; 16]));
        let forger = InputCipher::new_with_nonces("wrong", SESSION, Some(&[1; 16]), Some(&[2; 16]));
        let key = InputEvent::Key { linux_keycode: 30, pressed: true };
        let seal = |cipher: &InputCipher, seq| {
            let mut plain = Vec::new();
            key.encode(&mut plain);
            cipher.seal(seq, SESSION, &plain).unwrap()
        };
        let mut w = InputReplayWindow::default();
        // A forged packet far ahead neither counts nor moves the window, nor takes the number from the real one.
        assert_eq!(open_input(&mut w, &host, SESSION, 500, &seal(&forger, 500)), None);
        assert_eq!(open_input(&mut w, &host, SESSION, 3, &seal(&deck, 3)), Some(key));
        assert!(w.would_accept(2), "the window still ends at 3: 2 can still arrive");
        assert_eq!(open_input(&mut w, &host, SESSION, 500, &seal(&deck, 500)), Some(key));
        // Garbage under a number that is free does not use it up either.
        assert_eq!(open_input(&mut w, &host, SESSION, 499, b"not a packet at all"), None);
        assert_eq!(open_input(&mut w, &host, SESSION, 499, &seal(&deck, 499)), Some(key));
        // A replay of an authentic packet is turned away.
        assert_eq!(open_input(&mut w, &host, SESSION, 499, &seal(&deck, 499)), None);
        assert_eq!(open_input(&mut w, &host, SESSION, 0, &seal(&deck, 0)), None);
    }

    #[test]
    fn late_snapshots_are_ignored_and_late_keys_and_clicks_are_not() {
        let (mut pad, mut held) = (None, None);
        let mut current = |ev: InputEvent, seq| input_is_current(&ev, seq, &mut pad, &mut held);
        let stick = |lx| InputEvent::Gamepad(GamepadState { lx, ..Default::default() });
        let click = InputEvent::Mouse { dx: 1, dy: 0, wheel_y: 0, buttons: 1, at: None };
        let key = InputEvent::Key { linux_keycode: 30, pressed: true };
        assert!(current(stick(100), 10));
        assert!(current(InputEvent::Held(HeldInput::default()), 11));
        // 12 and 13 arrive before 9 and 8: the newer snapshots win, the key and the click still count.
        assert!(current(stick(200), 13));
        assert!(current(InputEvent::Held(HeldInput::default()), 12));
        assert!(!current(stick(50), 9), "a stale gamepad state would undo a newer one");
        assert!(!current(InputEvent::Held(HeldInput::default()), 8), "so would a stale held state");
        assert!(current(key, 7));
        assert!(current(click, 6));
        // Each kind keeps its own order: a gamepad state between two held states is still current.
        assert!(current(stick(0), 14));
        assert!(!current(stick(0), 14), "the same number twice");
        assert!(current(InputEvent::Held(HeldInput::default()), 15));
    }

    #[test]
    fn control_commands_change_and_save_settings_but_not_a_failed_start() {
        use control::ControlCommand::{Status, Virtual, Web};
        use control::Switch::{Off, Toggle};
        use display::Status::Ready;
        let dir = std::env::temp_dir().join(format!("deckstream-handle-control-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("host.conf");
        let mut config = config::HostConfig::load_from(file.clone());
        let mut web = None;
        let mut stopping = None;
        let never = || -> anyhow::Result<crate::web::WebServer> { panic!("nothing asked for a browser server") };

        assert_eq!(handle_control(Status, &mut config, &mut web, &mut stopping, Ready, never), "ok web=off virtual=on");
        assert!(!file.exists(), "a status leaves the file alone");

        let answer = handle_control(Virtual(Toggle), &mut config, &mut web, &mut stopping, Ready, never);
        assert_eq!(answer, "ok web=off virtual=off");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "web=on\nvirtual_display=off\nvirtual_size=1280x800\n");

        // web off while nothing runs is saved as off.
        let answer = handle_control(Web(Off), &mut config, &mut web, &mut stopping, Ready, never);
        assert_eq!(answer, "ok web=off virtual=off");
        assert!(!config.web_enabled);

        // A start that fails answers with the error and saves nothing.
        let fails = || Err(anyhow::anyhow!("TCP port 47990 for the browser stream is taken"));
        let answer = handle_control(Web(Toggle), &mut config, &mut web, &mut stopping, Ready, fails);
        assert!(answer.starts_with("err the browser server did not start: TCP port 47990"), "{answer}");
        assert!(web.is_none() && !config.web_enabled);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "web=off\nvirtual_display=off\nvirtual_size=1280x800\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn control_replies_say_whether_the_virtual_display_is_in_use_or_cannot_be() {
        use control::ControlCommand::{Status, Virtual};
        use control::Switch::{Off, On};
        use display::Status::{Active, Unavailable};
        let dir = std::env::temp_dir().join(format!("deckstream-handle-virtual-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("host.conf");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&file, "web=off\nvirtual_size=1920x1080\n").unwrap();
        let mut config = config::HostConfig::load_from(file.clone());
        let (mut web, mut stopping) = (None, None);
        let never = || -> anyhow::Result<crate::web::WebServer> { panic!("nothing asked for a browser server") };

        // In use: the status says so; turning it off is saved, and the main loop goes back to a monitor.
        let answer = handle_control(Status, &mut config, &mut web, &mut stopping, Active, never);
        assert_eq!(answer, "ok web=off virtual=on fallback=active");
        let answer = handle_control(Virtual(Off), &mut config, &mut web, &mut stopping, Active, never);
        assert_eq!(answer, "ok web=off virtual=off fallback=active");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "web=off\nvirtual_display=off\nvirtual_size=1920x1080\n");

        // Another source (portal, test pattern): saved for a later start, and the answer says so.
        let answer = handle_control(Virtual(On), &mut config, &mut web, &mut stopping, Unavailable, never);
        assert!(answer.starts_with("ok web=off virtual=on note: saved;"), "{answer}");
        assert!(answer.contains("--source auto or kwin"), "{answer}");
        assert!(config.virtual_display);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "web=off\nvirtual_display=on\nvirtual_size=1920x1080\n");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
