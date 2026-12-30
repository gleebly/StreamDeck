mod app_isolation;
mod audio;
#[cfg(target_os = "linux")]
mod config;
#[cfg(target_os = "linux")]
mod control;
mod devices;
#[cfg(target_os = "linux")]
mod display;
mod input;
#[cfg(target_os = "linux")]
mod kwin_capture;
mod log_file;
mod network;
#[cfg(target_os = "linux")]
mod pairing;
#[cfg(target_os = "linux")]
mod portal;
mod rate_gate;
#[cfg(target_os = "linux")]
mod remote_settings;
mod steam;
#[cfg(target_os = "linux")]
mod updater;
#[cfg(target_os = "linux")]
mod va_live;
mod video;
#[cfg(target_os = "linux")]
mod vram_guard;
#[cfg(target_os = "linux")]
mod web;

use anyhow::{Context, Result, bail};
use clap::{CommandFactory, FromArgMatches, Parser, ValueEnum, parser::ValueSource};
use streamdeck_proto::{
    DEFAULT_PORT, MAX_SHARD_PAYLOAD, REMOTE_SHARD_PAYLOAD, VIDEO_SHARD_OVERHEAD,
    abr::{AbrController, LinkClass},
    crypto::{InputCipher, handshake_tag, verify_handshake_tag, verify_session_control_tag},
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
    atomic::{AtomicBool, AtomicU64, Ordering},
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
#[command(name = "streamdeck-host", about = "Ultra-low-latency Linux/AMD VA-API host for Steam Deck")]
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

    /// Pre-shared pairing key (defaults to ~/.config/streamdeck/psk, auto-generated if absent)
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

/// Which settings the command line gave for this run: those win over host.conf.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct CliPins {
    max_bitrate: bool,
    min_bitrate: bool,
    web_port: bool,
    audio: bool,
    input: bool,
    monitor: bool,
}

impl CliPins {
    fn from_matches(matches: &clap::ArgMatches) -> Self {
        let given = |id: &str| matches!(matches.value_source(id), Some(ValueSource::CommandLine));
        Self {
            max_bitrate: given("max_bitrate"),
            min_bitrate: given("min_bitrate"),
            web_port: cfg!(target_os = "linux") && given("web_port"),
            audio: given("no_audio"),
            input: given("no_input"),
            monitor: given("monitor"),
        }
    }
}

/// What this run uses: the command line where it gave a setting, host.conf (Linux) otherwise.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RunSettings {
    max_bitrate: u32,
    min_bitrate: u32,
    #[cfg(target_os = "linux")]
    web_port: u16,
    audio: bool,
    input: bool,
    /// The monitor the Deck sees when it is on; `None`: KWin's main one.
    monitor: Option<String>,
    pins: CliPins,
}

impl RunSettings {
    /// The command line alone.
    fn from_args(args: &Args, pins: CliPins) -> Self {
        Self {
            max_bitrate: args.max_bitrate,
            min_bitrate: args.min_bitrate,
            #[cfg(target_os = "linux")]
            web_port: args.web_port,
            audio: !args.no_audio,
            input: !args.no_input,
            monitor: args.monitor.clone(),
            pins,
        }
    }

    /// The command line where it gave a setting, `config` otherwise.
    #[cfg(target_os = "linux")]
    fn with_config(args: &Args, pins: CliPins, config: &config::HostConfig) -> Self {
        let mut run = Self::from_args(args, pins);
        if !pins.audio {
            run.audio = config.audio_enabled;
        }
        if !pins.input {
            run.input = config.input_enabled;
        }
        run.follow(config);
        run
    }

    /// Takes the settings that can change while the host runs from `config`, unless the command line gave them.
    /// Sound and input start with the host, so they wait for a restart.
    #[cfg(target_os = "linux")]
    fn follow(&mut self, config: &config::HostConfig) {
        if !self.pins.max_bitrate {
            self.max_bitrate = config.max_bitrate_kbps;
        }
        if !self.pins.min_bitrate {
            self.min_bitrate = config.min_bitrate_kbps;
        }
        // A floor from one place over a ceiling from the other: the ceiling holds.
        self.min_bitrate = self.min_bitrate.min(self.max_bitrate);
        if !self.pins.web_port {
            self.web_port = config.web_port;
        }
        if !self.pins.monitor {
            self.monitor = config.monitor.clone();
        }
    }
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
        PathBuf::from(base).join("streamdeck").join("psk")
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
        base.join("streamdeck").join("psk")
    };
    load_or_create_psk_at(&path)
}

fn load_or_create_psk_at(path: &std::path::Path) -> Result<String> {
    use std::fs::{self, DirBuilder, File, OpenOptions};
    use std::io::{ErrorKind, Read, Write};
    #[cfg(unix)]
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    #[cfg(windows)]
    use std::os::windows::fs::OpenOptionsExt;

    let parent = path.parent().context("Pairing key path has no parent")?;
    let mut dirs = DirBuilder::new();
    dirs.recursive(true);
    #[cfg(unix)]
    dirs.mode(0o700);
    dirs.create(parent)?;
    #[cfg(unix)]
    let directory = {
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(parent)?;
        if dir.metadata()?.permissions().mode() & 0o7777 != 0o700 {
            dir.set_permissions(fs::Permissions::from_mode(0o700))?;
        }
        dir
    };

    fn read_key(mut file: File) -> Result<String> {
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            bail!("Pairing key is not a regular file");
        }
        #[cfg(unix)]
        if metadata.permissions().mode() & 0o7777 != 0o600 {
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        let mut key = String::new();
        file.read_to_string(&mut key)?;
        let key = key.trim();
        if key.is_empty() {
            bail!("Pairing key file is empty");
        }
        Ok(key.to_owned())
    }

    let mut read = OpenOptions::new();
    read.read(true);
    #[cfg(unix)]
    read.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    #[cfg(windows)]
    read.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    match read.open(path) {
        Ok(file) => return read_key(file),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("Opening pairing key {path:?}")),
    }

    struct TempKey(PathBuf);
    impl Drop for TempKey {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    let bytes: [u8; 12] = rand::random();
    let generated: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let mut write = OpenOptions::new();
    write.write(true).create_new(true);
    #[cfg(unix)]
    write.mode(0o600);
    let (temp, mut file) = loop {
        let candidate = parent.join(format!(".psk-{}-{:016x}.tmp", std::process::id(), rand::random::<u64>()));
        match write.open(&candidate) {
            Ok(file) => break (TempKey(candidate), file),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).context("Creating temporary pairing key"),
        }
    };
    #[cfg(unix)]
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    writeln!(file, "{generated}")?;
    file.sync_all()?;
    drop(file);

    // The link creates the destination exclusively and exposes only the complete key.
    let published = fs::hard_link(&temp.0, path);
    drop(temp);
    match published {
        Ok(()) => {
            #[cfg(unix)]
            let _ = directory.sync_all();
            log::info!("Generated new pairing key at {path:?}");
            Ok(generated)
        }
        Err(e) if e.kind() == ErrorKind::AlreadyExists => read_key(read.open(path)?),
        Err(e) => Err(e).with_context(|| format!("Publishing pairing key {path:?}")),
    }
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
            // Keep SO_SNDBUF tight (256 KB, kernel-doubled to 512 KB on Linux) so remote/Tailscale/Wi-Fi
            // stalls never buffer seconds of stale video inside kernel/TUN queues while still fitting full IDRs.
            let _ = s.set_send_buffer_size(256 * 1024);
            let _ = s.set_recv_buffer_size(4 * 1024 * 1024);
            mark_for_wifi_priority(&s);
            // LAN discovery requests may arrive as IPv4 broadcasts. (No IPv4 multicast group: joining one on this
            // IPv6 socket fails with EINVAL on Linux.)
            let _ = s.set_broadcast(true);
            // Without SO_REUSEADDR: two hosts on one port would both start, and only one of them would get the Deck's packets.
            match s.bind(&addr.into()) {
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => bail!(
                    "StreamDeck is already running (port {port} is taken), so the Deck can connect as it is.\n\
                     To start it anew, first close the other one: the terminal it runs in, or\n  \
                     systemctl --user stop streamdeck-host"
                ),
                result => result.with_context(|| {
                    format!("Failed to bind dual-stack UDP socket on port {port}")
                })?,
            }
            s
        }
        Err(_) => {
            let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
            let _ = s.set_send_buffer_size(256 * 1024);
            let _ = s.set_recv_buffer_size(4 * 1024 * 1024);
            mark_for_wifi_priority(&s);
            let _ = s.set_broadcast(true);
            let ip = if local_only {
                Ipv4Addr::LOCALHOST
            } else {
                Ipv4Addr::UNSPECIFIED
            };
            let addr = std::net::SocketAddrV4::new(ip, port);
            match s.bind(&addr.into()) {
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => bail!(
                    "StreamDeck is already running (port {port} is taken), so the Deck can connect as it is.\n\
                     To start it anew, first close the other one: the terminal it runs in, or\n  \
                     systemctl --user stop streamdeck-host"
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
    let Some(tos) = streamdeck_proto::wifi::priority_tos() else { return };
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
            input::PointerArea::full_frame(monitor, desktop)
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
struct CachedShard {
    datagram: Arc<Vec<u8>>,
    last_resent: Option<Instant>,
}

struct ShardRetransmitCache {
    map: HashMap<(u32, u16), CachedShard>,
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
            self.map.insert(key, CachedShard { datagram, last_resent: None });
        }
    }

    fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }

    fn take_for_resend(
        &mut self, frame_id: u32, shard_idx: u16, now: Instant, cooldown: Duration,
    ) -> Option<Arc<Vec<u8>>> {
        let shard = self.map.get_mut(&(frame_id, shard_idx))?;
        if shard.last_resent.is_some_and(|last| now.saturating_duration_since(last) < cooldown) {
            return None;
        }
        shard.last_resent = Some(now);
        Some(Arc::clone(&shard.datagram))
    }

    #[cfg(all(test, target_os = "linux"))]
    fn get(&self, frame_id: u32, shard_idx: u16) -> Option<Arc<Vec<u8>>> {
        self.map.get(&(frame_id, shard_idx)).map(|shard| Arc::clone(&shard.datagram))
    }
}

/// How many shards a session keeps for retransmission: about a second of video at 65-100 Mbps.
const RETRANSMIT_CACHE_SHARDS: usize = 8192;
const MAX_RESENDS_PER_NACK: usize = 16;

fn record_frame_sent(
    abr: &Mutex<AbrController>,
    route_gen: &AtomicU64,
    frame_route_gen: u64,
    last_seq: u32,
    bytes: usize,
) {
    // Migration holds this same lock while advancing the generation and resetting the flight window.
    let mut abr = abr.lock().unwrap();
    if route_gen.load(Ordering::Acquire) == frame_route_gen {
        abr.on_frame_sent(last_seq, bytes, Instant::now());
    }
}

fn audio_udp_payload_budget(remote: bool) -> usize {
    if remote { 1072 } else { 1232 }
}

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
    /// `reply_key`: the key the request was signed with (the device's own, or the shared PSK), to sign the ack.
    Launch { peer: SocketAddr, app_id: u32, nonce: [u8; 16], reply_key: String },
}

/// Room for a burst of cover requests from the launcher grid; beyond it requests are dropped and the client asks again.
const LAUNCHER_QUEUE: usize = 32;

/// Most recent game/app launched by a peer, consumed when its `Hello` opens the session.
#[derive(Debug, Clone)]
struct PendingAppLaunch {
    peer_ip: std::net::IpAddr,
    info: steam::AppLaunchInfo,
    at: Instant,
}

const PENDING_APP_TTL: Duration = Duration::from_secs(90);

fn take_pending_app_for_peer(
    pending: &mut Option<PendingAppLaunch>,
    peer_ip: std::net::IpAddr,
    now: Instant,
) -> Option<steam::AppLaunchInfo> {
    let ip = peer_ip.to_canonical();
    let entry = pending.as_ref()?;
    if now.saturating_duration_since(entry.at) > PENDING_APP_TTL {
        *pending = None;
        return None;
    }
    if entry.peer_ip == ip {
        return pending.take().map(|p| p.info);
    }
    None
}

fn clear_pending_app_for_peer(pending: &mut Option<PendingAppLaunch>, peer_ip: std::net::IpAddr) {
    let ip = peer_ip.to_canonical();
    if pending.as_ref().is_some_and(|p| p.peer_ip == ip) {
        *pending = None;
    }
}

#[derive(Default)]
struct LauncherState {
    jobs: VecDeque<LauncherJob>,
    pending_app: Option<PendingAppLaunch>,
    launching: Option<std::net::IpAddr>,
}

impl LauncherState {
    fn next(&mut self) -> Option<LauncherJob> {
        let index = self.jobs.iter().position(|j| matches!(j, LauncherJob::Launch { .. })).unwrap_or(0);
        let job = self.jobs.remove(index)?;
        if let LauncherJob::Launch { peer, .. } = &job {
            self.launching = Some(peer.ip().to_canonical());
        }
        Some(job)
    }
}

struct Launcher {
    state: Arc<Mutex<LauncherState>>,
    wake: mpsc::SyncSender<()>,
}

/// A desktop selection supersedes even a launch currently running on the worker.
fn acknowledge_desktop(
    socket: &UdpSocket,
    state: &Mutex<LauncherState>,
    peer: SocketAddr,
    nonce: &[u8; 16],
    key: &str,
) {
    {
        let mut state = state.lock().unwrap();
        let ip = peer.ip().to_canonical();
        clear_pending_app_for_peer(&mut state.pending_app, ip);
        if state.launching == Some(ip) {
            state.launching = None;
        }
        state.jobs.retain(|job| !matches!(job, LauncherJob::Launch { peer, .. } if peer.ip().to_canonical() == ip));
    }
    let tag = handshake_tag(key, "LAUNCH_ACK", nonce, &0u32.to_le_bytes());
    let ack = encode_launch_app_ack(0, true, nonce, &tag, "Desktop");
    let _ = socket.send_to(&ack, peer);
}

fn spawn_launcher(
    mut steam_lib: steam::SteamLibrary,
    socket: Arc<UdpSocket>,
    host_name: Arc<Mutex<Option<String>>>,
) -> Result<(Launcher, std::thread::JoinHandle<()>)> {
    let (wake, rx) = mpsc::sync_channel(1);
    let state = Arc::new(Mutex::new(LauncherState::default()));
    let launcher = Launcher { state: Arc::clone(&state), wake };
    let handle = std::thread::Builder::new()
        .name("ds-launcher".into())
        .spawn(move || {
            for () in rx {
                loop {
                    let Some(job) = state.lock().unwrap().next() else { break };
                    let name = host_name.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    serve_launcher_job(&mut steam_lib, &socket, name.as_deref(), &state, job);
                }
            }
            log::debug!("Launcher thread exited");
        })
        .context("spawn launcher thread")?;
    Ok((launcher, handle))
}

fn serve_launcher_job(
    steam_lib: &mut steam::SteamLibrary,
    socket: &UdpSocket,
    host_name: Option<&str>,
    state: &Mutex<LauncherState>,
    job: LauncherJob,
) {
    match job {
        LauncherJob::AppList { peer, nonce } => {
            let mut list = steam_lib.build_app_list();
            if let Some(name) = host_name {
                list.host_name = name.to_string();
            }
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
        LauncherJob::Launch { peer, app_id, nonce, reply_key } => {
            let (ok, msg) = match steam_lib.launch_app(app_id, nonce) {
                Ok(m) => {
                    let mut state = state.lock().unwrap();
                    if state.launching.take() == Some(peer.ip().to_canonical())
                        && let Some(info) = steam_lib.app_launch_info(app_id)
                    {
                        state.pending_app =
                            Some(PendingAppLaunch { peer_ip: peer.ip().to_canonical(), info, at: Instant::now() });
                    }
                    (true, m)
                }
                Err(e) => {
                    log::error!("Failed to launch app_id={app_id}: {e:?}");
                    (false, format!("Launch failed: {e}"))
                }
            };
            let ack_tag = handshake_tag(&reply_key, "LAUNCH_ACK", &nonce, &app_id.to_le_bytes());
            let ack = encode_launch_app_ack(app_id, ok, &nonce, &ack_tag, &msg);
            let _ = socket.send_to(&ack, peer);
        }
    }
}

/// Hands an authenticated launcher request to the worker without waiting for it.
fn queue_launcher_job(launcher: &Launcher, job: LauncherJob, peer: SocketAddr) {
    let mut state = launcher.state.lock().unwrap();
    if state.jobs.len() == LAUNCHER_QUEUE {
        if matches!(job, LauncherJob::Launch { .. })
            && let Some(index) = state.jobs.iter().rposition(|j| matches!(j, LauncherJob::CoverArt { .. }))
        {
            state.jobs.remove(index);
        } else {
            log::warn!("Launcher busy: dropped a request from {peer} ({LAUNCHER_QUEUE} waiting)");
            return;
        }
    }
    state.jobs.push_back(job);
    drop(state);
    // A full wake channel just means the worker already knows there is work to drain.
    if let Err(mpsc::TrySendError::Disconnected(_)) = launcher.wake.try_send(()) {
        log::error!("Launcher thread is gone: dropped a request from {peer}");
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

/// Do not start the sender until the kernel has accepted the Welcome datagram.
fn start_after_welcome<T>(
    socket: &UdpSocket,
    peer: SocketAddr,
    welcome: &[u8],
    start: impl FnOnce() -> std::io::Result<T>,
) -> std::io::Result<T> {
    socket.send_to(welcome, peer)?;
    start()
}

fn session_pong(sid: u32, ts: u64, game_fps: u8, flags: u8) -> Vec<u8> {
    encode_pong_with_flags(sid, ts, u16::from(game_fps) * 10, flags)
}

#[cfg(target_os = "linux")]
fn send_kick_disconnect(
    socket: &UdpSocket,
    peer: SocketAddr,
    sid: u32,
    authenticated: bool,
    key: &str,
    client_nonce: &[u8; 16],
    server_nonce: &[u8; 16],
) {
    let packet = if authenticated {
        encode_disconnect_auth(sid, key, client_nonce, server_nonce)
    } else {
        encode_disconnect(sid)
    };
    for _ in 0..2 {
        let _ = socket.send_to(&packet, peer);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum CapRequest {
    Apply,
    Duplicate,
    Stale,
}

fn cap_request(last: Option<u32>, id: u32) -> CapRequest {
    match last {
        None => CapRequest::Apply,
        Some(_) if id == 0 => CapRequest::Apply,
        Some(prev) if prev == id => CapRequest::Duplicate,
        Some(prev) if id.wrapping_sub(prev) >= 1 << 31 => CapRequest::Stale,
        _ => CapRequest::Apply,
    }
}

fn apply_bitrate_cap(
    abr: &mut AbrController,
    body: &[u8],
    session_id: u32,
    min: u32,
    max: u32,
    now: Instant,
) -> Result<(u32, u32, Vec<u8>)> {
    let (cap, req_id) = decode_set_bitrate_cap_with_id(body)?;
    let clamped = cap.clamp(min, max);
    abr.set_max_bitrate_kbps(clamped);
    let target = abr.decision(now).target_bitrate_kbps;
    Ok((clamped, target, encode_bitrate_cap_ack(session_id, req_id, clamped, min, max)))
}

/// Cross-platform token bucket rate limiter for unauthenticated `Ping(sid=0)` probes and
/// protocol-mismatch replies so the host cannot be used for UDP reflection/flooding.
struct PingRateLimiter {
    peers: HashMap<std::net::IpAddr, (f64, Instant)>,
    global: (f64, Instant),
}

impl PingRateLimiter {
    const PEER_RATE: f64 = 8.0;
    const GLOBAL_RATE: f64 = 40.0;
    const MAX_PEERS: usize = 64;

    fn new(now: Instant) -> Self {
        Self { peers: HashMap::new(), global: (Self::GLOBAL_RATE, now) }
    }

    fn refill(bucket: &mut (f64, Instant), rate: f64, now: Instant) {
        let elapsed = now.saturating_duration_since(bucket.1).as_secs_f64();
        bucket.0 = (bucket.0 + elapsed * rate).min(rate);
        bucket.1 = now;
    }

    fn allow(&mut self, ip: std::net::IpAddr, now: Instant) -> bool {
        let ip = ip.to_canonical();
        if !self.peers.contains_key(&ip) && self.peers.len() >= Self::MAX_PEERS {
            self.peers.retain(|_, b| now.saturating_duration_since(b.1) < Duration::from_secs(1));
            if self.peers.len() >= Self::MAX_PEERS {
                return false;
            }
        }
        Self::refill(&mut self.global, Self::GLOBAL_RATE, now);
        let peer = self.peers.entry(ip).or_insert((Self::PEER_RATE, now));
        Self::refill(peer, Self::PEER_RATE, now);
        if peer.0 < 1.0 || self.global.0 < 1.0 {
            return false;
        }
        peer.0 -= 1.0;
        self.global.0 -= 1.0;
        true
    }
}

fn ping0_endpoints<'a>(
    peer_ip: std::net::IpAddr,
    host_endpoints: &network::HostEndpoints,
    snapshot: &'a [SocketAddr],
) -> &'a [SocketAddr] {
    if host_endpoints.is_local_peer(peer_ip) {
        snapshot
    } else {
        &[]
    }
}

#[allow(clippy::too_many_arguments)]
fn verify_ctrl_tag(
    auth_key: &str,
    session_id: u32,
    client_nonce: &[u8; 16],
    server_nonce: &[u8; 16],
    require_auth_ctrl: bool,
    domain: &str,
    payload: &[u8],
    tag: Option<[u8; CTRL_TAG_LEN]>,
) -> bool {
    match tag {
        Some(t) => verify_session_control_tag(
            auth_key, domain, session_id, client_nonce, server_nonce, payload, &t,
        ),
        None => !require_auth_ctrl,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct VideoRestartKey {
    session_id: u32,
    source_generation: u64,
}

struct VideoRestart<T> {
    pending: Option<(VideoRestartKey, mpsc::Receiver<T>)>,
}

impl<T: Send + 'static> VideoRestart<T> {
    fn start(&mut self, key: VideoRestartKey, job: impl FnOnce() -> T + Send + 'static) -> std::io::Result<bool> {
        if self.pending.is_some() {
            return Ok(false);
        }
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new().name("ds-video-heal".into()).spawn(move || {
            let _ = tx.send(job());
        })?;
        self.pending = Some((key, rx));
        Ok(true)
    }

    fn poll(&mut self, current: VideoRestartKey) -> Option<Result<T>> {
        let (key, rx) = self.pending.as_ref()?;
        let result = match rx.try_recv() {
            Ok(result) => Ok(result),
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => Err(anyhow::anyhow!("Video restart worker ended without a result")),
        };
        let stale = *key != current;
        self.pending = None;
        if stale {
            tokio::task::spawn_blocking(move || drop(result));
            return None;
        }
        Some(result)
    }
}

struct VideoReplacement {
    source: video::VideoSource,
    encoder: Result<(video::VideoEncoder, video::FrameSender)>,
}

struct ActiveSession {
    session_id: u32,
    /// The paired device the session is for; `None`: a client on the shared PSK.
    #[cfg(target_os = "linux")]
    device_id: Option<String>,
    #[cfg(target_os = "linux")]
    client_version: Option<String>,
    #[cfg(target_os = "linux")]
    _update_stream: updater::StreamPermit,
    device_name: String,
    #[cfg(target_os = "linux")]
    started_at_unix: u64,
    #[cfg(target_os = "linux")]
    app_name: Option<String>,
    #[cfg(target_os = "linux")]
    requested_size: (u16, u16),
    last_bitrate_req_id: Option<u32>,
    last_bitrate_ack: Vec<u8>,
    /// From the client's latest feedback.
    last_rtt_us: u32,
    last_loss_permille: u16,
    client_nonce: [u8; 16],
    server_nonce: [u8; 16],
    require_auth_ctrl: bool,
    welcome_packet: Vec<u8>,
    client_addr: Arc<Mutex<SocketAddr>>,
    prev_client_addr: Option<(SocketAddr, Instant)>,
    auth_key: String,
    cipher: InputCipher,
    abr: Arc<Mutex<AbrController>>,
    encoder: Arc<Mutex<video::VideoEncoder>>,
    session_video_source: video::VideoSource,
    video_source_generation: u64,
    video_source_changed: bool,
    video_restart: VideoRestart<Result<VideoReplacement>>,
    isolated_app: Option<app_isolation::IsolatedAppController>,
    isolated_window_attached: bool,
    isolated_audio_monitor: Option<String>,
    isolated_audio_required: bool,
    frame_tx: video::FrameSender,
    frame_id_counter: Arc<std::sync::atomic::AtomicU32>,
    width: u16,
    height: u16,
    fps: u16,
    codec: VideoCodec,
    retransmit_cache: Arc<Mutex<ShardRetransmitCache>>,
    route_gen: Arc<AtomicU64>,
    audio: Option<audio::AudioEncoder>,
    audio_tx: Option<audio::AudioQueue>,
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
    input_order: InputOrderGuard,
    input_freshness: NativeInputFreshness,
    report: QualityReport,
}

impl ActiveSession {
    #[allow(clippy::too_many_arguments)]
fn verify_ctrl_tag(&self, domain: &str, payload: &[u8], tag: Option<[u8; CTRL_TAG_LEN]>) -> bool {
        verify_ctrl_tag(
            &self.auth_key,
            self.session_id,
            &self.client_nonce,
            &self.server_nonce,
            self.require_auth_ctrl,
            domain,
            payload,
            tag,
        )
    }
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

    fn heard_from(&mut self, now: Instant, current: SocketAddr, peer: SocketAddr) {
        if current == peer {
            self.heard(now);
        }
    }

    fn force_move(&mut self, now: Instant, sent_us: u64) {
        self.heard_at = now;
        self.newest_ping_us = sent_us;
    }

    /// A ping from another address takes over after the path goes quiet.
    fn ping(&mut self, now: Instant, sent_us: u64, elsewhere: bool) -> bool {
        if !elsewhere {
            self.heard(now);
            self.newest_ping_us = self.newest_ping_us.max(sent_us);
            return false;
        }
        if sent_us > self.newest_ping_us && now.saturating_duration_since(self.heard_at) >= Self::QUIET {
            self.force_move(now, sent_us);
            return true;
        }
        false
    }

    /// An authenticated migration can move a path immediately. Legacy pings still use the quiet timer.
    fn route_ping(
        &mut self,
        now: Instant,
        peer: SocketAddr,
        current: &mut SocketAddr,
        session_id: u32,
        auth_key: &str,
        body: &[u8],
    ) -> Result<(u64, u8, Option<SocketAddr>)> {
        let (ts, flags, tag) = decode_ping_ex(body)?;
        let elsewhere = *current != peer;
        let moved = if flags & PING_FLAG_MIGRATE != 0 && let Some(tag) = tag {
            if verify_ping_migrate(auth_key, session_id, ts, flags, &tag)
                && (ts > self.newest_ping_us || (!elsewhere && ts == self.newest_ping_us))
            {
                self.force_move(now, ts);
                elsewhere
            } else {
                false
            }
        } else {
            self.ping(now, ts, elsewhere)
        };
        let old_addr = moved.then(|| std::mem::replace(current, peer));
        let pong_flags = if *current == peer { PONG_FLAG_ROUTE_ACTIVE } else { 0 };
        Ok((ts, pong_flags, old_addr))
    }
}

const PREVIOUS_PATH_GRACE: Duration = Duration::from_millis(700);

fn is_draining_peer(
    previous: Option<(SocketAddr, Instant)>,
    peer: SocketAddr,
    now: Instant,
) -> bool {
    previous.is_some_and(|(old, moved_at)| {
        old == peer && now.saturating_duration_since(moved_at) < PREVIOUS_PATH_GRACE
    })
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

/// Orders changes to the same input while allowing independent keys and relative motion to arrive late.
#[derive(Default)]
struct InputOrderGuard {
    last_gamepad_seq: Option<u32>,
    last_held_seq: Option<u32>,
    key_seq: HashMap<u16, u32>,
    latest_key_state: HashMap<u16, bool>,
    mouse_btn_seq: Option<u32>,
    last_mouse_buttons: u8,
    mouse_at_seq: Option<u32>,
}

impl InputOrderGuard {
    fn filter(&mut self, ev: InputEvent, seq: u32) -> Option<InputEvent> {
        let newer = |last: Option<u32>| last.is_none_or(|last| seq > last);
        match ev {
            InputEvent::Gamepad(_) if newer(self.last_gamepad_seq) => {
                self.last_gamepad_seq = Some(seq);
            }
            InputEvent::Key { linux_keycode, pressed }
                if newer(self.key_seq.get(&linux_keycode).copied()) && newer(self.last_held_seq) =>
            {
                self.key_seq.insert(linux_keycode, seq);
                self.latest_key_state.insert(linux_keycode, pressed);
            }
            InputEvent::Mouse { dx, dy, wheel_y, buttons, at } => {
                let take_buttons = newer(self.mouse_btn_seq) && newer(self.last_held_seq);
                if take_buttons {
                    self.mouse_btn_seq = Some(seq);
                    self.last_mouse_buttons = buttons;
                }
                let at = at.filter(|_| newer(self.mouse_at_seq));
                if at.is_some() {
                    self.mouse_at_seq = Some(seq);
                }
                if (dx, dy, wheel_y) == (0, 0, 0) && !take_buttons && at.is_none() {
                    return None;
                }
                return Some(InputEvent::Mouse { dx, dy, wheel_y, buttons: self.last_mouse_buttons, at });
            }
            InputEvent::Held(mut held) if newer(self.last_held_seq) => {
                self.last_held_seq = Some(seq);
                // Free slots for newer presses first by applying newer releases.
                self.key_seq.retain(|_, key_seq| *key_seq > seq);
                self.latest_key_state.retain(|code, _| self.key_seq.contains_key(code));
                for (&code, &pressed) in &self.latest_key_state {
                    if !pressed {
                        held.set_key(code, false);
                    }
                }
                for (&code, &pressed) in &self.latest_key_state {
                    if pressed {
                        held.set_key(code, true);
                    }
                }
                if newer(self.mouse_btn_seq) {
                    self.last_mouse_buttons = held.mouse_buttons;
                } else {
                    held.mouse_buttons = self.last_mouse_buttons;
                }
                return Some(InputEvent::Held(held));
            }
            _ => return None,
        }
        Some(ev)
    }
}

const RELEASE_AFTER_INPUT_SILENCE: Duration = Duration::from_millis(700);
const PRE_HELD_RELEASE_AFTER: Duration = Duration::from_secs(2);

struct NativeInputFreshness {
    last_gamepad_at: Option<Instant>,
    gamepad_active: bool,
    last_kb_mouse_at: Instant,
    /// A Held snapshot confirms that the client repeats its keyboard and mouse state.
    has_held: bool,
    kb_mouse_watchdog_armed: bool,
}

impl NativeInputFreshness {
    fn new(now: Instant) -> Self {
        Self {
            last_gamepad_at: None,
            gamepad_active: false,
            last_kb_mouse_at: now,
            has_held: false,
            kb_mouse_watchdog_armed: false,
        }
    }

    fn record(&mut self, event: InputEvent, now: Instant) {
        if !self.has_held && self.kb_mouse_watchdog_armed {
            self.last_kb_mouse_at = now;
        }
        match event {
            InputEvent::Gamepad(gamepad) => {
                self.last_gamepad_at = Some(now);
                self.gamepad_active = gamepad != GamepadState::default();
            }
            InputEvent::Key { .. } | InputEvent::Mouse { .. } | InputEvent::Held(_) => {
                self.last_kb_mouse_at = now;
                self.has_held |= matches!(event, InputEvent::Held(_));
                self.kb_mouse_watchdog_armed |= self.has_held
                    || matches!(event, InputEvent::Key { pressed: true, .. })
                    || matches!(event, InputEvent::Mouse { buttons, .. } if buttons != 0);
            }
        }
    }

    fn poll(&mut self, now: Instant) -> (bool, bool) {
        let reset_gamepad = self.gamepad_active && self.last_gamepad_at
            .is_some_and(|at| now.saturating_duration_since(at) >= RELEASE_AFTER_INPUT_SILENCE);
        let timeout = if self.has_held { RELEASE_AFTER_INPUT_SILENCE } else { PRE_HELD_RELEASE_AFTER };
        let reset_kb_mouse = self.kb_mouse_watchdog_armed
            && now.saturating_duration_since(self.last_kb_mouse_at) >= timeout;
        self.gamepad_active &= !reset_gamepad;
        self.kb_mouse_watchdog_armed &= !reset_kb_mouse;
        (reset_gamepad, reset_kb_mouse)
    }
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
            received_bytes: streamdeck_proto::wifi::received_bytes(),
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
            vram_guard::refresh();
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

    fn accepts_peer(&self, pkt_sid: u32, peer: SocketAddr, now: Instant) -> bool {
        self.sent_by(pkt_sid, peer)
            || (pkt_sid == self.session_id && is_draining_peer(self.prev_client_addr, peer, now))
    }

    fn is_isolated_video(&self) -> bool {
        self.isolated_app
            .as_ref()
            .is_some_and(app_isolation::IsolatedAppController::isolates_video)
    }

    fn set_isolated_monitor(&mut self, monitor: Option<String>) {
        if self.isolated_audio_monitor.is_some() {
            if let Some(tx) = &mut self.audio_tx {
                tx.invalidate();
            }
            let old = (self.audio.take(), self.audio_heal_rx.take());
            tokio::task::spawn_blocking(move || drop(old));
        }
        self.isolated_audio_monitor = monitor;
        // The watchdog runs immediately after event dispatch and starts only the pinned monitor.
        self.last_audio_heal = Instant::now() - Duration::from_secs(2);
    }

    fn retire(self) {
        // Stop sending immediately. GStreamer shutdown, worker joins, and sink cleanup may block.
        self.stop_flag.store(true, Ordering::Relaxed);
        tokio::task::spawn_blocking(move || drop(self));
    }

    fn change_video_source(&mut self, new_source: video::VideoSource) {
        self.frame_tx.pause();
        self.session_video_source = new_source;
        self.video_source_generation += 1;
        self.video_source_changed = true;
        self.last_heal_attempt = Instant::now() - Duration::from_secs(2);
    }

    fn video_restart_key(&self) -> VideoRestartKey {
        VideoRestartKey { session_id: self.session_id, source_generation: self.video_source_generation }
    }

    fn restart_video(&mut self) {
        if self.video_restart.pending.is_some() {
            return;
        }
        self.last_heal_attempt = Instant::now();
        let abr = Arc::clone(&self.abr);
        let cur_br = abr.lock().unwrap().decision(Instant::now()).target_bitrate_kbps;
        let (codec, width, height, fps) = (self.codec, self.width, self.height, self.fps);
        let source = self.session_video_source.clone();
        let frame_tx = self.frame_tx.staged();
        let frame_id_counter = Arc::clone(&self.frame_id_counter);
        let key = self.video_restart_key();
        log::info!(
            "Restarting video encoder for session {}: {width}x{height}@{fps}Hz {} @ {cur_br} kbps",
            key.session_id,
            codec.name(),
        );
        let started = self.video_restart.start(key, move || {
            #[cfg(target_os = "linux")]
            let source = match source {
                video::VideoSource::PipeWirePortal(capture) => {
                    video::VideoSource::PipeWirePortal(Arc::new(capture.renegotiate()?))
                }
                other => other,
            };
            let encoder = video::VideoEncoder::start(
                &source,
                codec,
                width,
                height,
                fps,
                cur_br,
                frame_tx.clone(),
                frame_id_counter,
                abr,
            )
            .and_then(|encoder| {
                if codec == VideoCodec::Hevc10 {
                    encoder.check_main10_startup()
                } else {
                    Ok(encoder)
                }
            })
            .map(|encoder| (encoder, frame_tx));
            Ok(VideoReplacement { source, encoder })
        });
        if let Err(e) = started {
            log::error!("Could not start video restart worker: {e}");
        }
    }

    fn poll_video_restart(&mut self) -> Option<video::VideoSource> {
        let result = self.video_restart.poll(self.video_restart_key())?;
        let VideoReplacement { source, encoder } = match result.and_then(|result| result) {
            Ok(replacement) => replacement,
            Err(e) => {
                self.last_heal_attempt = Instant::now();
                log::error!("Video recovery failed (will retry in 2s): {e:?}");
                return None;
            }
        };

        self.session_video_source = source.clone();
        match encoder {
            Ok((mut encoder, frame_tx)) => {
                let request_keyframe = encoder.keyframe_request();
                let old = std::mem::replace(&mut *self.encoder.lock().unwrap(), encoder);
                frame_tx.activate();
                self.frame_tx = frame_tx;
                self.video_source_changed = false;
                tokio::task::spawn_blocking(request_keyframe);
                tokio::task::spawn_blocking(move || drop(old));
            }
            Err(e) => {
                self.last_heal_attempt = Instant::now();
                log::error!("Video encoder restart failed (will retry in 2s): {e:?}");
            }
        }
        Some(source)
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
        // Release window capture and restore/unload isolated audio sink after GStreamer pipelines stop.
        self.isolated_app = None;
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

/// Follow the resolved KWin output when the Deck has a capture.
#[cfg(target_os = "linux")]
fn web_monitor_for(pinned: Option<&str>, resolved: Option<&str>) -> Option<String> {
    resolved.or(pinned).map(str::to_owned)
}

/// KWin's main output now.
#[cfg(target_os = "linux")]
fn kwin_main_output() -> Option<String> {
    kwin_capture::list_outputs().and_then(|list| list.order.into_iter().next())
}

#[cfg(target_os = "linux")]
fn make_primary_in_background(output: &str, switch: display::PrimarySwitch) -> Result<()> {
    let output = output.to_owned();
    std::thread::Builder::new()
        .name("ds-primary".into())
        .spawn(move || {
            if kwin_capture::list_outputs().is_some_and(|list| display::monitor_listed(&list.names, &output)) {
                log::info!("A monitor is back: keeping its primary display priority");
                return;
            }
            if let Err(e) = switch.run(display::kscreen_make_primary) {
                log::warn!("Could not make {output} the main display: {e:#}");
            }
        })
        .context("could not start a thread for kscreen-doctor")?;
    Ok(())
}

/// The Deck's KWin capture at start: the monitor, or none yet when KWin lists no monitor (see `display::Start`).
#[cfg(target_os = "linux")]
fn open_deck_capture(pinned: Option<&str>) -> Result<display::Start<kwin_capture::KwinCapture>> {
    display::open_at_start(pinned, kwin_capture::open_kwin_screencast, || {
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
    primary: Arc<Mutex<display::PrimaryState>>,
    primary_restore: Option<tokio::task::JoinHandle<()>>,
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
    fn new(pinned: Option<&str>, kwin_source: bool, kwin_guard: Option<&kwin_capture::KwinCapture>) -> Self {
        let watch = if kwin_source {
            display::OutputWatch::start(kwin_capture::list_outputs)
                .inspect_err(|e| log::warn!("Monitors-off streaming unavailable: {e:#}"))
                .ok()
        } else {
            None
        };
        MonitorsOff {
            fallback: display::Fallback::default(),
            primary: Arc::new(Mutex::new({
                let mut primary = display::PrimaryState::default();
                if kwin_guard.is_some_and(|capture| !capture.virtual_output) {
                    primary.remember_physical(kwin_main_output().as_deref());
                }
                primary
            })),
            primary_restore: None,
            watch,
            check: Every::new(Duration::from_millis(100), Instant::now()),
            // Started without a capture (no monitor): nothing closed, nothing to announce.
            was_closed: kwin_guard.is_none(),
            web_monitor: Arc::new(Mutex::new(web_monitor_for(pinned, kwin_guard.map(|capture| capture.output_name.as_str())))),
            leaving: None,
        }
    }

    fn restore_primary_in_background(&mut self) {
        if self.primary_restore.as_ref().is_some_and(|job| !job.is_finished()) {
            return;
        }
        let primary = Arc::clone(&self.primary);
        self.primary_restore = Some(tokio::task::spawn_blocking(move || {
            restore_physical_primary(&primary);
        }));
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

#[cfg(target_os = "linux")]
fn restore_physical_primary(primary: &Mutex<display::PrimaryState>) {
    if let Err(e) = primary.lock().unwrap_or_else(|p| p.into_inner()).restore(display::kscreen_make_primary) {
        log::warn!("Could not restore the physical primary display: {e:#}");
    }
}

/// One look at the Deck's capture and KWin's outputs, and what follows from it (`display::Fallback`). True when the
/// capture was replaced: the Deck's encoder needs restarting on it, and touches the new layout.
#[cfg(target_os = "linux")]
fn follow_outputs(
    m: &mut MonitorsOff,
    pinned: Option<&str>,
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
        pinned,
        showing,
        fallback_on: config.virtual_display,
        streaming,
    };
    let action = m.fallback.step(now, &view);
    let restoring = m.primary_restore.as_ref().is_some_and(|job| !job.is_finished());
    if action == display::Action::GoVirtual && restoring {
        return false;
    }
    if !restoring && !matches!(showing, display::Showing::Virtual { .. }) {
        // Retain the last known primary across the empty output list that triggers GoVirtual.
        let main = latest.as_ref().and_then(|(_, list)| list.order.first().map(String::as_str));
        m.primary.lock().unwrap_or_else(|p| p.into_inner()).remember_physical(main);
    }
    let primary_switch = std::cell::Cell::new(None);
    let leaving = kwin_guard.as_ref().filter(|k| k.virtual_output).map(|k| k.output_name.clone());
    let result = display::carry_out(
        &action,
        kwin_guard.as_ref(),
        pinned,
        config.virtual_size,
        |target| {
            let capture = kwin_capture::open_kwin_screencast(target)?;
            if capture.virtual_output {
                primary_switch.set(m.primary.lock().unwrap_or_else(|p| p.into_inner()).begin(&capture));
            }
            Ok(capture)
        },
        kwin_main_output,
        |name| {
            if let Some(switch) = primary_switch.take() {
                make_primary_in_background(name, switch)?;
            }
            Ok(())
        },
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
            *m.web_monitor.lock().unwrap_or_else(|p| p.into_inner()) = web_monitor_for(pinned, Some(&new_kwin.output_name));
            if !new_kwin.virtual_output
                && let Some(name) = leaving
            {
                m.leaving = Some((name, now));
            }
            // Dropping the old capture closes it, and a virtual output with it: KWin moves the windows back.
            let physical = !new_kwin.virtual_output;
            *kwin_guard = Some(new_kwin);
            if physical {
                m.restore_primary_in_background();
            }
            true
        }
        Ok(Some(display::Change::Drop)) => {
            log::info!("Monitors-off streaming: the virtual display goes, with no monitor to show instead");
            *kwin_guard = None;
            m.restore_primary_in_background();
            *m.web_monitor.lock().unwrap_or_else(|p| p.into_inner()) = web_monitor_for(pinned, None);
            false
        }
        Ok(None) => false,
        Err(e) => {
            log::warn!("{action:?} failed (tries again later): {e:#}");
            false
        }
    }
}

/// Starts the browser server on `port` with this run's options.
#[cfg(target_os = "linux")]
fn start_web_server(
    args: &Args,
    run: &RunSettings,
    port: u16,
    source: web::WebSource,
    host_name: Arc<Mutex<Option<String>>>,
    updater: &Arc<updater::HostUpdater>,
    device_keys: &Arc<web::DeviceKeys>,
) -> Result<web::WebServer> {
    match web::start(web::WebOptions {
        port,
        local_only: args.local_only,
        source,
        audio: run.audio,
        input: run.input,
        host_name,
        updater: Some(Arc::clone(updater)),
        device_keys: Some(Arc::clone(device_keys)),
    }) {
        Ok(server) => {
            log::info!("Browser client     : https://<this PC>:{port} (TCP)");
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
                finish_web_stopping(web_stopping);
                match start_web() {
                    Ok(server) => *web_server = Some(server),
                    Err(e) => return format!("err the browser server did not start: {e:#}"),
                }
                log::info!("Browser client turned on from the control socket");
            } else if !want && let Some(server) = web_server.take() {
                stop_web_in_background(server, web_stopping);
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

/// Waits for a browser server that is being stopped, so that its port is free.
#[cfg(target_os = "linux")]
fn finish_web_stopping(stopping: &mut Option<std::thread::JoinHandle<()>>) {
    if let Some(thread) = stopping.take()
        && thread.join().is_err()
    {
        log::error!("Browser server stop thread panicked");
    }
}

/// Stops `server` on a thread of its own (ending a stream can take a moment), after any stop still running.
#[cfg(target_os = "linux")]
fn stop_web_in_background(server: web::WebServer, stopping: &mut Option<std::thread::JoinHandle<()>>) {
    finish_web_stopping(stopping);
    match std::thread::Builder::new().name("ds-web-stop".into()).spawn(move || drop(server)) {
        Ok(thread) => *stopping = Some(thread),
        // A failed spawn drops the closure, and the server in it, right here on the main loop.
        Err(e) => log::warn!("Stopped the browser server on the main loop ({e})"),
    }
}

/// Which paired device (or the shared PSK) signed a handshake-tagged request.
fn authenticate_tag(
    devices: &devices::DeviceStore,
    psk: &str,
    domain: &str,
    nonce: &[u8; 16],
    extra: &[u8],
    tag: &[u8; 16],
) -> Option<devices::AuthMatch> {
    devices.authenticate(psk, |key| verify_handshake_tag(key, domain, nonce, extra, tag))
}

/// A launcher's settings request and who signed it, or why it was turned away.
#[cfg(target_os = "linux")]
fn authenticate_settings(
    devices: &devices::DeviceStore,
    psk: &str,
    body: &[u8],
) -> Result<(SettingsRequest, devices::AuthMatch)> {
    match devices.authenticate(psk, |key| decode_settings_req(key, body).is_ok()) {
        Some(auth) => Ok((decode_settings_req(&auth.key, body)?, auth)),
        // The shared PSK's error says what was wrong (a bad length, or a bad tag).
        None => Err(decode_settings_req(psk, body).err().unwrap_or_else(|| anyhow::anyhow!("settings request with a bad tag"))),
    }
}

fn now_unix() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Notes that a paired device was heard from; written to disk at most once a minute.
fn device_seen(devices: &mut devices::DeviceStore, auth: &devices::AuthMatch, peer: SocketAddr) {
    if let Some(id) = &auth.device_id
        && let Err(e) = devices.touch_last_seen(id, Some(&peer.to_string()), now_unix())
    {
        log::warn!("Could not note when device {id} was last seen: {e:#}");
    }
}

/// Shows a pairing notice on the PC: the terminal (a code, when there is one) and a desktop notification, sent from a
/// task of its own so that a slow notification daemon never holds up the main loop. Never the log.
#[cfg(target_os = "linux")]
fn show_pairing_notice(notice: pairing::Notice) {
    if let pairing::Notice::Code { code, device_name, ip } = &notice
        && std::io::IsTerminal::is_terminal(&std::io::stderr())
    {
        eprintln!("Device pairing code: {code}  (asked by {device_name} at {ip})");
    }
    let (summary, body) = notice.text();
    tokio::spawn(async move {
        if let Err(e) = web::notify(summary, &body).await {
            log::warn!("Native pairing: no desktop notification ({e:#}); the control socket lists waiting codes");
        }
    });
}

/// The Deck's session as the control socket shows it.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, PartialEq, serde::Deserialize, serde::Serialize)]
struct DeckSessionInfo {
    device_id: Option<String>,
    device_name: String,
    #[serde(default)]
    pub client_version: Option<String>,
    peer: String,
    width: u16,
    height: u16,
    fps: u16,
    codec: String,
    started_at_unix: u64,
    bitrate_kbps: u32,
    rtt_ms: f32,
    loss_pct: f32,
    capture_mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    app_name: Option<String>,
    window_attached: bool,
    audio_isolated: bool,
}

#[cfg(target_os = "linux")]
impl ActiveSession {
    fn info(&self) -> DeckSessionInfo {
        DeckSessionInfo {
            device_id: self.device_id.clone(),
            device_name: self.device_name.clone(),
            client_version: self.client_version.clone(),
            peer: self.client_addr.lock().unwrap_or_else(|e| e.into_inner()).to_string(),
            width: self.width,
            height: self.height,
            fps: self.fps,
            codec: self.codec.name().to_string(),
            started_at_unix: self.started_at_unix,
            bitrate_kbps: self.abr.lock().unwrap_or_else(|e| e.into_inner()).decision(Instant::now()).target_bitrate_kbps,
            rtt_ms: self.last_rtt_us as f32 / 1000.0,
            loss_pct: f32::from(self.last_loss_permille) / 10.0,
            capture_mode: if self.is_isolated_video() { "isolated_app" } else { "desktop" }.into(),
            app_name: self.app_name.clone(),
            window_attached: self.isolated_window_attached,
            audio_isolated: self.isolated_audio_monitor.is_some()
                && self.audio.as_ref().is_some_and(|a| !a.needs_restart()),
        }
    }
}

/// What the main loop knows that a JSON request may report, gathered as one arrives.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone)]
struct RuntimeFacts {
    udp_port: u16,
    uptime_secs: u64,
    endpoints: Vec<String>,
    monitors: Vec<String>,
    active_monitor: Option<String>,
    fallback: display::Status,
    deck_session: Option<DeckSessionInfo>,
}

/// What a JSON request changed that is the main loop's to carry out.
#[cfg(target_os = "linux")]
#[derive(Debug, Default, PartialEq, Eq)]
struct JsonEffects {
    /// End the Deck's session (its device was removed, or a disconnect was asked for).
    kick_deck: bool,
    /// The settings changed: the run follows them (`RunSettings::follow`) and the launcher takes the new name.
    config_changed: bool,
}

/// Everything a JSON request works on.
#[cfg(target_os = "linux")]
struct JsonContext<'a> {
    config: &'a mut config::HostConfig,
    web_server: &'a mut Option<web::WebServer>,
    web_stopping: &'a mut Option<std::thread::JoinHandle<()>>,
    devices: &'a mut devices::DeviceStore,
    /// The paired browsers' file, for while the browser server is off.
    web_clients: &'a web::Clients,
    identity: &'a devices::HostIdentity,
    /// Native pairing codes waiting (`pairing::NativePairing`).
    native_pairing: &'a mut pairing::NativePairing,
    run: &'a RunSettings,
    facts: &'a RuntimeFacts,
    updater: &'a updater::HostUpdater,
}

#[cfg(target_os = "linux")]
impl JsonContext<'_> {
    fn web_session(&self) -> Option<web::ActiveWebSessionInfo> {
        self.web_server.as_ref().and_then(web::WebServer::active_session_info)
    }

    /// The Deck's session, by the device's current name.
    fn deck_session(&self) -> Option<DeckSessionInfo> {
        let mut info = self.facts.deck_session.clone()?;
        if let Some(device) = info.device_id.as_deref().and_then(|id| self.devices.get(id)) {
            info.device_name = device.name;
        }
        Some(info)
    }

    fn state(&self) -> serde_json::Value {
        let web = self.web_server.as_ref();
        serde_json::json!({
            "host_id": self.identity.host_id,
            "host_name": self.config.host_name,
            "effective_host_name": self.config.effective_host_name(),
            "version": env!("CARGO_PKG_VERSION"),
            "uptime_secs": self.facts.uptime_secs,
            "udp_port": self.facts.udp_port,
            "config": self.config,
            "runtime": {
                "web_running": web.is_some(),
                "web_port": web.map(web::WebServer::port),
                "endpoints": self.facts.endpoints,
                "monitors": self.facts.monitors,
                "active_monitor": self.facts.active_monitor,
                "virtual_fallback_active": self.facts.fallback == display::Status::Active,
                "deck_session": self.deck_session(),
                "web_session": self.web_session(),
                "pending_pairings": self.pending_pairings(),
                "update": self.updater.status(),
            },
        })
    }

    /// Codes waiting for browsers (`"kind":"browser"`) and native devices (`"kind":"native"`, with the device's name
    /// and kind). For the local control socket only: whoever reads a code could pair from that address.
    fn pending_pairings(&self) -> Vec<serde_json::Value> {
        let tagged = |value: serde_json::Result<serde_json::Value>, kind: &str| {
            let mut value = value.unwrap_or_default();
            if let Some(map) = value.as_object_mut() {
                map.insert("kind".into(), kind.into());
            }
            value
        };
        let browser = self.web_server.as_ref().map(web::WebServer::pending_pairings).unwrap_or_default();
        let native = self.native_pairing.pending(Instant::now());
        browser
            .iter()
            .map(|p| tagged(serde_json::to_value(p), "browser"))
            .chain(native.iter().map(|p| tagged(serde_json::to_value(p), "native")))
            .collect()
    }

    fn browser_clients(&self) -> Vec<web::BrowserDevice> {
        match self.web_server.as_ref() {
            Some(web) => web.list_clients(),
            None => self.web_clients.list_clients(),
        }
    }
}

/// Carries out one JSON request from the control socket and gives its one-line answer, and what the main loop has to
/// do about it. `start_web` starts the browser server on a port.
#[cfg(target_os = "linux")]
fn handle_json_control(
    request: control::JsonControlReq,
    ctx: &mut JsonContext<'_>,
    start_web: &mut dyn FnMut(u16) -> Result<web::WebServer>,
) -> (String, JsonEffects) {
    use control::{DeviceKindParam, DisconnectTarget, JsonControlReq, json_err, json_ok};
    let mut effects = JsonEffects::default();
    let answer = match request {
        JsonControlReq::GetState {} => json_ok(ctx.state()),
        JsonControlReq::CheckUpdate {} => json_ok(serde_json::json!(ctx.updater.check_now())),
        JsonControlReq::ApplyUpdate {} => {
            let streaming = ctx.facts.deck_session.is_some()
                || ctx.web_server.as_ref().is_some_and(web::WebServer::is_streaming);
            match ctx.updater.apply_now(streaming) {
                Ok(status) => json_ok(serde_json::json!(status)),
                Err(error) => json_err(error),
            }
        }
        JsonControlReq::UpdateConfig { patch } => match update_config(&patch, ctx, start_web) {
            Ok((restart_required, cli_overridden)) => {
                effects.config_changed = true;
                json_ok(serde_json::json!({
                    "state": ctx.state(),
                    "restart_required_fields": restart_required,
                    "cli_overridden_fields": cli_overridden,
                }))
            }
            Err(e) => json_err(e),
        },
        JsonControlReq::ListDevices {} => {
            let deck = ctx.facts.deck_session.as_ref().and_then(|s| s.device_id.clone());
            let browser = ctx.web_session().map(|s| s.client_hash);
            let with_connected = |value: serde_json::Result<serde_json::Value>, connected: bool| {
                let mut value = value.unwrap_or_default();
                if let Some(map) = value.as_object_mut() {
                    map.insert("connected".into(), connected.into());
                }
                value
            };
            let native: Vec<_> = ctx
                .devices
                .list_devices()
                .iter()
                .map(|d| with_connected(serde_json::to_value(d), deck.as_deref() == Some(d.id.as_str())))
                .collect();
            let browsers: Vec<_> = ctx
                .browser_clients()
                .iter()
                .map(|b| with_connected(serde_json::to_value(b), browser.as_deref() == Some(b.hash.as_str())))
                .collect();
            json_ok(serde_json::json!({ "native": native, "browser": browsers }))
        }
        JsonControlReq::RenameDevice { kind, id, name } => {
            let renamed = match kind {
                DeviceKindParam::Native => ctx.devices.rename_device(&id, &name),
                DeviceKindParam::Browser => match ctx.web_server.as_ref() {
                    Some(web) => web.rename_client(&id, &name),
                    None => ctx.web_clients.rename_client(&id, &name),
                },
            };
            match renamed {
                Ok(renamed) => {
                    if renamed {
                        log::info!("Renamed the paired {kind:?} device {id} from the control socket");
                    }
                    json_ok(serde_json::json!({ "renamed": renamed }))
                }
                Err(e) => json_err(format!("{e:#}")),
            }
        }
        JsonControlReq::RemoveDevice { kind, id } => {
            let removed = match kind {
                DeviceKindParam::Native => ctx.devices.remove_device(&id),
                DeviceKindParam::Browser => match ctx.web_server.as_ref() {
                    Some(web) => web.remove_client(&id),
                    None => ctx.web_clients.remove_client(&id),
                },
            };
            match removed {
                Ok(removed) => {
                    // Its key or token no longer works; a session it has running ends now, not when it next asks.
                    let disconnected = removed
                        && match kind {
                            DeviceKindParam::Native => {
                                let deck = ctx.facts.deck_session.as_ref().and_then(|s| s.device_id.as_deref());
                                effects.kick_deck = deck == Some(id.as_str());
                                effects.kick_deck
                            }
                            DeviceKindParam::Browser => {
                                ctx.web_server.as_ref().is_some_and(|web| web.disconnect_if_client(&id))
                            }
                        };
                    if removed {
                        log::info!("Unpaired the {kind:?} device {id} from the control socket (session ended: {disconnected})");
                    }
                    json_ok(serde_json::json!({ "removed": removed, "disconnected": disconnected }))
                }
                Err(e) => json_err(format!("{e:#}")),
            }
        }
        JsonControlReq::DisconnectSession { target } => {
            let (deck, browser) = match target {
                DisconnectTarget::Deck => (true, false),
                DisconnectTarget::Browser => (false, true),
                DisconnectTarget::All => (true, true),
            };
            effects.kick_deck = deck && ctx.facts.deck_session.is_some();
            let browser = browser && ctx.web_server.as_ref().is_some_and(web::WebServer::disconnect_session);
            json_ok(serde_json::json!({ "deck": effects.kick_deck, "browser": browser }))
        }
        JsonControlReq::CancelPairing { kind, peer_ip } => match peer_ip.trim().parse::<std::net::IpAddr>() {
            Err(_) => json_err("peer_ip is not an IP address"),
            Ok(ip) if kind == DeviceKindParam::Native => {
                let cancelled = ctx.native_pairing.cancel(ip);
                if cancelled {
                    log::info!("Cancelled the native pairing code for {ip} from the control socket");
                }
                json_ok(serde_json::json!({ "cancelled": cancelled }))
            }
            Ok(ip) => {
                let cancelled = ctx.web_server.as_ref().is_some_and(|web| web.cancel_pairing(ip));
                json_ok(serde_json::json!({ "cancelled": cancelled }))
            }
        },
    };
    (answer, effects)
}

/// `update_config`: checks the whole patch, saves it, then carries it out. Nothing changes when the patch is bad, the
/// file cannot be written, or the browser server it turns on does not start. Gives the changed settings that wait for
/// a restart, and those the command line overrides for this run.
#[cfg(target_os = "linux")]
fn update_config(
    patch: &config::ConfigPatch,
    ctx: &mut JsonContext<'_>,
    start_web: &mut dyn FnMut(u16) -> Result<web::WebServer>,
) -> Result<(Vec<&'static str>, Vec<&'static str>), String> {
    let next = ctx.config.with_patch(patch)?;
    next.save().map_err(|e| format!("{e:#}"))?;
    let pins = ctx.run.pins;
    let port = if pins.web_port { ctx.run.web_port } else { next.web_port };
    let mut restart_required = Vec::new();
    // What runs follows `web_enabled` only when the patch sets it: --no-web, or a port that was taken at start, can
    // leave the saved setting and what runs apart, and an unrelated change must not start the server.
    let want_web = patch.web_enabled.unwrap_or(ctx.web_server.is_some());
    match (want_web, ctx.web_server.take()) {
        (true, None) => {
            finish_web_stopping(ctx.web_stopping);
            match start_web(port) {
                Ok(server) => *ctx.web_server = Some(server),
                Err(e) => {
                    if let Err(undo) = ctx.config.save() {
                        log::warn!("Could not put the host settings back: {undo:#}");
                    }
                    return Err(format!("the browser server did not start: {e:#}"));
                }
            }
        }
        (true, Some(running)) if running.port() != port => {
            // The new port first, so that the browser client stays where it is when that one is taken.
            match start_web(port) {
                Ok(server) => {
                    stop_web_in_background(running, ctx.web_stopping);
                    *ctx.web_server = Some(server);
                }
                Err(e) => {
                    log::warn!("The browser client stays on port {}: {e:#}", running.port());
                    *ctx.web_server = Some(running);
                    restart_required.push("web_port");
                }
            }
        }
        (true, running) => *ctx.web_server = running,
        (false, Some(running)) => stop_web_in_background(running, ctx.web_stopping),
        (false, None) => {}
    }
    if !pins.audio && next.audio_enabled != ctx.run.audio {
        restart_required.push("audio_enabled");
    }
    if !pins.input && next.input_enabled != ctx.run.input {
        restart_required.push("input_enabled");
    }
    let given = [
        (pins.max_bitrate && patch.max_bitrate_kbps.is_some(), "max_bitrate_kbps"),
        (pins.min_bitrate && patch.min_bitrate_kbps.is_some(), "min_bitrate_kbps"),
        (pins.web_port && patch.web_port.is_some(), "web_port"),
        (pins.audio && patch.audio_enabled.is_some(), "audio_enabled"),
        (pins.input && patch.input_enabled.is_some(), "input_enabled"),
        (pins.monitor && patch.monitor.is_some(), "monitor"),
    ];
    let cli_overridden = given.iter().filter(|(pinned, _)| *pinned).map(|&(_, name)| name).collect();
    log::info!("Host settings changed from the control socket");
    ctx.updater.set_auto_update(next.auto_update);
    *ctx.config = next;
    Ok((restart_required, cli_overridden))
}

fn main() -> Result<()> {
    // Mesa reads this when the encoder starts. Before the runtime, while there is no other thread to race with.
    #[cfg(target_os = "linux")]
    if std::env::var_os(va_live::MESA_DEBUG.0).is_none() {
        unsafe { std::env::set_var(va_live::MESA_DEBUG.0, va_live::MESA_DEBUG.1) };
    }
    #[cfg(target_os = "windows")]
    configure_bundled_gstreamer("host");
    run_host()
}

#[cfg(target_os = "windows")]
fn configure_bundled_gstreamer(role: &str) {
    let Some(exe_dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(std::path::Path::to_path_buf)) else {
        return;
    };
    let plugins = exe_dir.join("gst-plugins");
    if !plugins.is_dir() {
        return;
    }
    // SAFETY: called on the main thread before spawning threads or initializing GStreamer.
    unsafe {
        if std::env::var_os("GST_PLUGIN_SYSTEM_PATH").is_none() {
            std::env::set_var("GST_PLUGIN_SYSTEM_PATH", "");
        }
        if std::env::var_os("GST_PLUGIN_PATH").is_none() {
            std::env::set_var("GST_PLUGIN_PATH", &plugins);
        }
        if std::env::var_os("GST_REGISTRY_1_0").is_none() {
            let reg_dir = std::env::var_os("LOCALAPPDATA")
                .filter(|v| !v.is_empty())
                .map(|d| std::path::PathBuf::from(d).join("StreamDeck"))
                .unwrap_or(exe_dir);
            let _ = std::fs::create_dir_all(&reg_dir);
            std::env::set_var("GST_REGISTRY_1_0", reg_dir.join(format!("gst-registry-{role}.bin")));
        }
    }
}

#[tokio::main]
async fn run_host() -> Result<()> {
    let matches = Args::command().get_matches();
    let args = Args::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    let pins = CliPins::from_matches(&matches);
    #[cfg(target_os = "linux")]
    let mut host_config = config::HostConfig::load();
    // The command line wins where it gave a setting; host.conf has the rest.
    #[cfg(target_os = "linux")]
    let mut run = RunSettings::with_config(&args, pins, &host_config);
    #[cfg(not(target_os = "linux"))]
    let run = RunSettings::from_args(&args, pins);
    if run.min_bitrate > run.max_bitrate {
        bail!(
            "--min-bitrate ({}) must not exceed --max-bitrate ({})",
            run.min_bitrate,
            run.max_bitrate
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
    #[cfg(target_os = "linux")]
    if !args.local_only {
        app_isolation::cleanup_stale_app_sinks();
    }
    gstreamer::init().context("Failed to initialize GStreamer")?;
    #[cfg(target_os = "linux")]
    let _vram_guard = vram_guard::protect();

    let psk = load_or_create_psk(args.psk.clone())?;
    // Each paired device's own key; clients on the shared PSK keep working.
    let mut device_store = devices::DeviceStore::load();
    let identity = devices::HostIdentity::load_or_create()?;
    #[cfg(target_os = "linux")]
    let updater = Arc::new(updater::HostUpdater::new(host_config.auto_update, !matches!(args.source, SourceMode::Test))?);
    #[cfg(target_os = "linux")]
    let device_keys = Arc::new(web::DeviceKeys::new(devices::config_dir().join("devices.json"), &psk));

    log::info!("=== StreamDeck Host ===");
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
        run.min_bitrate,
        run.max_bitrate
    );
    log::info!("Host id            : {}", identity.host_id);
    log::info!("Paired devices     : {} with keys of their own", device_store.list_devices().len());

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

    // Captures through KWin itself (auto or kwin), so monitors-off streaming can act; also with no capture yet.
    #[cfg(target_os = "linux")]
    let mut kwin_source = false;
    // The source the Deck's encoder never uses while KWin has no monitor yet: a Hello then finds no capture.
    #[cfg(target_os = "linux")]
    let no_capture_yet = video::VideoSource::TestPattern;
    #[cfg(target_os = "linux")]
    let mut video_source = match args.source {
        SourceMode::Auto => match open_deck_capture(run.monitor.as_deref()) {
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
            match open_deck_capture(run.monitor.as_deref())? {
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

    let mut virtual_input = if !run.input {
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

    // Shared friendly host name shown by both the Deck launcher and the browser client's `/api/status`.
    #[cfg(target_os = "linux")]
    let launcher_host_name = Arc::new(Mutex::new(host_config.host_name.clone()));
    #[cfg(not(target_os = "linux"))]
    let launcher_host_name = Arc::new(Mutex::new(None));
    #[cfg(target_os = "linux")]
    let kwin_source = kwin_source;
    #[cfg(target_os = "linux")]
    let mut monitors_off = MonitorsOff::new(run.monitor.as_deref(), kwin_source, kwin_guard.as_ref());
    #[cfg(target_os = "linux")]
    let mut web_server = if args.no_web || !host_config.web_enabled {
        if !args.no_web {
            log::info!("Browser client     : off (host.conf web=off)");
        }
        None
    } else {
        let source = web_source(kwin_source, &monitors_off.web_monitor, &video_source);
        start_web_server(&args, &run, run.web_port, source, Arc::clone(&launcher_host_name), &updater, &device_keys).ok()
    };
    // Paired browsers, also while the browser server is off.
    #[cfg(target_os = "linux")]
    let web_clients = web::clients();
    // A browser server being stopped on a thread of its own, so the main loop does not wait on it.
    #[cfg(target_os = "linux")]
    let mut web_stopping: Option<std::thread::JoinHandle<()>> = None;
    // Benchmarks and tests (--local-only) leave the user's runtime socket alone.
    #[cfg(target_os = "linux")]
    let (control_server, control_rx, json_rx) = if args.local_only {
        (None, None, None)
    } else {
        let (tx, rx) = std::sync::mpsc::sync_channel::<control::ControlRequest>(control::QUEUE);
        let (json_tx, json_rx) = std::sync::mpsc::sync_channel::<control::JsonControlRequest>(control::QUEUE);
        match control::ControlServer::start_with_json(control::default_socket_path(), tx, Some(json_tx)) {
            Ok(server) => {
                log::info!("Control socket     : {}", server.path().display());
                (Some(server), Some(rx), Some(json_rx))
            }
            Err(e) => {
                log::warn!("Control socket unavailable: {e:#}");
                (None, None, None)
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
        launcher_host_name.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or(initial_apps.host_name),
        initial_apps.apps.len().saturating_sub(1)
    );
    let (launcher, launcher_thread) = spawn_launcher(
        steam_lib,
        Arc::clone(&socket),
        Arc::clone(&launcher_host_name),
    )?;
    let epoch = Instant::now();
    // Each packet wakes the loop; the checks below need far less often than that.
    // A game's force feedback upload waits for this poll in ioctl(EVIOCSFF), on the game's own thread.
    let mut rumble_poll = Every::new(Duration::from_millis(2), epoch);
    let mut watchdog = Every::new(Duration::from_millis(200), epoch);
    #[cfg(target_os = "linux")]
    let mut update_poll = Every::new(Duration::from_secs(2), epoch);
    let mut recv_buf = vec![0u8; 65536];
    let mut session: Option<ActiveSession> = None;
    let mut hevc10_unavailable = false;
    let mut seen_hello_nonces = NonceHistory::default();
    let mut ping_limiter = PingRateLimiter::new(Instant::now());
    #[cfg(target_os = "linux")]
    let mut settings_gate = remote_settings::RemoteSettings::new(Instant::now());
    // LAN discovery and native pairing (`pairing`).
    #[cfg(target_os = "linux")]
    let mut lan_pairing = pairing::LanPairing::new(Instant::now());
    let mut told_mismatch: Option<Instant> = None;

    log::info!("Ready for Steam Deck / Windows StreamDeck connections (LAN + Remote IPv6/Tailscale/UPnP)...");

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
                    || start_web_server(&args, &run, run.web_port, web_source, Arc::clone(&launcher_host_name), &updater, &device_keys),
                );
                // The client may have given up waiting; nothing more to do then.
                let _ = reply.try_send(answer);
            }
        }
        #[cfg(target_os = "linux")]
        if let Some(ref rx) = json_rx {
            while let Ok((request, reply)) = rx.try_recv() {
                let facts = RuntimeFacts {
                    udp_port: args.port,
                    uptime_secs: epoch.elapsed().as_secs(),
                    endpoints: host_endpoints.snapshot().iter().map(ToString::to_string).collect(),
                    monitors: monitors_off
                        .watch
                        .as_ref()
                        .and_then(|w| w.latest())
                        .map(|(_, list)| list.names.clone())
                        .unwrap_or_default(),
                    active_monitor: kwin_guard.as_ref().map(|k| k.output_name.clone()),
                    fallback: fallback_status(kwin_source, kwin_guard.as_ref()),
                    deck_session: session.as_ref().map(ActiveSession::info),
                };
                let source = web_source(kwin_source, &monitors_off.web_monitor, &video_source);
                let (answer, effects) = handle_json_control(
                    request,
                    &mut JsonContext {
                        config: &mut host_config,
                        web_server: &mut web_server,
                        web_stopping: &mut web_stopping,
                        devices: &mut device_store,
                        web_clients: &web_clients,
                        identity: &identity,
                        native_pairing: &mut lan_pairing.native,
                        run: &run,
                        facts: &facts,
                        updater: &updater,
                    },
                    &mut |port| start_web_server(&args, &run, port, source.clone(), Arc::clone(&launcher_host_name), &updater, &device_keys),
                );
                if effects.kick_deck
                    && let Some(ended) = session.take()
                {
                    log::info!("Ended the session of {} from the control socket", ended.device_name);
                    send_kick_disconnect(
                        &socket,
                        *ended.client_addr.lock().unwrap(),
                        ended.session_id,
                        ended.require_auth_ctrl,
                        &ended.auth_key,
                        &ended.client_nonce,
                        &ended.server_nonce,
                    );
                    ended.retire();
                    if let Some(ref mut inp) = virtual_input {
                        inp.reset_all();
                    }
                    #[cfg(target_os = "linux")]
                    update_pointer_area(&mut virtual_input, &kwin_guard);
                }
                if effects.config_changed {
                    run.follow(&host_config);
                    *launcher_host_name.lock().unwrap_or_else(|e| e.into_inner()) = host_config.host_name.clone();
                    // Keep browser capture aligned with the Deck while follow_outputs resolves the new pin.
                    *monitors_off.web_monitor.lock().unwrap_or_else(|p| p.into_inner()) =
                        web_monitor_for(run.monitor.as_deref(), kwin_guard.as_ref().map(|capture| capture.output_name.as_str()));
                }
                let _ = reply.try_send(answer);
            }
        }

        #[cfg(target_os = "linux")]
        if host_config.auto_update && update_poll.due(Instant::now()) {
            let streaming = session.is_some() || web_server.as_ref().is_some_and(web::WebServer::is_streaming);
            if !streaming {
                updater.maybe_auto_apply(false);
            }
        }

        // Reopen the KWin capture after standby or a mode change; move the Deck to the virtual display when the
        // monitors are switched off, and back when one returns (`display::Fallback`).
        #[cfg(target_os = "linux")]
        if kwin_source && monitors_off.check.due(Instant::now()) {
            let streaming = session.is_some() || web_server.as_ref().is_some_and(|w| w.is_streaming());
            let pinned = run.monitor.as_deref();
            if follow_outputs(&mut monitors_off, pinned, &host_config, streaming, &mut kwin_guard, &mut video_source) {
                kwin_reopened = true;
                // Keep pointer mapping bound to the isolated game window while one is active.
                if !session.as_ref().is_some_and(ActiveSession::is_isolated_video) {
                    update_pointer_area(&mut virtual_input, &kwin_guard);
                }
            }
            // Back on a monitor: the layout changes again once the virtual output has gone.
            if monitors_off.layout_settled()
                && !session.as_ref().is_some_and(ActiveSession::is_isolated_video)
            {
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

        // Drain isolated app window attach / move / close events off the background watcher thread.
        if watchdog_due && let Some(ref mut s) = session {
            let mut events = Vec::new();
            if let Some(ref ctrl) = s.isolated_app {
                while let Some(ev) = ctrl.try_recv() {
                    events.push(ev);
                }
            }
            for ev in events {
                match ev {
                    app_isolation::IsolatedAppEvent::AudioReady(mon) => {
                        s.set_isolated_monitor(Some(mon));
                    }
                    app_isolation::IsolatedAppEvent::AudioUnavailable => {
                        log::warn!("Isolated app audio unavailable, muting until the sink recovers");
                        s.set_isolated_monitor(None);
                    }
                    app_isolation::IsolatedAppEvent::Attached {
                        node_id,
                        title,
                        rect,
                        desktop,
                    } => {
                        log::info!(
                            "Isolated app window attached: '{title}' (PipeWire node_id={node_id}, rect={rect:?})"
                        );
                        s.isolated_window_attached = true;
                        #[cfg(target_os = "linux")]
                        if let Some(ref mut inp) = virtual_input {
                            inp.set_pointer_area(input::PointerArea::for_window(
                                rect,
                                desktop.unwrap_or(rect),
                                (s.width, s.height),
                            ));
                        }
                        #[cfg(not(target_os = "linux"))]
                        let _ = (rect, desktop);
                        #[cfg(target_os = "linux")]
                        s.change_video_source(video::VideoSource::PipeWireNode(node_id));
                        #[cfg(not(target_os = "linux"))]
                        let _ = (node_id, title);
                    }
                    app_isolation::IsolatedAppEvent::Moved { rect, desktop } => {
                        #[cfg(target_os = "linux")]
                        if let Some(ref mut inp) = virtual_input {
                            inp.set_pointer_area(input::PointerArea::for_window(
                                rect,
                                desktop.unwrap_or(rect),
                                (s.width, s.height),
                            ));
                        }
                        #[cfg(not(target_os = "linux"))]
                        let _ = (rect, desktop);
                    }
                    app_isolation::IsolatedAppEvent::Closed { app_name } => {
                        log::info!(
                            "Isolated app window closed for '{app_name}' — switching to waiting screen (desktop hidden)"
                        );
                        s.isolated_window_attached = false;
                        if let Some(ref mut inp) = virtual_input {
                            inp.reset_all();
                        }
                        s.change_video_source(video::VideoSource::WaitingApp {
                            title: format!("{app_name} closed"),
                            detail: "Hold LB+RB+A (or Ctrl+Shift+L) for Launcher, or wait if game restarts".into(),
                        });
                    }
                }
            }
        }

        if let Some(ref mut s) = session {
            let isolated = s.is_isolated_video();
            if !isolated && kwin_reopened {
                s.change_video_source(video_source.clone());
                #[cfg(target_os = "linux")]
                if let Some(size) = kwin_guard.as_ref().and_then(|k| k.size) {
                    (s.width, s.height) = fit_stream_size(s.requested_size, size);
                }
            }

            let recovered_source = s.poll_video_restart();
            #[cfg(target_os = "linux")]
            if let Some(source @ video::VideoSource::PipeWirePortal(_)) = recovered_source {
                video_source = source;
            }
            #[cfg(not(target_os = "linux"))]
            let _ = recovered_source;

            if watchdog_due
                && (isolated || !kwin_is_closed)
                && s.last_heal_attempt.elapsed() >= Duration::from_secs(2)
                && (s.video_source_changed || s.encoder.lock().unwrap().needs_restart())
            {
                s.restart_video();
            }
        }

        // Self-healing audio pipeline watchdog (handles output device switch, DPMS, or PipeWire restart). Tearing
        // the pipeline down and starting it again (`pactl`, bus waits) blocks for 50-150 ms, which input, resend
        // requests and pings must not wait out, so both happen on a thread of their own.
        if watchdog_due
            && let Some(ref mut s) = session
            && let Some(ref audio_tx) = s.audio_tx
            && (!s.isolated_audio_required || s.isolated_audio_monitor.is_some())
        {
            let test_tone = matches!(args.source, SourceMode::Test);
            let pinned_mon = s.isolated_audio_monitor.clone();
            match heal_in_background(
                "ds-audio-heal",
                &mut s.audio,
                &mut s.audio_heal_rx,
                &mut s.last_audio_heal,
                Duration::from_secs(2),
                audio::AudioEncoder::needs_restart,
                || {
                    let audio_tx = audio_tx.clone();
                    move || {
                        #[cfg(target_os = "linux")]
                        if let Some(mon) = pinned_mon {
                            return audio::AudioEncoder::start_pinned_monitor(&mon, audio_tx);
                        }
                        #[cfg(not(target_os = "linux"))]
                        let _ = pinned_mon;
                        audio::AudioEncoder::start(test_tone, audio_tx)
                    }
                },
            ) {
                HealStep::Idle => {}
                HealStep::Started => log::debug!("Restarting the audio capture pipeline in the background"),
                HealStep::Healed => log::info!("Audio capture pipeline self-healed cleanly!"),
                HealStep::Failed(e) => log::warn!("Audio self-heal failed (will retry in 2s): {e:#}"),
            }
        }

        // Gamepad snapshots and held keys/buttons have independent deadlines.
        if watchdog_due && let Some(ref mut s) = session {
            let (reset_gamepad, reset_kb_mouse) = s.input_freshness.poll(now);
            if reset_kb_mouse {
                s.input_order.last_mouse_buttons = 0;
                for pressed in s.input_order.latest_key_state.values_mut() {
                    *pressed = false;
                }
            }
            if let Some(ref mut inp) = virtual_input {
                if reset_gamepad {
                    inp.reset_gamepad();
                }
                if reset_kb_mouse {
                    inp.reset_kb_mouse();
                }
            }
        }

        // Expire idle session after 8s of client silence (survives brief mesh Wi-Fi roams!)
        if watchdog_due
            && let Some(ref s) = session
            && s.last_activity.elapsed() > Duration::from_secs(8)
        {
            log::info!(
                "Client {} ({}) timed out (sleep/disconnect) — pausing encoder until reconnect",
                *s.client_addr.lock().unwrap(),
                s.device_name
            );
            if let Some(ref mut inp) = virtual_input {
                inp.reset_all();
            }
            session.take().unwrap().retire();
            #[cfg(target_os = "linux")]
            update_pointer_area(&mut virtual_input, &kwin_guard);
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
                            "{peer} runs a different StreamDeck build (protocol v{theirs}, this host v{}): \
                             redeploy the client (scripts/deploy-to-steamdeck.sh) and restart the host so both match",
                            streamdeck_proto::PROTOCOL_VERSION
                        );
                    }
                    // A probe gets an empty reply in our version, so a client newer than v2 can say what is wrong.
                    if pkt[4..8] == [0; 4] && ping_limiter.allow(peer.ip(), Instant::now()) {
                        let _ = socket.send_to(&encode_pong_with_endpoints(0, 0, &[]), peer);
                    }
                }
                continue;
            }
        };
        let now = Instant::now();
        if ptype != PacketType::Ping
            && let Some(ref mut s) = session
            && s.session_id == pkt_sid
        {
            s.path.heard_from(now, *s.client_addr.lock().unwrap(), peer);
        }

        match ptype {
            PacketType::Ping => {
                // Advertise live endpoints only to local/overlay peers during pre-session probes.
                // Rate-limit all unauthenticated probes and return empty endpoint lists to public IPs.
                if pkt_sid == 0 {
                    if ping_limiter.allow(peer.ip(), now)
                        && let Ok(ts) = decode_ping_pong(body)
                    {
                        let snapshot = host_endpoints.snapshot();
                        let advertised = ping0_endpoints(peer.ip(), &host_endpoints, &snapshot);
                        let pong = encode_pong_with_endpoints(0, ts, advertised);
                        let _ = socket.send_to(&pong, peer);
                    }
                } else if let Some(ref mut s) = session
                    && s.session_id == pkt_sid
                {
                    let mut cur = s.client_addr.lock().unwrap();
                    let Ok((ts, flags, old_addr)) =
                        s.path.route_ping(now, peer, &mut cur, s.session_id, &s.auth_key, body)
                    else {
                        continue;
                    };
                    if let Some(old_addr) = old_addr {
                        s.prev_client_addr = Some((old_addr, now));
                        let peer_is_remote = host_endpoints.is_overlay_ip(peer.ip())
                            || !host_endpoints.is_local_peer(peer.ip());
                        let mut abr = s.abr.lock().unwrap();
                        s.route_gen.fetch_add(1, Ordering::AcqRel);
                        abr.on_route_change_for(peer_is_remote);
                        s.retransmit_cache.lock().unwrap().clear();
                        drop(abr);
                        log::info!("Client moved: {old_addr} -> {peer} (remote={peer_is_remote})");
                    }
                    drop(cur);
                    if flags & PONG_FLAG_ROUTE_ACTIVE != 0 {
                        s.last_activity = now;
                    }
                    let game_fps = s.encoder.lock().unwrap().game_fps();
                    let pong = session_pong(pkt_sid, ts, game_fps, flags);
                    let _ = socket.send_to(&pong, peer);
                }
            }

            #[cfg(target_os = "linux")]
            PacketType::UpdateInfoReq if pkt_sid == 0 => {
                let Some(auth) = device_store.authenticate(&psk, |key| decode_update_info_req(key, body).is_ok()) else {
                    continue;
                };
                let Ok(req) = decode_update_info_req(&auth.key, body) else { continue };
                if let Some(session) = &mut session
                    && session.auth_key == auth.key
                    && *session.client_addr.lock().unwrap() == peer
                {
                    session.client_version = Some(req.client_version);
                }
                let ota_port = web_server.as_ref().map_or(0, web::WebServer::port);
                let ota_cert = web_server.as_ref().and_then(web::WebServer::ota_cert_sha256);
                let ota_client = ota_cert
                    .filter(|_| streamdeck_proto::updater::UpdateTarget::current()
                        .is_some_and(|target| target.as_str() == req.target))
                    .and_then(|_| updater.ota_client_info());
                let reply = UpdateInfoReplyPayload {
                    host_version: env!("CARGO_PKG_VERSION").into(),
                    host_protocol: streamdeck_proto::PROTOCOL_VERSION,
                    latest_version: updater.release_status().latest_version.filter(|version| version.len() <= 32),
                    ota_available: ota_client.is_some(),
                    ota_port,
                    ota_size: ota_client.as_ref().map_or(0, |info| info.size),
                    ota_blake3: ota_client.map_or([0; 32], |info| info.blake3),
                    ota_cert_sha256: ota_cert.unwrap_or_default(),
                    nonce: req.nonce,
                    auth_tag: [0; 16],
                };
                if let Ok(packet) = encode_update_info_reply(&auth.key, &reply) {
                    let _ = socket.send_to(&packet, peer);
                }
            }

            PacketType::Hello => {
                let (hello, probe_rtt_us, hello_caps) = match decode_hello_ex(body) {
                    Ok(h) => h,
                    Err(e) => {
                        log::warn!("Malformed Hello from {peer}: {e}");
                        continue;
                    }
                };
                let require_auth_ctrl = hello_caps & HELLO_CAP_AUTH_CTRL != 0;
                let Some(auth) =
                    authenticate_tag(&device_store, &psk, "HELLO", &hello.nonce, b"", &hello.auth_tag)
                else {
                    log::warn!("Rejected unauthorized Hello from {peer} (no paired key)");
                    continue;
                };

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
                #[cfg(target_os = "linux")]
                let Some(update_stream) = updater.begin_stream() else {
                    continue;
                };
                // Remembered before anything is torn down, so that a copy can never end a session either.
                seen_hello_nonces.insert(hello.nonce);

                // Stop and fully join any existing session BEFORE starting the new encoder!
                if let Some(prev) = session.take() {
                    drop(prev);
                    if let Some(ref mut inp) = virtual_input {
                        inp.reset_all();
                    }
                }
                let launched_app = take_pending_app_for_peer(
                    &mut launcher.state.lock().unwrap().pending_app,
                    peer.ip(),
                    Instant::now(),
                );

                // With every monitor off in Desktop mode, make the virtual display now so the encoder starts at its size.
                #[cfg(target_os = "linux")]
                let created_virtual = if launched_app.is_none() && kwin_source {
                    let pinned = run.monitor.as_deref();
                    let replaced =
                        follow_outputs(&mut monitors_off, pinned, &host_config, true, &mut kwin_guard, &mut video_source);
                    if kwin_guard.is_none() {
                        log::warn!(
                            "No picture for {peer}: no monitor, and no virtual display (monitors-off streaming {})",
                            if host_config.virtual_display { "could not make one yet" } else { "is off" }
                        );
                        continue;
                    }
                    replaced && kwin_guard.as_ref().is_some_and(|k| k.virtual_output)
                } else {
                    false
                };

                let width = hello.width.clamp(640, 2560);
                let height = hello.height.clamp(400, 1600);
                #[cfg(target_os = "linux")]
                let requested_size = (width, height);
                #[cfg(target_os = "linux")]
                let (width, height) = if launched_app.is_none() {
                    match kwin_guard.as_ref().and_then(|k| k.size) {
                        Some(source) => fit_stream_size((width, height), source),
                        None => (width, height),
                    }
                } else {
                    (width, height)
                };
                let fps = hello.fps.clamp(30, 120);
                let mut codec = match hello.preferred_codec {
                    VideoCodec::Hevc10 if hevc10_unavailable => VideoCodec::Hevc,
                    requested => requested,
                };
                let max_br = hello.max_bitrate_kbps.min(run.max_bitrate).max(run.min_bitrate);

                // If the client just launched a specific app/game, isolate its window and audio stream.
                let mut isolated_app = None;
                let mut isolated_audio_required = false;
                let session_video_source = if let Some(ref app_info) = launched_app {
                    #[cfg(target_os = "linux")]
                    let (isolate_video, isolate_audio) = (
                        kwin_source && !matches!(args.source, SourceMode::Test),
                        run.audio && !matches!(args.source, SourceMode::Test),
                    );
                    #[cfg(not(target_os = "linux"))]
                    let (isolate_video, isolate_audio) = (false, false);
                    isolated_audio_required = isolate_audio;
                    let ctrl =
                        app_isolation::IsolatedAppController::start(app_info.clone(), isolate_video, isolate_audio);
                    let src = if ctrl.isolates_video() {
                        video::VideoSource::WaitingApp {
                            title: format!("Launching {}", app_info.name),
                            detail: "Waiting for game window — desktop is hidden".into(),
                        }
                    } else {
                        if !isolate_video {
                            log::info!(
                                "App window isolation requires KDE/KWin (--source auto/kwin); streaming current source for '{}'",
                                app_info.name
                            );
                        }
                        video_source.clone()
                    };
                    isolated_app = Some(ctrl);
                    src
                } else {
                    video_source.clone()
                };
                // Start cleanly at <=24 Mbps on LAN (<=12 Mbps on Tailscale/remote) so frame 1's keyframe
                // never floods a remote uplink or DERP relay into 200+ ms of startup bufferbloat.
                let peer_is_lan = host_endpoints.is_local_peer(peer.ip());
                let peer_is_remote = host_endpoints.is_overlay_ip(peer.ip()) || !peer_is_lan;
                let remote_start = probe_rtt_us.is_some_and(|rtt| rtt > 18_000) || peer_is_remote;
                let start_cap = if remote_start { 12_000u64 } else { 24_000u64 };
                let init_cap = start_cap.clamp(run.min_bitrate as u64, max_br as u64);
                let init_br = ((max_br as u64 * 50) / 100)
                    .clamp(run.min_bitrate as u64, init_cap) as u32;
                let session_id: u32 = rand::random::<u32>().max(1);
                let server_nonce: [u8; 16] = rand::random();
                let mut welcome_extra = [0u8; 20];
                welcome_extra[..4].copy_from_slice(&session_id.to_le_bytes());
                welcome_extra[4..20].copy_from_slice(&hello.nonce);
                let auth_tag = handshake_tag(&auth.key, "WELCOME", &server_nonce, &welcome_extra);

                let (mut frame_tx, mut frame_rx) = video::frame_channel();
                let frame_id_counter = Arc::new(std::sync::atomic::AtomicU32::new(1));
                let mut abr = AbrController::new(init_br, run.min_bitrate, max_br, fps);
                abr.set_remote_peer(peer_is_remote);
                if let Some(rtt_us) = probe_rtt_us {
                    abr.seed_initial_rtt_us(rtt_us, Instant::now());
                }
                let abr = Arc::new(Mutex::new(abr));
                #[cfg(target_os = "linux")]
                let mut rollback_startup = || {
                    let browser = web_server.as_ref().is_some_and(|w| w.is_streaming());
                    if display::rollback_virtual(created_virtual, browser) {
                        kwin_guard = None;
                        monitors_off.restore_primary_in_background();
                        *monitors_off.web_monitor.lock().unwrap_or_else(|p| p.into_inner()) = run.monitor.clone();
                    }
                };
                let encoder = match video::VideoEncoder::start(
                    &session_video_source,
                    codec,
                    width,
                    height,
                    fps,
                    init_br,
                    frame_tx.clone(),
                    Arc::clone(&frame_id_counter),
                    Arc::clone(&abr),
                )
                .and_then(|enc| if codec == VideoCodec::Hevc10 { enc.check_main10_startup() } else { Ok(enc) })
                {
                    Ok(enc) => Arc::new(Mutex::new(enc)),
                    Err(e) if codec == VideoCodec::Hevc10 => {
                        hevc10_unavailable = true;
                        log::warn!("10-bit HEVC10 unavailable on host ({e}); falling back cleanly to 8-bit HEVC");
                        codec = VideoCodec::Hevc;
                        (frame_tx, frame_rx) = video::frame_channel();
                        match video::VideoEncoder::start(
                            &session_video_source,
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
                                #[cfg(target_os = "linux")]
                                rollback_startup();
                                continue;
                            }
                        }
                    }
                    Err(e) => {
                        log::error!("Failed to start video encoder: {e:?}");
                        #[cfg(target_os = "linux")]
                        rollback_startup();
                        continue;
                    }
                };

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
                let retransmit_cache = Arc::new(Mutex::new(ShardRetransmitCache::new(RETRANSMIT_CACHE_SHARDS)));
                let stop_flag = Arc::new(AtomicBool::new(false));
                let client_addr_shared = Arc::new(Mutex::new(peer));
                let route_gen = Arc::new(AtomicU64::new(0));

                // Spawn A-MPDU-batched, zero-spin `sendmmsg` video sender thread + immediate per-batch NACK cache
                let start_video = || {
                    let sock = Arc::clone(&socket);
                    let abr_c = Arc::clone(&abr);
                    let cache_c = Arc::clone(&retransmit_cache);
                    let route_gen_c = Arc::clone(&route_gen);
                    let stop_c = Arc::clone(&stop_flag);
                    let peer_c = Arc::clone(&client_addr_shared);
                    let endpoints_c = host_endpoints.clone();
                    std::thread::Builder::new()
                        .name("ds-video-tx".into())
                        .spawn(move || {
                            // Eliminate Linux default 50µs timer coalescing slack for microsecond-accurate A-MPDU pacing!
                            #[cfg(target_os = "linux")]
                            unsafe {
                                libc::prctl(libc::PR_SET_TIMERSLACK, 1, 0, 0, 0);
                            }
                            let mut fec = FecCodecCache::new();
                            let mut pacer = FramePacer::new(fps);
                            let mut packet_seq = 1u32;
                            let mut sent_keyframe = false;
                            let mut wan_next_batch = None;
                            let mut pacer_route_gen = 0;

                            while !stop_c.load(Ordering::Relaxed) {
                                let frame = match frame_rx.recv_timeout(Duration::from_millis(50)) {
                                    Ok(f) => f,
                                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                                };
                                if !sent_keyframe && !frame.is_keyframe {
                                    continue;
                                }
                                let frame_id = frame.frame_id;

                                let (dst, decision, wire_kbps, frame_route_gen) = {
                                    let dst = peer_c.lock().unwrap();
                                    let guard = abr_c.lock().unwrap();
                                    (*dst, guard.decision(Instant::now()), guard.wire_kbps(), route_gen_c.load(Ordering::Acquire))
                                };
                                let dst_is_lan = endpoints_c.is_local_peer(dst.ip());
                                let max_payload = if decision.link_class == LinkClass::RemoteWan
                                    || !dst_is_lan
                                    || endpoints_c.is_overlay_ip(dst.ip())
                                {
                                    REMOTE_SHARD_PAYLOAD
                                } else {
                                    MAX_SHARD_PAYLOAD
                                };
                                let parity = parity_for(
                                    frame.data.len().div_ceil(max_payload),
                                    decision.protect_loss,
                                    frame.is_keyframe,
                                );

                                let (data_shards, parity_shards, shards) = match fec
                                    .encode_frame_with_headroom_and_mtu(
                                        &frame.data,
                                        parity,
                                        VIDEO_SHARD_OVERHEAD,
                                        max_payload,
                                    ) {
                                    Ok(x) => x,
                                    Err(e) => {
                                        log::warn!("FEC encode error: {e}");
                                        continue;
                                    }
                                };

                                if pacer_route_gen != frame_route_gen {
                                    pacer = FramePacer::new(fps);
                                    pacer_route_gen = frame_route_gen;
                                    wan_next_batch = None;
                                }
                                let wan = decision.link_class == LinkClass::RemoteWan;
                                let total_shards = shards.len();
                                let (mut frame_start, plan) = pacer.plan_frame_paced(
                                    total_shards,
                                    decision.link_class,
                                    frame.is_keyframe,
                                    wire_kbps,
                                    Instant::now(),
                                );
                                let flags = if frame.is_keyframe {
                                    VIDEO_FLAG_KEYFRAME
                                } else {
                                    0
                                };
                                let frame_len = frame.data.len() as u32;

                                if wan {
                                    if let Some(deadline) = wan_next_batch {
                                        frame_start = frame_start.max(deadline);
                                    }
                                } else {
                                    wan_next_batch = None;
                                }
                                FramePacer::sleep_until(frame_start);
                                let mut next_send = frame_start;
                                let mut sent_bytes = 0usize;

                                // Shards come with room for the headers in front: each becomes its datagram in place.
                                let batch_size = plan.batch_size.max(1);
                                let mut shard_iter = shards.into_iter().enumerate();
                                for batch_i in 0..total_shards.div_ceil(batch_size) {
                                    if batch_i > 0 && !plan.batch_spacing.is_zero() {
                                        FramePacer::sleep_until(next_send);
                                    }
                                    if stop_c.load(Ordering::Relaxed)
                                        || route_gen_c.load(Ordering::Acquire) != frame_route_gen
                                    {
                                        break;
                                    }
                                    let send_time_us = epoch.elapsed().as_micros() as u32;
                                    let mut batch_pkts: Vec<(u16, Arc<Vec<u8>>)> =
                                        Vec::with_capacity(batch_size.min(total_shards));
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
                                    // Publish each batch immediately, unless migration has invalidated its route.
                                    let mut cache = cache_c.lock().unwrap();
                                    if route_gen_c.load(Ordering::Acquire) != frame_route_gen {
                                        break;
                                    }
                                    let shard_count = batch_pkts.len();
                                    cache.insert_batch(frame_id, batch_pkts);
                                    drop(cache);
                                    if wan {
                                        // Reserve the last batch's wire time even if this was a single-batch frame.
                                        let bits = (shard_count * (REMOTE_SHARD_PAYLOAD + VIDEO_SHARD_OVERHEAD) * 8) as u64;
                                        let spacing = if batch_i + 1 == total_shards.div_ceil(batch_size) {
                                            Duration::from_nanos((bits * 1_000_000).div_ceil(u64::from(wire_kbps.max(1))))
                                        } else {
                                            plan.batch_spacing
                                        };
                                        next_send = streamdeck_proto::pacer::rebase_deadline(
                                            Instant::now(), next_send + spacing, spacing,
                                        );
                                        wan_next_batch = Some(next_send);
                                    } else {
                                        next_send += plan.batch_spacing;
                                    }
                                }
                                if sent_bytes > 0 {
                                    sent_keyframe |= frame.is_keyframe;
                                    record_frame_sent(
                                        &abr_c, &route_gen_c, frame_route_gen,
                                        packet_seq.wrapping_sub(1), sent_bytes,
                                    );
                                }
                            }
                            log::debug!("Video sender thread exited for session {session_id}");
                        })
                };
                let video_thread = match start_after_welcome(&socket, peer, &welcome_packet, start_video) {
                    Ok(thread) => thread,
                    Err(e) => {
                        log::warn!("Could not start stream for {peer}: {e}");
                        #[cfg(target_os = "linux")]
                        rollback_startup();
                        continue;
                    }
                };
                encoder.lock().unwrap().request_keyframe();

                let mut audio_tx_opt = None;
                let mut audio_thread = None;
                let mut audio = None;
                let mut audio_heal_rx = None;
                let mut last_audio_heal = Instant::now();
                if run.audio {
                    // A 2-frame cap keeps audio current if its sender stalls.
                    let audio_tx = audio::AudioQueue::new(epoch);
                    let audio_rx = audio_tx.clone();
                    let sock = Arc::clone(&socket);
                    let stop_c = Arc::clone(&stop_flag);
                    let peer_c = Arc::clone(&client_addr_shared);
                    let endpoints_c = host_endpoints.clone();
                    match std::thread::Builder::new().name("ds-audio-tx".into()).spawn(move || {
                        let mut previous: Option<audio::CapturedAudio> = None;
                        let mut warn_oversize = Every::new(Duration::from_secs(5), Instant::now());
                        while !stop_c.load(Ordering::Relaxed) {
                            let Some(frame) = audio_rx.recv_timeout(Duration::from_millis(50)) else {
                                previous = None;
                                continue;
                            };
                            let dst = *peer_c.lock().unwrap();
                            let remote = endpoints_c.is_overlay_ip(dst.ip()) || !endpoints_c.is_local_peer(dst.ip());
                            let budget = audio_udp_payload_budget(remote);
                            match streamdeck_proto::packet::encode_session_audio_frame_bounded(
                                session_id,
                                frame.seq,
                                u64::from(frame.sent_us),
                                &frame.opus,
                                previous.as_ref().map_or(frame.seq, |prev| prev.seq),
                                frame.redundant(previous.as_ref()),
                                budget,
                            ) {
                                Ok(pkt) => { let _ = sock.send_to(&pkt, dst); }
                                Err(e) if warn_oversize.due(Instant::now()) => {
                                    log::warn!("Dropping audio frame exceeding {budget}-byte UDP payload: {e}");
                                }
                                Err(_) => {}
                            }
                            previous = Some(frame);
                        }
                    }) {
                        Ok(thread) => {
                            audio_thread = Some(thread);
                            if !isolated_audio_required {
                                let test_tone = matches!(args.source, SourceMode::Test);
                                let result = heal_in_background(
                                    "ds-audio-init",
                                    &mut audio,
                                    &mut audio_heal_rx,
                                    &mut last_audio_heal,
                                    Duration::ZERO,
                                    audio::AudioEncoder::needs_restart,
                                    || {
                                        let audio_tx = audio_tx.clone();
                                        move || audio::AudioEncoder::start(test_tone, audio_tx)
                                    },
                                );
                                if let HealStep::Failed(e) = result {
                                    log::warn!("Audio capture unavailable ({e:#}); retrying in the background");
                                }
                            }
                            audio_tx_opt = Some(audio_tx);
                        }
                        Err(e) => log::warn!("Could not start audio sender: {e}"),
                    }
                }

                log::info!(
                    "Authenticated client {peer} ({}): session={session_id} {width}x{height}@{fps}Hz codec={} max={}kbps init={}kbps",
                    auth.device_name,
                    codec.name(),
                    max_br,
                    init_br
                );
                device_seen(&mut device_store, &auth, peer);

                // Asked anew each time: monitors may have been moved around since the last session.
                #[cfg(target_os = "linux")]
                if !isolated_app.as_ref().is_some_and(app_isolation::IsolatedAppController::isolates_video) {
                    update_pointer_area(&mut virtual_input, &kwin_guard);
                }

                session = Some(ActiveSession {
                    session_id,
                    #[cfg(target_os = "linux")]
                    device_id: auth.device_id,
                    #[cfg(target_os = "linux")]
                    client_version: None,
                    #[cfg(target_os = "linux")]
                    _update_stream: update_stream,
                    device_name: auth.device_name,
                    #[cfg(target_os = "linux")]
                    started_at_unix: now_unix(),
                    #[cfg(target_os = "linux")]
                    app_name: launched_app.map(|app| app.name),
                    #[cfg(target_os = "linux")]
                    requested_size,
                    last_bitrate_req_id: None,
                    last_bitrate_ack: Vec::new(),
                    last_rtt_us: probe_rtt_us.unwrap_or_default(),
                    last_loss_permille: 0,
                    client_nonce: hello.nonce,
                    server_nonce,
                    require_auth_ctrl,
                    welcome_packet,
                    client_addr: client_addr_shared,
                    prev_client_addr: None,
                    cipher: InputCipher::new_with_nonces(
                        &auth.key,
                        session_id,
                        Some(&hello.nonce),
                        Some(&server_nonce),
                    ),
                    auth_key: auth.key,
                    abr,
                    encoder,
                    session_video_source,
                    video_source_generation: 0,
                    video_source_changed: false,
                    video_restart: VideoRestart { pending: None },
                    isolated_app,
                    isolated_window_attached: false,
                    isolated_audio_monitor: None,
                    isolated_audio_required,
                    frame_tx,
                    frame_id_counter,
                    width,
                    height,
                    fps,
                    codec,
                    retransmit_cache,
                    route_gen,
                    audio,
                    audio_tx: audio_tx_opt,
                    last_audio_heal,
                    audio_heal_rx,
                    stop_flag,
                    video_thread: Some(video_thread),
                    audio_thread,
                    started_at: Instant::now(),
                    last_activity: Instant::now(),
                    path: ClientPath::new(Instant::now()),
                    last_heal_attempt: Instant::now(),
                    input_window: InputReplayWindow::default(),
                    input_order: InputOrderGuard::default(),
                    input_freshness: NativeInputFreshness::new(Instant::now()),
                    report: QualityReport::new(0),
                });
            }

            PacketType::Feedback => {
                // Delayed feedback from the draining path must not train the new route's ABR.
                if let Some(ref mut s) = session
                    && s.sent_by(pkt_sid, peer)
                    && let Ok(fb) = decode_feedback(body)
                {
                    s.last_activity = Instant::now();
                    s.last_rtt_us = fb.rtt_us;
                    s.last_loss_permille = fb.loss_permille;
                    #[cfg(target_os = "linux")]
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
                    && s.accepts_peer(pkt_sid, peer, now)
                    && let Ok((last_good, tag)) = decode_keyframe_req_auth(body)
                {
                    if !s.verify_ctrl_tag("KEYFRAME", &last_good.to_le_bytes(), tag) {
                        log::debug!("Ignored unauthenticated KeyframeReq from {peer}");
                        continue;
                    }
                    s.last_activity = Instant::now();
                    let rtt_ms = s.last_rtt_us as f32 / 1000.0;
                    let triggered = s.encoder.lock().unwrap().request_keyframe_with_rtt(rtt_ms);
                    // Only count ABR recovery when a keyframe was actually triggered past startup.
                    if triggered && s.started_at.elapsed() >= Duration::from_millis(1500) {
                        s.abr.lock().unwrap().on_keyframe_request();
                    }
                }
            }

            PacketType::Nack => {
                // Retransmissions belong to the active route and share one bounded, non-sleeping dispatch.
                if let Some(ref mut s) = session
                    && s.sent_by(pkt_sid, peer)
                    && let Ok((frame_id, missing_shards)) = decode_nack(body)
                {
                    s.last_activity = now;
                    let cooldown = (Duration::from_micros(u64::from(s.last_rtt_us)) / 2)
                        .clamp(Duration::from_millis(8), Duration::from_millis(40));
                    let shards: Vec<_> = {
                        let mut cache = s.retransmit_cache.lock().unwrap();
                        missing_shards
                            .into_iter()
                            .filter_map(|idx| cache.take_for_resend(frame_id, idx, now, cooldown))
                            .take(MAX_RESENDS_PER_NACK)
                            .collect()
                    };
                    if !shards.is_empty() {
                        let to_send: Vec<_> = shards.iter().map(|p| &p[..]).collect();
                        let bytes = send_udp_batch(&socket, peer, &to_send);
                        if bytes > 0 {
                            s.abr.lock().unwrap().on_retransmit(bytes);
                        }
                    }
                    log::debug!("NACK frame={frame_id}: dispatched {} shards", shards.len());
                }
            }

            PacketType::SetBitrateCap => {
                if let Some(ref mut s) = session
                    && s.accepts_peer(pkt_sid, peer, now)
                    && let Ok((_, req_id, tag)) = decode_set_bitrate_cap_auth(body)
                {
                    let payload = if body.len() == 4 {
                        &body[..4]
                    } else {
                        &body[..8]
                    };
                    if !s.verify_ctrl_tag("BITRATE_CAP", payload, tag) {
                        log::debug!("Ignored unauthenticated SetBitrateCap from {peer}");
                        continue;
                    }
                    match cap_request(s.last_bitrate_req_id, req_id) {
                        CapRequest::Stale => continue,
                        CapRequest::Duplicate => {
                            let _ = socket.send_to(&s.last_bitrate_ack, peer);
                            continue;
                        }
                        CapRequest::Apply => {}
                    }
                    let update = apply_bitrate_cap(
                        &mut s.abr.lock().unwrap(),
                        payload,
                        s.session_id,
                        run.min_bitrate,
                        run.max_bitrate,
                        now,
                    );
                    if let Ok((clamped, target, ack)) = update {
                        s.last_activity = now;
                        s.encoder.lock().unwrap().force_update_rate(target);
                        let _ = socket.send_to(&ack, peer);
                        if req_id != 0 {
                            s.last_bitrate_req_id = Some(req_id);
                            s.last_bitrate_ack = ack;
                        }
                        log::info!("Client adjusted live bitrate cap -> {clamped} kbps");
                    }
                }
            }

            // Authenticated here, so that only the paired client's requests take a place in the launcher's queue.
            PacketType::AppListReq => {
                if let Ok((nonce, auth_tag)) = decode_app_list_req(body) {
                    let Some(auth) = authenticate_tag(&device_store, &psk, "APPLIST", &nonce, b"", &auth_tag) else {
                        log::warn!("Rejected unauthorized AppListReq from {peer} (no paired key)");
                        continue;
                    };
                    device_seen(&mut device_store, &auth, peer);
                    clear_pending_app_for_peer(&mut launcher.state.lock().unwrap().pending_app, peer.ip());
                    queue_launcher_job(&launcher, LauncherJob::AppList { peer, nonce }, peer);
                }
            }

            PacketType::CoverArtReq => {
                if let Ok((app_id, want_chunk, nonce, auth_tag)) = decode_cover_art_req(body) {
                    let extra = app_id.to_le_bytes();
                    if authenticate_tag(&device_store, &psk, "COVERART", &nonce, &extra, &auth_tag).is_none() {
                        log::warn!("Rejected unauthorized CoverArtReq from {peer} (no paired key)");
                        continue;
                    }
                    queue_launcher_job(&launcher, LauncherJob::CoverArt { peer, app_id, want_chunk }, peer);
                }
            }

            PacketType::LaunchApp => {
                if let Ok((app_id, nonce, auth_tag)) = decode_launch_app(body) {
                    let extra = app_id.to_le_bytes();
                    let Some(auth) = authenticate_tag(&device_store, &psk, "LAUNCH", &nonce, &extra, &auth_tag) else {
                        log::warn!("Rejected unauthorized LaunchApp from {peer} (no paired key)");
                        continue;
                    };
                    device_seen(&mut device_store, &auth, peer);
                    if app_id == 0 {
                        acknowledge_desktop(&socket, &launcher.state, peer, &nonce, &auth.key);
                        continue;
                    }
                    let job = LauncherJob::Launch { peer, app_id, nonce, reply_key: auth.key };
                    queue_launcher_job(&launcher, job, peer);
                }
            }

            // Host settings from the launcher take the control socket's path through `handle_control`.
            #[cfg(target_os = "linux")]
            PacketType::SettingsReq => {
                let now = Instant::now();
                let (req, auth) = match authenticate_settings(&device_store, &psk, body) {
                    Ok(found) => found,
                    Err(e) => {
                        settings_gate.turn_away(peer, &e, now);
                        continue;
                    }
                };
                device_seen(&mut device_store, &auth, peer);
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
                            || start_web_server(&args, &run, run.web_port, web_source, Arc::clone(&launcher_host_name), &updater, &device_keys),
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
                let _ = socket.send_to(&encode_settings_reply(&auth.key, &reply), peer);
            }

            // Unauthenticated by nature: `pairing` gates them to local addresses and limits the rate of replies.
            #[cfg(target_os = "linux")]
            PacketType::DiscoverReq | PacketType::PairInit | PacketType::PairConfirm => {
                let host_name = host_config.effective_host_name();
                let endpoints = host_endpoints.snapshot();
                let host = pairing::LanHost {
                    discoverable: host_config.discoverable,
                    identity: &identity,
                    host_name: &host_name,
                    udp_port: args.port,
                    web_port: web_server.as_ref().map_or(run.web_port, web::WebServer::port),
                    web_enabled: web_server.is_some(),
                    streaming: session.is_some() || web_server.as_ref().is_some_and(|w| w.is_streaming()),
                    endpoints: &endpoints,
                };
                let answer = lan_pairing.handle(ptype, body, peer, &host, &mut device_store, Instant::now());
                if let Some(reply) = answer.reply
                    && let Err(e) = socket.send_to(&reply, peer)
                {
                    log::debug!("Could not answer {ptype:?} from {peer}: {e}");
                }
                if let Some(notice) = answer.notice {
                    show_pairing_notice(notice);
                }
            }

            PacketType::InputEncrypted => {
                if let Some(ref mut s) = session
                    && s.accepts_peer(pkt_sid, peer, now)
                    && let Ok((seq, ct)) = decode_input_encrypted(body)
                    && let Some(ev) = open_input(&mut s.input_window, &s.cipher, s.session_id, seq, ct)
                {
                    s.last_activity = now;
                    // While an isolated app shows its waiting screen, ignore input so clicks never hit the hidden desktop.
                    if s.is_isolated_video() && !s.isolated_window_attached {
                        continue;
                    }
                    if let Some(ev) = s.input_order.filter(ev, seq)
                        && let Some(ref mut inp) = virtual_input
                    {
                        let _ = match ev {
                            // A Held packet has only 12 key slots. Preserve newer keys even if they
                            // did not fit when the filter merged their states into the snapshot.
                            InputEvent::Held(held) => {
                                inp.apply_held(held, |code| s.input_order.key_seq.contains_key(&code))
                            }
                            _ => inp.apply(ev),
                        };
                        s.input_freshness.record(ev, now);
                    }
                }
            }

            PacketType::Disconnect => {
                if let Some(ref s) = session
                    && s.accepts_peer(pkt_sid, peer, now)
                    && let Ok(tag) = decode_disconnect_tag(body)
                {
                    if !s.verify_ctrl_tag("DISCONNECT", b"", tag) {
                        log::debug!("Ignored unauthenticated Disconnect from {peer}");
                        continue;
                    }
                    log::info!("Client {peer} disconnected cleanly");
                    session.take().unwrap().retire();
                    if let Some(ref mut inp) = virtual_input {
                        inp.reset_all();
                    }
                    #[cfg(target_os = "linux")]
                    update_pointer_area(&mut virtual_input, &kwin_guard);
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
        drop(kwin_guard.take());
        restore_physical_primary(&monitors_off.primary);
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
        ClientPath, Every, HealStep, InputOrderGuard, InputReplayWindow, LauncherJob, NativeInputFreshness,
        NonceHistory, ShardRetransmitCache, apply_bitrate_cap, bind_dual_stack_udp, fit_stream_size,
        from_session_client, heal_in_background, is_draining_peer, open_input, queue_launcher_job, spawn_launcher,
        start_after_welcome,
    };
    use super::{
        CliPins, DeckSessionInfo, JsonContext, JsonEffects, RunSettings, RuntimeFacts, authenticate_settings,
        authenticate_tag, config, control, devices, display, handle_control, handle_json_control,
    };
    use streamdeck_proto::crypto::InputCipher;
    use streamdeck_proto::packet::{
        GamepadState, HeldInput, InputEvent, PacketType, decode_app_list_chunk, parse_header,
    };
    use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
    use std::os::fd::AsRawFd;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    struct PskTestDir(std::path::PathBuf);

    impl PskTestDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "streamdeck-psk-test-{}-{:016x}",
                std::process::id(),
                rand::random::<u64>()
            ));
            std::fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for PskTestDir {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn existing_psk_and_directory_permissions_are_migrated() {
        use std::os::unix::fs::PermissionsExt;

        let dir = PskTestDir::new();
        let path = dir.0.join("psk");
        std::fs::set_permissions(&dir.0, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(&path, "existing-key\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        assert_eq!(super::load_or_create_psk_at(&path).unwrap(), "existing-key");
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(&dir.0).unwrap().permissions().mode() & 0o777, 0o700);
    }

    #[test]
    fn psk_symlinks_are_refused_including_dangling_links() {
        let dir = PskTestDir::new();
        let target = dir.0.join("target");
        let path = dir.0.join("psk");
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(super::load_or_create_psk_at(&path).is_err());
        assert!(!target.exists());

        std::fs::write(&target, "untouched").unwrap();
        assert!(super::load_or_create_psk_at(&path).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "untouched");
        assert!(std::fs::symlink_metadata(&path).unwrap().is_symlink());
    }

    #[test]
    fn concurrent_psk_startups_agree_on_one_persisted_key() {
        const STARTUPS: usize = 16;
        let dir = PskTestDir::new();
        let parent = dir.0.join("streamdeck");
        let path = parent.join("psk");
        let barrier = std::sync::Barrier::new(STARTUPS);
        let keys = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..STARTUPS)
                .map(|_| scope.spawn(|| {
                    barrier.wait();
                    super::load_or_create_psk_at(&path).unwrap()
                }))
                .collect();
            workers.into_iter().map(|worker| worker.join().unwrap()).collect::<Vec<_>>()
        });

        let persisted = std::fs::read_to_string(path).unwrap();
        assert_eq!(persisted.trim().len(), 24);
        assert!(keys.iter().all(|key| key == persisted.trim()));
        assert_eq!(std::fs::read_dir(parent).unwrap().count(), 1);
    }

    #[test]
    fn video_restart_rejects_duplicates_even_after_source_changes() {
        let mut restart = super::VideoRestart { pending: None };
        let key = super::VideoRestartKey { session_id: 5, source_generation: 1 };
        let next = super::VideoRestartKey { source_generation: 2, ..key };
        let (release, wait) = std::sync::mpsc::channel();
        assert!(restart.start(key, move || wait.recv().unwrap()).unwrap());
        assert!(!restart.start(key, || panic!("duplicate restart")).unwrap());
        assert!(!restart.start(next, || panic!("overlapping source restart")).unwrap());
        release.send(()).unwrap();
    }

    #[tokio::test]
    async fn video_restart_discards_results_for_another_session_or_generation() {
        let original = super::VideoRestartKey { session_id: 5, source_generation: 1 };
        for current in [
            super::VideoRestartKey { session_id: 6, ..original },
            super::VideoRestartKey { source_generation: 2, ..original },
        ] {
            let (tx, rx) = std::sync::mpsc::channel();
            tx.send(5).unwrap();
            let mut restart = super::VideoRestart { pending: Some((original, rx)) };
            assert!(restart.poll(current).is_none());
            assert!(restart.pending.is_none());
        }
    }

    #[test]
    fn delayed_video_restart_allows_udp_loop_to_make_progress() {
        let mut restart = super::VideoRestart { pending: None };
        let key = super::VideoRestartKey { session_id: 5, source_generation: 1 };
        let (release, wait) = std::sync::mpsc::channel();
        assert!(restart.start(key, move || wait.recv_timeout(Duration::from_secs(2)).unwrap()).unwrap());

        let receiver = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        receiver.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let sender = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        sender.send_to(b"ping", receiver.local_addr().unwrap()).unwrap();
        assert!(restart.poll(key).is_none());
        let mut packet = [0; 8];
        let (len, _) = receiver.recv_from(&mut packet).unwrap();
        assert_eq!(&packet[..len], b"ping");
        release.send(42).unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(result) = restart.poll(key) {
                assert_eq!(result.unwrap(), 42);
                break;
            }
            assert!(Instant::now() < deadline, "restart worker never returned");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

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
    fn first_backup_wins_each_migration_timestamp() {
        use streamdeck_proto::packet::{PONG_FLAG_ROUTE_ACTIVE, encode_ping_migrate};
        let now = Instant::now();
        let old = "127.0.0.1:40000".parse().unwrap();
        let a = "127.0.0.1:40001".parse().unwrap();
        let b = "127.0.0.1:40002".parse().unwrap();
        for (first, second) in [(a, b), (b, a)] {
            let mut current = old;
            let mut path = ClientPath::new(now);
            for (peer, ts, active, previous) in [
                (first, 100, PONG_FLAG_ROUTE_ACTIVE, Some(old)),
                (second, 100, 0, None),
                (first, 100, PONG_FLAG_ROUTE_ACTIVE, None),
                (second, 101, PONG_FLAG_ROUTE_ACTIVE, Some(first)),
            ] {
                let packet = encode_ping_migrate(7, ts, "paired");
                let (_, sid, body) = parse_header(&packet).unwrap();
                assert_eq!(path.route_ping(now, peer, &mut current, sid, "paired", body).unwrap(),
                    (ts, active, previous));
                assert_eq!(current, if ts == 100 { first } else { second });
            }
            assert!(!path.ping(now + ClientPath::QUIET, 101, true));
        }
    }

    #[test]
    fn authenticated_ping_moves_the_stream_and_marks_its_pong_active() {
        use streamdeck_proto::packet::{PONG_FLAG_ROUTE_ACTIVE, decode_pong_flags, encode_ping_migrate};
        let now = Instant::now();
        let old = "127.0.0.1:40000".parse().unwrap();
        let next = "127.0.0.1:40001".parse().unwrap();
        let mut current = old;
        let mut path = ClientPath::new(now);
        let packet = encode_ping_migrate(7, 100, "paired");
        let (_, sid, body) = parse_header(&packet).unwrap();

        let moved_at = now + Duration::from_millis(10);
        let (ts, flags, previous) = path.route_ping(moved_at, next, &mut current, sid, "paired", body).unwrap();
        assert_eq!(current, next);
        assert_eq!(previous, Some(old));
        assert_eq!(path.heard_at, moved_at);
        let pong = super::session_pong(sid, ts, 60, flags);
        let (kind, reply_sid, reply_body) = parse_header(&pong).unwrap();
        assert_eq!((kind, reply_sid, ts), (PacketType::Pong, 7, 100));
        assert_eq!(decode_pong_flags(reply_body), PONG_FLAG_ROUTE_ACTIVE);
        assert_eq!(&reply_body[8..10], &600u16.to_le_bytes());

        let stale = encode_ping_migrate(7, 99, "paired");
        let (_, _, body) = parse_header(&stale).unwrap();
        assert_eq!(path.route_ping(now + Duration::from_secs(1), old, &mut current, sid, "paired", body).unwrap(),
            (99, 0, None));
        assert_eq!(current, next);
    }

    #[test]
    fn forged_migration_does_not_switch_even_after_quiet() {
        use streamdeck_proto::packet::encode_ping_migrate;
        let now = Instant::now();
        let old = "127.0.0.1:40000".parse().unwrap();
        let next = "127.0.0.1:40001".parse().unwrap();
        let mut current = old;
        let mut path = ClientPath::new(now);
        let packet = encode_ping_migrate(7, 200, "wrong key");
        let (_, sid, body) = parse_header(&packet).unwrap();

        let quiet = now + ClientPath::QUIET;
        assert_eq!(path.route_ping(quiet, next, &mut current, sid, "paired", body).unwrap(), (200, 0, None));
        assert_eq!(current, old);
        assert_eq!(path.heard_at, now);
        assert_eq!(path.newest_ping_us, 0);
    }

    #[test]
    fn draining_packets_do_not_delay_the_next_route_move() {
        use streamdeck_proto::packet::{encode_ping, encode_ping_migrate};
        let now = Instant::now();
        let old = "127.0.0.1:40000".parse().unwrap();
        let next = "127.0.0.1:40001".parse().unwrap();
        let third = "127.0.0.1:40002".parse().unwrap();
        let mut current = old;
        let mut path = ClientPath::new(now);
        let ping = encode_ping_migrate(7, 100, "paired");
        let (_, sid, body) = parse_header(&ping).unwrap();
        let (_, _, previous) = path.route_ping(now, next, &mut current, sid, "paired", body).unwrap();
        let draining = previous.map(|addr| (addr, now));

        let old_packet_at = now + ClientPath::QUIET - Duration::from_millis(1);
        assert!(is_draining_peer(draining, old, old_packet_at));
        assert!(is_draining_peer(draining, old, now + Duration::from_millis(699)));
        assert!(!is_draining_peer(draining, old, now + Duration::from_millis(700)));
        assert!(!is_draining_peer(draining, third, old_packet_at));
        path.heard_from(old_packet_at, current, old);
        assert_eq!(path.heard_at, now);
        let probe = encode_ping(sid, 101);
        let (_, _, body) = parse_header(&probe).unwrap();
        let (_, _, previous) = path.route_ping(now + ClientPath::QUIET, third, &mut current, sid, "paired", body).unwrap();
        assert_eq!(previous, Some(next));
        assert_eq!(current, third);
    }

    #[test]
    fn feedback_only_counts_on_the_active_route_while_old_input_drains() {
        let now = Instant::now();
        let old = "127.0.0.1:40000".parse().unwrap();
        let active = "127.0.0.1:40001".parse().unwrap();
        let current = std::sync::Mutex::new(active);
        assert!(is_draining_peer(Some((old, now)), old, now));
        assert!(!from_session_client(7, &current, 7, old));
        assert!(from_session_client(7, &current, 7, active));
    }

    #[test]
    fn bitrate_cap_requests_use_serial_order_and_keep_legacy_zero() {
        use super::{CapRequest::*, cap_request};
        assert_eq!(cap_request(None, u32::MAX), Apply);
        assert_eq!(cap_request(Some(42), 41), Stale);
        assert_eq!(cap_request(Some(42), 42), Duplicate);
        assert_eq!(cap_request(Some(42), 43), Apply);
        assert_eq!(cap_request(Some(u32::MAX), 1), Apply);
        assert_eq!(cap_request(Some(1), u32::MAX), Stale);
        assert_eq!(cap_request(Some(1), 1 + (1 << 31)), Stale);
        assert_eq!(cap_request(Some(42), 0), Apply);
    }

    #[test]
    fn kick_notifies_twice_and_signs_for_capable_clients() {
        use streamdeck_proto::packet::decode_disconnect_tag;
        let host = UdpSocket::bind("127.0.0.1:0").unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        client.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        for signed in [true, false] {
            super::send_kick_disconnect(&host, client.local_addr().unwrap(), 7, signed, "paired", &[1; 16], &[2; 16]);
            for _ in 0..2 {
                let mut buf = [0; 128];
                let n = client.recv(&mut buf).unwrap();
                let (kind, sid, body) = parse_header(&buf[..n]).unwrap();
                assert_eq!((kind, sid), (PacketType::Disconnect, 7));
                let tag = decode_disconnect_tag(body).unwrap();
                assert_eq!(tag.is_some(), signed);
                assert!(super::verify_ctrl_tag("paired", sid, &[1; 16], &[2; 16], signed, "DISCONNECT", b"", tag));
            }
        }
    }

    #[test]
    fn bitrate_cap_ack_confirms_clamped_value_and_request_id() {
        use streamdeck_proto::abr::AbrController;
        use streamdeck_proto::packet::{decode_bitrate_cap_ack, encode_set_bitrate_cap_with_id};
        let mut abr = AbrController::new(12_000, 2_000, 24_000, 60);
        for (cap, req_id, expected) in [(25_000, 17, 24_000), (500, 18, 2_000)] {
            let request = encode_set_bitrate_cap_with_id(7, cap, req_id);
            let (_, sid, body) = parse_header(&request).unwrap();
            let (applied, target, ack) = apply_bitrate_cap(&mut abr, body, sid, 2_000, 24_000, Instant::now()).unwrap();
            assert_eq!(applied, expected);
            assert!(target <= expected);
            assert!(abr.wire_kbps() <= expected);
            let (kind, ack_sid, body) = parse_header(&ack).unwrap();
            assert_eq!((kind, ack_sid), (PacketType::BitrateCapAck, sid));
            assert_eq!(decode_bitrate_cap_ack(body).unwrap(), (req_id, expected, 2_000, 24_000));
        }
    }

    #[test]
    fn welcome_precedes_video_while_audio_initializes() {
        use streamdeck_proto::packet::{
            VIDEO_FLAG_KEYFRAME, VideoCodec, VideoShardHeader, WelcomePayload, encode_video_shard, encode_welcome,
        };

        let host = UdpSocket::bind("127.0.0.1:0").unwrap();
        let deck = UdpSocket::bind("127.0.0.1:0").unwrap();
        deck.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let peer = deck.local_addr().unwrap();
        let welcome = encode_welcome(&WelcomePayload {
            session_id: 7,
            width: 1280,
            height: 800,
            fps: 60,
            codec: VideoCodec::H264,
            initial_bitrate_kbps: 12_000,
            nonce: [0; 16],
            auth_tag: [0; 16],
        });
        let mut audio = None;
        let mut pending = None;
        let mut last_try = Instant::now();
        let (video_received_tx, video_received_rx) = std::sync::mpsc::channel();
        let (audio_started_tx, audio_started_rx) = std::sync::mpsc::channel();
        assert!(matches!(heal_in_background(
            "ds-audio-init", &mut audio, &mut pending, &mut last_try, Duration::ZERO,
            |_: &()| false, || move || {
                audio_started_tx.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(300));
                video_received_rx.recv_timeout(Duration::from_secs(2))?;
                Ok(())
            },
        ), HealStep::Started));

        audio_started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        // The sender may have a keyframe ready as soon as it starts.
        start_after_welcome(&host, peer, &welcome, || {
            let shard = VideoShardHeader {
                frame_id: 1,
                packet_seq: 1,
                send_time_us: 0,
                frame_len: 1,
                shard_idx: 0,
                data_shards: 1,
                parity_shards: 0,
                flags: VIDEO_FLAG_KEYFRAME,
            };
            host.send_to(&encode_video_shard(7, &shard, &[1]), peer)
        }).unwrap();
        let mut buf = [0; 256];
        for expected in [PacketType::Welcome, PacketType::VideoShard] {
            let n = deck.recv(&mut buf).unwrap();
            let (kind, sid, _) = parse_header(&buf[..n]).unwrap();
            assert_eq!((kind, sid), (expected, 7));
        }
        let pending = pending.unwrap();
        assert!(matches!(pending.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)));
        video_received_tx.send(()).unwrap();
        pending.recv_timeout(Duration::from_secs(2)).unwrap().unwrap();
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
    fn stale_route_frames_do_not_fill_the_new_flight_window() {
        use super::{AbrController, AtomicU64, Mutex, Ordering, record_frame_sent};

        let abr = Mutex::new(AbrController::new(12_000, 2_000, 24_000, 60));
        let route_gen = AtomicU64::new(0);
        {
            let mut abr = abr.lock().unwrap();
            route_gen.fetch_add(1, Ordering::AcqRel);
            abr.on_route_change_for(true);
        }
        for seq in 1..=4 {
            record_frame_sent(&abr, &route_gen, 0, seq, 1_000_000);
        }
        assert!(abr.lock().unwrap().may_encode(Instant::now()));
        for seq in 5..=8 {
            record_frame_sent(&abr, &route_gen, 1, seq, 1_000_000);
        }
        assert!(!abr.lock().unwrap().may_encode(Instant::now()));
    }

    #[test]
    fn nack_coalesces_each_shard_until_its_cooldown_expires() {
        let mut cache = ShardRetransmitCache::new(4);
        cache.insert_batch(1, vec![(0, Arc::new(vec![10])), (1, Arc::new(vec![11]))]);
        let now = Instant::now();
        let cooldown = Duration::from_millis(20);
        assert!(cache.take_for_resend(1, 0, now, cooldown).is_some());
        assert!(cache.take_for_resend(1, 0, now, cooldown).is_none());
        assert!(cache.take_for_resend(1, 1, now, cooldown).is_some());
        assert!(cache.take_for_resend(1, 0, now + cooldown - Duration::from_millis(1), cooldown).is_none());
        assert!(cache.take_for_resend(1, 0, now + cooldown, cooldown).is_some());
    }

    #[test]
    fn audio_datagrams_respect_lan_and_remote_payload_budgets() {
        use super::{audio_udp_payload_budget, encode_session_audio_frame_bounded};
        use streamdeck_proto::packet::HEADER_LEN;

        let lan = audio_udp_payload_budget(false);
        let remote = audio_udp_payload_budget(true);
        assert_eq!((lan, remote), (1232, 1072));
        let opus = vec![0; 560];
        let encode = |budget| encode_session_audio_frame_bounded(1, 2, 3, &opus, 1, Some(&opus), budget);
        assert_eq!(encode(lan).unwrap().len(), HEADER_LEN + 10 + 2 * opus.len());
        assert_eq!(encode(remote).unwrap().len(), HEADER_LEN + 8 + opus.len());
        for budget in [lan, remote] {
            let mut primary = vec![0; budget - HEADER_LEN - 8];
            assert_eq!(
                encode_session_audio_frame_bounded(1, 2, 3, &primary, 1, Some(&opus), budget).unwrap().len(),
                budget
            );
            primary.push(0);
            assert!(encode_session_audio_frame_bounded(1, 2, 3, &primary, 1, None, budget).is_err());
        }
    }

    #[test]
    fn pre_held_presses_expire_and_first_snapshot_switches_to_held_watchdog() {
        use super::PRE_HELD_RELEASE_AFTER;

        let now = Instant::now();
        let key = InputEvent::Key { linux_keycode: 30, pressed: true };
        let mouse = InputEvent::Mouse { dx: 0, dy: 0, wheel_y: 0, buttons: 1, at: None };
        for press in [key, mouse] {
            let mut freshness = NativeInputFreshness::new(now);
            freshness.record(press, now);
            let refresh = now + Duration::from_secs(1);
            freshness.record(InputEvent::Gamepad(GamepadState::default()), refresh);
            assert_eq!(freshness.poll(now + PRE_HELD_RELEASE_AFTER), (false, false));
            assert_eq!(freshness.poll(refresh + PRE_HELD_RELEASE_AFTER), (false, true));
            assert_eq!(freshness.poll(refresh + 2 * PRE_HELD_RELEASE_AFTER), (false, false));
        }

        let mut freshness = NativeInputFreshness::new(now);
        freshness.record(key, now);
        let mut held = HeldInput::default();
        held.set_key(30, true);
        for tick in 1..=30 {
            let at = now + Duration::from_millis(tick * 100);
            freshness.record(InputEvent::Held(held), at);
            assert_eq!(freshness.poll(at), (false, false));
        }
        assert_eq!(freshness.poll(now + Duration::from_millis(3700)), (false, true));
    }

    #[test]
    fn browser_capture_prefers_resolved_output_to_unavailable_pin() {
        use super::web_monitor_for;

        assert_eq!(web_monitor_for(Some("missing"), Some("DP-2")).as_deref(), Some("DP-2"));
        assert_eq!(web_monitor_for(None, Some("Virtual-StreamDeck")).as_deref(), Some("Virtual-StreamDeck"));
        assert_eq!(web_monitor_for(Some("DP-2"), None).as_deref(), Some("DP-2"));
        assert_eq!(web_monitor_for(None, None), None);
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
            spawn_launcher(crate::steam::SteamLibrary::new(), Arc::clone(&host), Arc::default()).unwrap();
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
    fn input_guard_orders_snapshots_and_accepts_independent_relative_motion() {
        let mut guard = InputOrderGuard::default();
        let stick = |lx| InputEvent::Gamepad(GamepadState { lx, ..Default::default() });
        let held = InputEvent::Held(HeldInput::default());
        let mouse = |dx, buttons, at| InputEvent::Mouse { dx, dy: 0, wheel_y: 0, buttons, at };
        assert_eq!(guard.filter(stick(100), 10), Some(stick(100)));
        assert_eq!(guard.filter(held, 11), Some(held));
        assert_eq!(guard.filter(stick(200), 13), Some(stick(200)));
        assert_eq!(guard.filter(held, 12), Some(held));
        assert_eq!(guard.filter(stick(50), 9), None);
        assert_eq!(guard.filter(held, 8), None);
        assert_eq!(guard.filter(stick(0), 14), Some(stick(0)));
        assert_eq!(guard.filter(stick(0), 14), None);

        assert_eq!(guard.filter(mouse(0, 0, Some((1, 2))), 22), Some(mouse(0, 0, Some((1, 2)))));
        assert_eq!(guard.filter(mouse(10, 1, Some((3, 4))), 21), Some(mouse(10, 0, None)));
        assert_eq!(guard.filter(mouse(0, 1, Some((3, 4))), 20), None);
        assert_eq!(guard.filter(mouse(0, 1, None), 23), Some(mouse(0, 1, None)));
        let old_held = HeldInput::default();
        let mut corrected = old_held;
        corrected.mouse_buttons = 1;
        assert_eq!(guard.filter(InputEvent::Held(old_held), 19), Some(InputEvent::Held(corrected)));

        assert_eq!(guard.filter(held, 25), Some(held));
        assert_eq!(guard.filter(mouse(0, 1, None), 24), None);
        assert_eq!(guard.filter(mouse(10, 1, None), 24), Some(mouse(10, 0, None)));
    }

    #[test]
    fn input_guard_orders_per_key_and_merges_newer_edges_into_held() {
        let mut guard = InputOrderGuard::default();
        let key = |linux_keycode, pressed| InputEvent::Key { linux_keycode, pressed };
        assert_eq!(guard.filter(key(30, false), 22), Some(key(30, false)));
        assert_eq!(guard.filter(key(30, true), 21), None);
        assert_eq!(guard.filter(key(31, true), 21), Some(key(31, true)));

        let mut held = HeldInput::default();
        held.set_key(30, true);
        held.set_key(32, true);
        let mut corrected = held;
        corrected.set_key(30, false);
        corrected.set_key(31, true);
        assert_eq!(guard.filter(InputEvent::Held(held), 20), Some(InputEvent::Held(corrected)));
        assert_eq!(guard.filter(key(32, false), 19), None);
        assert_eq!(guard.filter(key(32, false), 23), Some(key(32, false)));
        assert_eq!(guard.filter(InputEvent::Held(held), 24), Some(InputEvent::Held(held)));
    }

    #[test]
    fn native_held_snapshots_keep_keys_held_without_refreshing_gamepad() {
        let start = Instant::now();
        let mut freshness = NativeInputFreshness::new(start);
        freshness.record(InputEvent::Gamepad(GamepadState { lx: 100, ..Default::default() }), start);
        let mut held = HeldInput::default();
        held.set_key(30, true);
        for ms in (0..=700).step_by(100) {
            let now = start + Duration::from_millis(ms);
            freshness.record(InputEvent::Held(held), now);
            assert_eq!(freshness.poll(now), (ms == 700, false));
        }
        assert_eq!(freshness.poll(start + Duration::from_millis(1399)), (false, false));
        assert_eq!(freshness.poll(start + Duration::from_millis(1400)), (false, true));
    }

    #[test]
    fn control_commands_change_and_save_settings_but_not_a_failed_start() {
        use control::ControlCommand::{Status, Virtual, Web};
        use control::Switch::{Off, Toggle};
        use display::Status::Ready;
        let dir = std::env::temp_dir().join(format!("streamdeck-handle-control-{}", std::process::id()));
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
        let dir = std::env::temp_dir().join(format!("streamdeck-handle-virtual-{}", std::process::id()));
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

    fn deck_session(device_id: Option<&str>) -> DeckSessionInfo {
        DeckSessionInfo {
            device_id: device_id.map(str::to_owned),
            device_name: "Deck".into(),
            client_version: None,
            peer: "[::ffff:192.168.5.20]:40000".into(),
            width: 1280,
            height: 800,
            fps: 90,
            codec: "HEVC Main10".into(),
            started_at_unix: 1,
            bitrate_kbps: 24_000,
            rtt_ms: 3.5,
            loss_pct: 0.1,
            capture_mode: "desktop".into(),
            app_name: None,
            window_attached: false,
            audio_isolated: false,
        }
    }

    fn facts(deck: Option<DeckSessionInfo>) -> RuntimeFacts {
        RuntimeFacts {
            udp_port: 47989,
            uptime_secs: 42,
            endpoints: vec!["192.168.5.13:47989".into()],
            monitors: vec!["DP-2".into()],
            active_monitor: Some("DP-2".into()),
            fallback: display::Status::Ready,
            deck_session: deck,
        }
    }

    /// A host's settings, devices and paired browsers in a directory of their own.
    struct Fixture {
        dir: std::path::PathBuf,
        config: config::HostConfig,
        web: Option<crate::web::WebServer>,
        stopping: Option<std::thread::JoinHandle<()>>,
        devices: devices::DeviceStore,
        clients: crate::web::Clients,
        identity: devices::HostIdentity,
        lan: crate::pairing::LanPairing,
        run: RunSettings,
        updater: crate::updater::HostUpdater,
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("streamdeck-json-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let config = config::HostConfig::load_from(dir.join("host.conf"));
            let run = RunSettings {
                max_bitrate: config.max_bitrate_kbps,
                min_bitrate: config.min_bitrate_kbps,
                web_port: config.web_port,
                audio: true,
                input: true,
                monitor: None,
                pins: CliPins::default(),
            };
            Self {
                identity: devices::HostIdentity::load_or_create_at(&dir.join("host-id")).unwrap(),
                lan: crate::pairing::LanPairing::new(Instant::now()),
                devices: devices::DeviceStore::load_from(dir.join("devices.json")),
                clients: crate::web::Clients::new(dir.join("web-clients")),
                updater: crate::updater::HostUpdater::test_at(&dir, None),
                dir,
                config,
                web: None,
                stopping: None,
                run,
            }
        }

        fn ask(&mut self, json: &str, facts: &RuntimeFacts) -> (serde_json::Value, JsonEffects) {
            let request: control::JsonControlReq = serde_json::from_str(json).unwrap();
            let mut never = |_: u16| -> anyhow::Result<crate::web::WebServer> { panic!("nothing asked for a browser server") };
            let (answer, effects) = handle_json_control(
                request,
                &mut JsonContext {
                    config: &mut self.config,
                    web_server: &mut self.web,
                    web_stopping: &mut self.stopping,
                    devices: &mut self.devices,
                    web_clients: &self.clients,
                    identity: &self.identity,
                    native_pairing: &mut self.lan.native,
                    run: &self.run,
                    facts,
                    updater: &self.updater,
                },
                &mut never,
            );
            assert!(!answer.contains('\n'), "one line: {answer}");
            (serde_json::from_str(&answer).unwrap(), effects)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn json_get_state_reports_the_host_without_secrets() {
        let mut f = Fixture::new("state");
        let (_, key) = f.devices.add_device("Deck", devices::DeviceKind::SteamDeck, None).unwrap();
        let id = f.devices.list_devices()[0].id.clone();
        let mut deck = deck_session(Some(&id));
        deck.client_version = Some("0.1.0".into());
        let (state, effects) = f.ask(r#"{"op":"get_state"}"#, &facts(Some(deck)));
        assert_eq!(effects, JsonEffects::default());
        assert_eq!(state["ok"], true);
        let data = &state["data"];
        assert_eq!(data["host_id"], f.identity.host_id.as_str());
        assert_eq!(data["host_name"], serde_json::Value::Null);
        assert_eq!(data["effective_host_name"], crate::steam::read_hostname().as_str());
        assert_eq!(data["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(data["runtime"]["update"]["current_version"], env!("CARGO_PKG_VERSION"));
        assert_eq!((data["uptime_secs"].as_u64(), data["udp_port"].as_u64()), (Some(42), Some(47989)));
        assert_eq!(data["config"]["web_port"], 47990);
        let runtime = &data["runtime"];
        assert_eq!(runtime["web_running"], false);
        assert_eq!(runtime["web_port"], serde_json::Value::Null);
        assert_eq!(runtime["monitors"], serde_json::json!(["DP-2"]));
        assert_eq!(runtime["virtual_fallback_active"], false);
        assert_eq!(runtime["deck_session"]["device_id"], id.as_str());
        assert_eq!(runtime["deck_session"]["device_name"], "Deck");
        assert_eq!(runtime["deck_session"]["client_version"], "0.1.0");
        assert_eq!(runtime["deck_session"]["capture_mode"], "desktop");
        assert!(runtime["deck_session"].get("app_name").is_none());
        assert_eq!(runtime["deck_session"]["window_attached"], false);
        assert_eq!(runtime["deck_session"]["audio_isolated"], false);
        assert_eq!(runtime["web_session"], serde_json::Value::Null);
        assert_eq!(runtime["pending_pairings"], serde_json::json!([]));
        let text = state.to_string();
        assert!(!text.contains(&key) && !text.contains("\"key\""), "{text}");
    }

    #[test]
    fn json_update_config_applies_whole_patches_and_refuses_bad_ones_untouched() {
        let mut f = Fixture::new("update");
        let file = f.dir.join("host.conf");
        let (answer, effects) = f.ask(
            r#"{"op":"update_config","patch":{"host_name":"Den PC","monitor":"HDMI-A-1","max_bitrate_kbps":80000,"min_bitrate_kbps":4000,"virtual_display":false,"web_port":48000,"auto_update":true}}"#,
            &facts(None),
        );
        assert_eq!(answer["ok"], true, "{answer}");
        assert!(effects.config_changed && !effects.kick_deck);
        assert_eq!(answer["data"]["restart_required_fields"], serde_json::json!([]));
        assert_eq!(answer["data"]["state"]["effective_host_name"], "Den PC");
        assert_eq!(answer["data"]["state"]["config"]["auto_update"], true);
        assert_eq!(f.config.monitor.as_deref(), Some("HDMI-A-1"));
        let saved = std::fs::read_to_string(&file).unwrap();
        assert_eq!(config::HostConfig::load_from(file.clone()), f.config, "saved as applied: {saved}");
        // The run follows the new limits, the port and the monitor; the command line would win.
        let mut run = f.run.clone();
        run.follow(&f.config);
        assert_eq!((run.max_bitrate, run.min_bitrate, run.web_port, run.monitor.as_deref()), (80_000, 4_000, 48000, Some("HDMI-A-1")));
        let mut pinned = RunSettings { pins: CliPins { max_bitrate: true, monitor: true, ..CliPins::default() }, ..f.run.clone() };
        pinned.follow(&f.config);
        assert_eq!((pinned.max_bitrate, pinned.monitor), (120_000, None));

        for bad in [
            r#"{"op":"update_config","patch":{"host_name":"ok","web_port":80}}"#,
            r#"{"op":"update_config","patch":{"min_bitrate_kbps":50000,"max_bitrate_kbps":40000}}"#,
            r#"{"op":"update_config","patch":{"codec":"vp9"}}"#,
            r#"{"op":"update_config","patch":{"monitor":"DP 1; reboot"}}"#,
        ] {
            let before = (f.config.clone(), std::fs::read_to_string(&file).unwrap());
            let (answer, effects) = f.ask(bad, &facts(None));
            assert_eq!(answer["ok"], false, "{bad}");
            assert!(answer["error"].as_str().is_some_and(|e| !e.is_empty()));
            assert!(!effects.config_changed);
            assert_eq!((f.config.clone(), std::fs::read_to_string(&file).unwrap()), before, "nothing changed: {bad}");
        }

        // Sound and input start with the host; changing them says so.
        let (answer, _) = f.ask(r#"{"op":"update_config","patch":{"audio_enabled":false}}"#, &facts(None));
        assert_eq!(answer["data"]["restart_required_fields"], serde_json::json!(["audio_enabled"]));
        f.run.pins.input = true;
        let (answer, _) = f.ask(r#"{"op":"update_config","patch":{"input_enabled":false}}"#, &facts(None));
        assert_eq!(answer["data"]["cli_overridden_fields"], serde_json::json!(["input_enabled"]));
        // Input is the command line's for this run; sound still waits for the restart asked for above.
        assert_eq!(answer["data"]["restart_required_fields"], serde_json::json!(["audio_enabled"]));
        let (answer, _) = f.ask(r#"{"op":"update_config","patch":{"audio_enabled":true}}"#, &facts(None));
        assert_eq!(answer["data"]["restart_required_fields"], serde_json::json!([]), "back to what runs");
    }

    #[test]
    fn json_update_config_that_cannot_start_the_browser_server_changes_nothing() {
        let mut f = Fixture::new("update-web");
        f.config.web_enabled = false;
        f.config.save().unwrap();
        let file = f.dir.join("host.conf");
        let before = std::fs::read_to_string(&file).unwrap();
        let request: control::JsonControlReq =
            serde_json::from_str(r#"{"op":"update_config","patch":{"web_enabled":true,"web_port":48001}}"#).unwrap();
        let mut ports = Vec::new();
        let mut fails = |port: u16| -> anyhow::Result<crate::web::WebServer> {
            ports.push(port);
            anyhow::bail!("TCP port {port} for the browser stream is taken")
        };
        let facts = facts(None);
        let (answer, effects) = handle_json_control(
            request,
            &mut JsonContext {
                config: &mut f.config,
                web_server: &mut f.web,
                web_stopping: &mut f.stopping,
                devices: &mut f.devices,
                web_clients: &f.clients,
                identity: &f.identity,
                native_pairing: &mut f.lan.native,
                run: &f.run,
                facts: &facts,
                updater: &f.updater,
            },
            &mut fails,
        );
        assert_eq!(ports, [48001], "started on the new port");
        assert!(answer.contains("the browser server did not start: TCP port 48001"), "{answer}");
        assert!(!effects.config_changed);
        assert!(!f.config.web_enabled && f.config.web_port == 47990);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), before, "the file is put back");
    }

    #[test]
    fn json_device_requests_list_rename_and_remove_both_kinds() {
        let mut f = Fixture::new("devices");
        let (deck, deck_key) = f.devices.add_device("Deck", devices::DeviceKind::SteamDeck, None).unwrap();
        let (laptop, _) = f.devices.add_device("Laptop", devices::DeviceKind::Desktop, None).unwrap();
        let token = f.clients.add("TV").unwrap();
        let tv = f.clients.list_clients()[0].clone();
        let playing = facts(Some(deck_session(Some(&deck.id))));

        let (list, _) = f.ask(r#"{"op":"list_devices"}"#, &playing);
        let native = list["data"]["native"].as_array().unwrap();
        assert_eq!(native.len(), 2);
        assert_eq!((native[0]["id"].as_str(), native[0]["connected"].as_bool()), (Some(deck.id.as_str()), Some(true)));
        assert_eq!(native[1]["connected"], false);
        assert_eq!(native[0]["kind"], "steam_deck");
        assert_eq!(list["data"]["browser"][0]["id"], tv.id.as_str());
        assert_eq!(list["data"]["browser"][0]["connected"], false);
        let text = list.to_string();
        assert!(!text.contains(&deck_key) && !text.contains(&token) && !text.contains("\"key\""), "{text}");

        let rename = |kind: &str, id: &str, name: &str| {
            format!(r#"{{"op":"rename_device","kind":"{kind}","id":"{id}","name":"{name}"}}"#)
        };
        let (answer, _) = f.ask(&rename("native", &laptop.id, "Work laptop"), &playing);
        assert_eq!(answer["data"]["renamed"], true);
        assert_eq!(f.devices.get(&laptop.id).unwrap().name, "Work laptop");
        let (answer, _) = f.ask(&rename("native", "0000000000000000", "Nobody"), &playing);
        assert_eq!(answer["data"]["renamed"], false);
        let (answer, _) = f.ask(&rename("native", &laptop.id, ""), &playing);
        assert_eq!(answer["ok"], false);
        assert_eq!(f.devices.get(&laptop.id).unwrap().name, "Work laptop", "a bad name changes nothing");
        // Browsers, with the browser server off: straight in the file.
        let (answer, _) = f.ask(&rename("browser", &tv.id, "Bedroom TV"), &playing);
        assert_eq!(answer["data"]["renamed"], true);
        assert_eq!(f.clients.identify(&token).unwrap().1, "Bedroom TV");

        // Removing a device that is not streaming ends nothing.
        let (answer, effects) = f.ask(&format!(r#"{{"op":"remove_device","kind":"native","id":"{}"}}"#, laptop.id), &playing);
        assert_eq!((answer["data"]["removed"].as_bool(), answer["data"]["disconnected"].as_bool()), (Some(true), Some(false)));
        assert!(!effects.kick_deck);
        let (answer, _) = f.ask(&format!(r#"{{"op":"remove_device","kind":"browser","id":"{}"}}"#, tv.hash), &playing);
        assert_eq!(answer["data"]["removed"], true);
        assert!(f.clients.identify(&token).is_none(), "its token no longer works");
        let (answer, _) = f.ask(&format!(r#"{{"op":"remove_device","kind":"browser","id":"{}"}}"#, tv.hash), &playing);
        assert_eq!(answer["data"]["removed"], false);
    }

    #[test]
    fn json_removing_the_streaming_device_ends_its_session_and_revokes_its_key() {
        let mut f = Fixture::new("kick");
        let (deck, deck_key) = f.devices.add_device("Deck", devices::DeviceKind::SteamDeck, None).unwrap();
        let playing = facts(Some(deck_session(Some(&deck.id))));
        let (answer, effects) = f.ask(&format!(r#"{{"op":"remove_device","kind":"native","id":"{}"}}"#, deck.id), &playing);
        assert_eq!((answer["data"]["removed"].as_bool(), answer["data"]["disconnected"].as_bool()), (Some(true), Some(true)));
        assert!(effects.kick_deck, "the main loop ends the session now");
        let nonce = [9u8; 16];
        let tag = streamdeck_proto::crypto::handshake_tag(&deck_key, "HELLO", &nonce, b"");
        assert!(authenticate_tag(&f.devices, "legacy", "HELLO", &nonce, b"", &tag).is_none(), "its next Hello fails");
        assert!(devices::DeviceStore::load_from(f.dir.join("devices.json")).list_devices().is_empty());

        // A client on the shared PSK has no device to remove.
        let legacy = facts(Some(deck_session(None)));
        let (_, effects) = f.ask(r#"{"op":"remove_device","kind":"native","id":"ffffffffffffffff"}"#, &legacy);
        assert!(!effects.kick_deck);
    }

    #[test]
    fn json_disconnect_and_cancel_pairing() {
        let mut f = Fixture::new("disconnect");
        let (answer, effects) = f.ask(r#"{"op":"disconnect_session","target":"deck"}"#, &facts(None));
        assert_eq!((answer["data"]["deck"].as_bool(), effects.kick_deck), (Some(false), false), "nothing to end");
        let playing = facts(Some(deck_session(None)));
        let (answer, effects) = f.ask(r#"{"op":"disconnect_session","target":"all"}"#, &playing);
        assert_eq!((answer["data"]["deck"].as_bool(), answer["data"]["browser"].as_bool()), (Some(true), Some(false)));
        assert!(effects.kick_deck);
        let (_, effects) = f.ask(r#"{"op":"disconnect_session","target":"browser"}"#, &playing);
        assert!(!effects.kick_deck, "only the browser was asked for");

        let (answer, _) = f.ask(r#"{"op":"cancel_pairing","kind":"native","peer_ip":"192.168.5.30"}"#, &playing);
        assert_eq!(answer["data"]["cancelled"], false);
        let (answer, _) = f.ask(r#"{"op":"cancel_pairing","kind":"browser","peer_ip":"192.168.5.30"}"#, &playing);
        assert_eq!(answer["data"]["cancelled"], false, "no browser server");
        let (answer, _) = f.ask(r#"{"op":"cancel_pairing","kind":"browser","peer_ip":"not-an-ip"}"#, &playing);
        assert_eq!(answer["ok"], false);
    }

    #[test]
    fn each_device_signs_with_its_own_key_and_the_psk_still_works() {
        use streamdeck_proto::crypto::{handshake_tag, verify_handshake_tag};
        let mut store = devices::DeviceStore::default();
        let (deck, deck_key) = store.add_device("Deck", devices::DeviceKind::SteamDeck, None).unwrap();
        let (_, laptop_key) = store.add_device("Laptop", devices::DeviceKind::Desktop, None).unwrap();
        let psk = "0123456789abcdef01234567";
        let nonce = [3u8; 16];

        // Hello: the Welcome is signed with the key that signed the Hello.
        let hello = handshake_tag(&deck_key, "HELLO", &nonce, b"");
        let auth = authenticate_tag(&store, psk, "HELLO", &nonce, b"", &hello).unwrap();
        assert_eq!(auth.device_id.as_deref(), Some(deck.id.as_str()));
        let welcome = handshake_tag(&auth.key, "WELCOME", &[4; 16], b"extra");
        assert!(verify_handshake_tag(&deck_key, "WELCOME", &[4; 16], b"extra", &welcome));
        assert!(!verify_handshake_tag(psk, "WELCOME", &[4; 16], b"extra", &welcome));
        assert!(!verify_handshake_tag(&laptop_key, "WELCOME", &[4; 16], b"extra", &welcome));
        // The shared PSK, as every Deck paired before used it.
        let legacy = authenticate_tag(&store, psk, "HELLO", &nonce, b"", &handshake_tag(psk, "HELLO", &nonce, b"")).unwrap();
        assert_eq!((legacy.device_id, legacy.key.as_str()), (None, psk));
        assert!(authenticate_tag(&store, psk, "HELLO", &nonce, b"", &handshake_tag("other", "HELLO", &nonce, b"")).is_none());
        // A tag from another domain does not pass.
        assert!(authenticate_tag(&store, psk, "LAUNCH", &nonce, b"", &hello).is_none());

        // Settings: the request and its reply under the device's key.
        use streamdeck_proto::packet::{
            SettingsAction, SettingsReply, SettingsRequest, decode_settings_reply, encode_settings_reply,
            encode_settings_req, parse_header,
        };
        let req = SettingsRequest { action: SettingsAction::Web(true), challenge: [1; 16], nonce: [2; 16] };
        let packet = encode_settings_req(&laptop_key, &req);
        let (_, _, body) = parse_header(&packet).unwrap();
        let (got, auth) = authenticate_settings(&store, psk, body).unwrap();
        assert_eq!((got, auth.device_name.as_str()), (req, "Laptop"));
        let reply = SettingsReply {
            nonce: req.nonce,
            web: true,
            virtual_display: true,
            failed: false,
            stale: false,
            challenge: [5; 16],
            reason: String::new(),
        };
        let reply_packet = encode_settings_reply(&auth.key, &reply);
        let (_, _, reply_body) = parse_header(&reply_packet).unwrap();
        assert!(decode_settings_reply(&laptop_key, reply_body).is_ok());
        assert!(decode_settings_reply(psk, reply_body).is_err());
        let forged = encode_settings_req("someone else", &req);
        let (_, _, forged_body) = parse_header(&forged).unwrap();
        let why = authenticate_settings(&store, psk, forged_body).unwrap_err().to_string();
        assert!(why.contains("bad tag"), "{why}");
        assert!(authenticate_settings(&store, psk, &forged_body[1..]).is_err(), "a cut request");
    }

    #[test]
    fn launch_takes_priority_even_when_the_cover_queue_is_full() {
        let (wake, _rx) = std::sync::mpsc::sync_channel(1);
        let launcher = super::Launcher { state: Arc::default(), wake };
        let peer = "127.0.0.1:40000".parse().unwrap();
        for _ in 0..super::LAUNCHER_QUEUE {
            queue_launcher_job(&launcher, LauncherJob::CoverArt { peer, app_id: 1, want_chunk: 0 }, peer);
        }
        queue_launcher_job(
            &launcher,
            LauncherJob::Launch { peer, app_id: 42, nonce: [0; 16], reply_key: "key".into() },
            peer,
        );
        let mut state = launcher.state.lock().unwrap();
        assert_eq!(state.jobs.len(), super::LAUNCHER_QUEUE);
        assert!(matches!(state.next(), Some(LauncherJob::Launch { app_id: 42, .. })));
    }

    #[test]
    fn desktop_launch_acks_are_immediate_and_signed_with_the_requesting_devices_key() {
        use streamdeck_proto::crypto::verify_handshake_tag;
        use streamdeck_proto::packet::decode_launch_app_ack;
        let host = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let deck = UdpSocket::bind("127.0.0.1:0").unwrap();
        deck.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let name = Arc::new(std::sync::Mutex::new(Some("Den PC".to_string())));
        let (launcher, thread) =
            spawn_launcher(crate::steam::SteamLibrary::new(), Arc::clone(&host), Arc::clone(&name)).unwrap();
        let peer = deck.local_addr().unwrap();
        let key = "ab".repeat(32);
        // App 0 is the desktop: nothing is started.
        let nonce = [6u8; 16];
        // No worker exists for this state, and its queue is already full.
        let mut state = super::LauncherState::default();
        state.jobs.resize_with(super::LAUNCHER_QUEUE, || LauncherJob::CoverArt { peer, app_id: 7, want_chunk: 0 });
        state.pending_app = Some(super::PendingAppLaunch {
            peer_ip: peer.ip(),
            at: Instant::now(),
            info: crate::steam::AppLaunchInfo {
                app_id: 7,
                name: "Game".into(),
                is_non_steam: false,
                install_dir: None,
                exe_hint: None,
            },
        });
        let state = std::sync::Mutex::new(state);
        super::acknowledge_desktop(&host, &state, peer, &nonce, &key);
        assert!(state.lock().unwrap().pending_app.is_none());
        let mut buf = [0u8; 2048];
        let n = deck.recv(&mut buf).expect("the ack arrives");
        let (ptype, _, body) = parse_header(&buf[..n]).unwrap();
        assert!(matches!(ptype, PacketType::LaunchAppAck));
        let (app_id, ok, ack_nonce, ack_tag, _) = decode_launch_app_ack(body).unwrap();
        assert_eq!((app_id, ok, ack_nonce), (0, true, nonce));
        assert!(verify_handshake_tag(&key, "LAUNCH_ACK", &nonce, &0u32.to_le_bytes(), &ack_tag));
        assert!(!verify_handshake_tag("psk", "LAUNCH_ACK", &nonce, &0u32.to_le_bytes(), &ack_tag));

        // The catalog carries the name set for the host.
        queue_launcher_job(&launcher, LauncherJob::AppList { peer, nonce }, peer);
        let mut catalog = Vec::new();
        loop {
            let n = deck.recv(&mut buf).expect("the catalog arrives");
            let (_, _, body) = parse_header(&buf[..n]).unwrap();
            let (_, idx, total, chunk) = decode_app_list_chunk(body).unwrap();
            assert_eq!(usize::from(idx), catalog.len() / super::LAUNCHER_CHUNK_SIZE, "in order on loopback");
            catalog.extend_from_slice(chunk);
            if idx + 1 == total {
                break;
            }
        }
        let list = streamdeck_proto::packet::LauncherAppList::decode(&catalog).unwrap();
        assert_eq!(list.host_name, "Den PC");
        drop(launcher);
        thread.join().unwrap();
    }

    #[test]
    fn the_command_line_wins_over_host_conf_only_where_given() {
        use clap::{CommandFactory, FromArgMatches};
        let parse = |argv: &[&str]| {
            let matches = super::Args::command().try_get_matches_from(argv).unwrap();
            let args = super::Args::from_arg_matches(&matches).unwrap();
            (CliPins::from_matches(&matches), args)
        };
        let mut conf = config::HostConfig::default();
        conf.max_bitrate_kbps = 80_000;
        conf.min_bitrate_kbps = 4_000;
        conf.web_port = 48000;
        conf.monitor = Some("HDMI-A-1".into());
        conf.audio_enabled = false;

        let (pins, args) = parse(&["streamdeck-host"]);
        assert_eq!(pins, CliPins::default(), "defaults are not the command line");
        let run = RunSettings::with_config(&args, pins, &conf);
        assert_eq!((run.max_bitrate, run.min_bitrate, run.web_port), (80_000, 4_000, 48000));
        assert_eq!((run.monitor.as_deref(), run.audio, run.input), (Some("HDMI-A-1"), false, true));

        let (pins, args) = parse(&[
            "streamdeck-host",
            "--max-bitrate",
            "50000",
            "--web-port",
            "49000",
            "--monitor",
            "DP-2",
            "--no-input",
        ]);
        assert!(pins.max_bitrate && pins.web_port && pins.monitor && pins.input && !pins.min_bitrate && !pins.audio);
        let run = RunSettings::with_config(&args, pins, &conf);
        assert_eq!((run.max_bitrate, run.min_bitrate, run.web_port), (50_000, 4_000, 49000));
        assert_eq!((run.monitor.as_deref(), run.audio, run.input), (Some("DP-2"), false, false));

        // A floor from host.conf over a ceiling from the command line: the ceiling holds.
        let (pins, args) = parse(&["streamdeck-host", "--max-bitrate", "3000"]);
        let run = RunSettings::with_config(&args, pins, &conf);
        assert_eq!((run.max_bitrate, run.min_bitrate), (3_000, 3_000));
    }

    #[test]
    fn json_lists_and_cancels_native_pairing_codes() {
        use streamdeck_proto::packet::{PairDeviceKind, PairInit};
        use streamdeck_proto::pairing::PairKeypair;
        let mut f = Fixture::new("native-pending");
        let init = PairInit {
            client_nonce: [1; 16],
            client_pubkey: PairKeypair::generate().unwrap().public_bytes(),
            device_kind: PairDeviceKind::SteamDeck,
            device_name: "Living room Deck".into(),
        };
        let peer: std::net::IpAddr = "::ffff:192.168.5.30".parse().unwrap();
        let code = f.lan.native.init(peer, &init, f.identity.host_id_bytes(), Instant::now()).unwrap().code;
        let (state, _) = f.ask(r#"{"op":"get_state"}"#, &facts(None));
        let pending = state["data"]["runtime"]["pending_pairings"].as_array().unwrap().clone();
        assert_eq!(pending.len(), 1, "{state}");
        assert_eq!(pending[0]["kind"], "native");
        assert_eq!(pending[0]["peer_ip"], "192.168.5.30");
        assert_eq!(pending[0]["code"], code.as_str(), "the code is for the local control socket");
        assert_eq!(pending[0]["device_name"], "Living room Deck");
        assert_eq!(pending[0]["device_kind"], "steam_deck");
        assert!(pending[0]["expires_in_secs"].as_u64().is_some_and(|s| s > 0 && s <= 300));

        let (answer, _) = f.ask(r#"{"op":"cancel_pairing","kind":"browser","peer_ip":"192.168.5.30"}"#, &facts(None));
        assert_eq!(answer["data"]["cancelled"], false, "a browser cancel leaves native codes alone");
        let (answer, _) = f.ask(r#"{"op":"cancel_pairing","kind":"native","peer_ip":"192.168.5.30"}"#, &facts(None));
        assert_eq!(answer["data"]["cancelled"], true);
        let (answer, _) = f.ask(r#"{"op":"cancel_pairing","kind":"native","peer_ip":"192.168.5.30"}"#, &facts(None));
        assert_eq!(answer["data"]["cancelled"], false, "already gone");
        let (state, _) = f.ask(r#"{"op":"get_state"}"#, &facts(None));
        assert_eq!(state["data"]["runtime"]["pending_pairings"], serde_json::json!([]));
    }

    /// Takes one packet off `host` and answers it as the main loop does, with the fixture's settings and devices.
    fn lan_step(f: &mut Fixture, host: &UdpSocket) -> Option<crate::pairing::Notice> {
        let mut buf = [0u8; 2048];
        let deadline = Instant::now() + Duration::from_secs(5);
        let (n, peer) = loop {
            match host.recv_from(&mut buf) {
                Ok(got) => break got,
                Err(_) if Instant::now() < deadline => continue,
                Err(e) => panic!("no packet for the host: {e}"),
            }
        };
        let (ptype, _, body) = parse_header(&buf[..n]).unwrap();
        let endpoints = [SocketAddr::from(([192, 168, 5, 13], 47998))];
        let lan_host = crate::pairing::LanHost {
            discoverable: f.config.discoverable,
            identity: &f.identity,
            host_name: "Den PC",
            udp_port: 47998,
            web_port: f.config.web_port,
            web_enabled: false,
            streaming: false,
            endpoints: &endpoints,
        };
        let answer = f.lan.handle(ptype, body, peer, &lan_host, &mut f.devices, Instant::now());
        if let Some(reply) = answer.reply {
            host.send_to(&reply, peer).unwrap();
        }
        answer.notice
    }

    /// The body of the next packet the client gets, of type `want`; `None` when nothing comes.
    fn client_gets(client: &UdpSocket, want: PacketType) -> Option<Vec<u8>> {
        let mut buf = [0u8; 2048];
        let n = client.recv(&mut buf).ok()?;
        let (ptype, sid, body) = parse_header(&buf[..n]).unwrap();
        assert_eq!((ptype, sid), (want, 0));
        Some(body.to_vec())
    }

    #[test]
    fn a_device_discovers_pairs_authenticates_and_is_revoked_over_loopback() {
        use crate::pairing::Notice;
        use streamdeck_proto::crypto::handshake_tag;
        use streamdeck_proto::packet::*;
        use streamdeck_proto::pairing::{
            PairKeypair, PairTranscriptParams, decrypt_pair_bundle, derive_pair_keys,
        };
        let mut f = Fixture::new("lan-loopback");
        let host = bind_dual_stack_udp(0, true).unwrap();
        let host_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, host.local_addr().unwrap().port()));
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        client.set_read_timeout(Some(Duration::from_millis(300))).unwrap();

        // Discovery, then off and on again through the control socket: the setting applies to the next request.
        client.send_to(&encode_discover_req(&[5; 16]), host_addr).unwrap();
        assert!(lan_step(&mut f, &host).is_none());
        let reply = decode_discover_reply(&client_gets(&client, PacketType::DiscoverReply).unwrap()).unwrap();
        assert_eq!((reply.nonce, reply.host_id, reply.host_name.as_str()), ([5; 16], f.identity.host_id_bytes(), "Den PC"));
        assert_ne!(reply.flags & DISCOVER_FLAG_PAIRING_AVAILABLE, 0);
        let (answer, _) = f.ask(r#"{"op":"update_config","patch":{"discoverable":false}}"#, &facts(None));
        assert_eq!(answer["ok"], true, "{answer}");
        client.send_to(&encode_discover_req(&[6; 16]), host_addr).unwrap();
        lan_step(&mut f, &host);
        assert!(client_gets(&client, PacketType::DiscoverReply).is_none(), "not discoverable");
        f.ask(r#"{"op":"update_config","patch":{"discoverable":true}}"#, &facts(None));
        client.send_to(&encode_discover_req(&[7; 16]), host_addr).unwrap();
        lan_step(&mut f, &host);
        assert!(client_gets(&client, PacketType::DiscoverReply).is_some(), "discoverable again");

        // PairInit: the PC shows a code, the client gets the host's half of the exchange.
        let keypair = PairKeypair::generate().unwrap();
        let client_pubkey = keypair.public_bytes();
        let nonce = [9u8; 16];
        let init = PairInit {
            client_nonce: nonce,
            client_pubkey,
            device_kind: PairDeviceKind::SteamDeck,
            device_name: "Steam Deck".into(),
        };
        client.send_to(&encode_pair_init(&init), host_addr).unwrap();
        let Some(Notice::Code { code, device_name, ip }) = lan_step(&mut f, &host) else { panic!("no code shown") };
        assert_eq!((device_name.as_str(), ip), ("Steam Deck", std::net::IpAddr::from(Ipv4Addr::LOCALHOST)));
        let ch = decode_pair_challenge(&client_gets(&client, PacketType::PairChallenge).unwrap()).unwrap();
        assert_eq!((ch.status, ch.client_nonce, ch.host_id), (PairChallengeStatus::Ok, nonce, f.identity.host_id_bytes()));
        let (state, _) = f.ask(r#"{"op":"get_state"}"#, &facts(None));
        assert_eq!(state["data"]["runtime"]["pending_pairings"][0]["kind"], "native");

        let transcript = PairTranscriptParams {
            client_nonce: nonce,
            host_id: ch.host_id,
            client_pubkey,
            host_pubkey: ch.host_pubkey,
            salt: ch.salt,
        }
        .transcript_hash();
        let secret = keypair.agree(&ch.host_pubkey).unwrap();

        // A wrong code costs a try and pairs nothing.
        let wrong = if code == "000000" { "000001" } else { "000000" };
        let bad_keys = derive_pair_keys(&secret, wrong, &transcript).unwrap();
        let confirm = PairConfirm { client_nonce: nonce, client_proof: bad_keys.client_proof(&transcript) };
        client.send_to(&encode_pair_confirm(&confirm), host_addr).unwrap();
        assert!(lan_step(&mut f, &host).is_none());
        let res = decode_pair_result(&client_gets(&client, PacketType::PairResult).unwrap()).unwrap();
        assert_eq!((res.status, res.tries_left, res.encrypted_bundle.len()), (PairResultStatus::WrongCode, 4, 0));
        assert!(f.devices.list_devices().is_empty());

        // The right code pairs, and the bundle opens only with the client's keys.
        let keys = derive_pair_keys(&secret, &code, &transcript).unwrap();
        let confirm = PairConfirm { client_nonce: nonce, client_proof: keys.client_proof(&transcript) };
        client.send_to(&encode_pair_confirm(&confirm), host_addr).unwrap();
        assert!(matches!(lan_step(&mut f, &host), Some(Notice::Paired { .. })));
        let res = decode_pair_result(&client_gets(&client, PacketType::PairResult).unwrap()).unwrap();
        assert_eq!(res.status, PairResultStatus::Paired);
        assert!(decrypt_pair_bundle(&bad_keys, &transcript, &res.encrypted_bundle).is_err());
        let bundle = decrypt_pair_bundle(&keys, &transcript, &res.encrypted_bundle).unwrap();
        assert_eq!((bundle.host_id.as_str(), bundle.host_name.as_str()), (f.identity.host_id.as_str(), "Den PC"));
        assert_eq!(bundle.endpoints, [SocketAddr::from(([192, 168, 5, 13], 47998))]);
        let stored = f.devices.get(&bundle.device_id).unwrap();
        assert_eq!((stored.name.as_str(), stored.kind), ("Steam Deck", devices::DeviceKind::SteamDeck));
        let client_addr = client.local_addr().unwrap();
        assert_eq!(stored.last_addr, Some(SocketAddr::from((Ipv4Addr::LOCALHOST.to_ipv6_mapped(), client_addr.port())).to_string()));
        let (state, _) = f.ask(r#"{"op":"get_state"}"#, &facts(None));
        assert_eq!(state["data"]["runtime"]["pending_pairings"], serde_json::json!([]), "the code is used up");

        // A Hello signed with the new key authenticates as that device, over the same socket.
        let hello = |n: u8| HelloPayload {
            width: 1280,
            height: 800,
            fps: 90,
            preferred_codec: VideoCodec::Hevc10,
            max_bitrate_kbps: 50_000,
            nonce: [n; 16],
            auth_tag: handshake_tag(&bundle.device_key, "HELLO", &[n; 16], b""),
        };
        let authenticate = |f: &Fixture, n: u8| {
            client.send_to(&encode_hello(&hello(n)), host_addr).unwrap();
            let mut buf = [0u8; 256];
            let deadline = Instant::now() + Duration::from_secs(5);
            let len = loop {
                match host.recv_from(&mut buf) {
                    Ok((len, _)) => break len,
                    Err(_) if Instant::now() < deadline => continue,
                    Err(e) => panic!("no Hello: {e}"),
                }
            };
            let (ptype, _, body) = parse_header(&buf[..len]).unwrap();
            assert_eq!(ptype, PacketType::Hello);
            let h = decode_hello(body).unwrap();
            authenticate_tag(&f.devices, "legacy-psk", "HELLO", &h.nonce, b"", &h.auth_tag)
        };
        let auth = authenticate(&f, 1).expect("the new key authenticates");
        assert_eq!((auth.device_id.as_deref(), auth.device_name.as_str()), (Some(bundle.device_id.as_str()), "Steam Deck"));

        // Removed from the control socket: the key stops working at once.
        let (answer, _) =
            f.ask(&format!(r#"{{"op":"remove_device","kind":"native","id":"{}"}}"#, bundle.device_id), &facts(None));
        assert_eq!(answer["data"]["removed"], true, "{answer}");
        assert!(authenticate(&f, 2).is_none(), "a revoked key is refused");
        let text = std::fs::read_to_string(f.dir.join("devices.json")).unwrap();
        assert!(!text.contains(&bundle.device_key));
    }

    #[test]
    fn ping_limiter_and_public_endpoint_scoping() {
        let now = Instant::now();
        let mut limiter = crate::PingRateLimiter::new(now);
        let peer: std::net::IpAddr = "203.0.113.10".parse().unwrap();
        let allowed = (0..12).filter(|_| limiter.allow(peer, now)).count();
        assert_eq!(allowed, crate::PingRateLimiter::PEER_RATE as usize);
        assert!(limiter.allow(peer, now + Duration::from_millis(200)));

        let endpoints = crate::network::HostEndpoints::none();
        let snap = [SocketAddr::from(([192, 168, 5, 13], 47998))];
        assert!(crate::ping0_endpoints("203.0.113.10".parse().unwrap(), &endpoints, &snap).is_empty());
        assert_eq!(crate::ping0_endpoints("192.168.5.20".parse().unwrap(), &endpoints, &snap), &snap);
        assert_eq!(crate::ping0_endpoints("100.84.178.10".parse().unwrap(), &endpoints, &snap), &snap);
    }

    #[test]
    fn ctrl_tag_verification_is_strict_for_capable_clients_and_compat_for_legacy() {
        use streamdeck_proto::crypto::session_control_tag;
        let cn = [1u8; 16];
        let sn = [2u8; 16];
        let payload = 42u32.to_le_bytes();
        let valid = session_control_tag("key", "KEYFRAME", 9, &cn, &sn, &payload);
        let bad = [0xAAu8; 16];
        assert!(crate::verify_ctrl_tag("key", 9, &cn, &sn, true, "KEYFRAME", &payload, Some(valid)));
        assert!(!crate::verify_ctrl_tag("key", 9, &cn, &sn, true, "KEYFRAME", &payload, Some(bad)));
        assert!(!crate::verify_ctrl_tag("key", 9, &cn, &sn, true, "KEYFRAME", &payload, None));
        assert!(crate::verify_ctrl_tag("key", 9, &cn, &sn, false, "KEYFRAME", &payload, None));
        assert!(!crate::verify_ctrl_tag("key", 9, &cn, &sn, false, "KEYFRAME", &payload, Some(bad)));
    }

    #[test]
    fn pending_app_launch_matches_canonical_ip_and_respects_ttl() {
        use crate::{PENDING_APP_TTL, PendingAppLaunch, clear_pending_app_for_peer, take_pending_app_for_peer};
        let now = Instant::now();
        let make = |ip: &str, at: Instant| {
            Some(PendingAppLaunch {
                peer_ip: ip.parse::<std::net::IpAddr>().unwrap().to_canonical(),
                info: crate::steam::AppLaunchInfo {
                    app_id: 730,
                    name: "CS2".into(),
                    is_non_steam: false,
                    install_dir: None,
                    exe_hint: None,
                },
                at,
            })
        };

        let mut p = make("192.168.4.36", now);
        assert!(take_pending_app_for_peer(&mut p, "192.168.4.99".parse().unwrap(), now).is_none());
        assert!(p.is_some(), "other peer must not consume pending launch");

        let info = take_pending_app_for_peer(&mut p, "::ffff:192.168.4.36".parse().unwrap(), now);
        assert_eq!(info.map(|i| i.app_id), Some(730));
        assert!(p.is_none());

        let mut expired = make("192.168.4.36", now);
        assert!(
            take_pending_app_for_peer(
                &mut expired,
                "192.168.4.36".parse().unwrap(),
                now + PENDING_APP_TTL + Duration::from_secs(1)
            )
            .is_none()
        );
        assert!(expired.is_none());

        let mut cleared = make("192.168.4.36", now);
        clear_pending_app_for_peer(&mut cleared, "::ffff:192.168.4.36".parse().unwrap());
        assert!(cleared.is_none());
    }
}
