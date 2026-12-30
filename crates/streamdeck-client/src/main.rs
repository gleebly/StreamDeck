mod audio;
mod audio_buffer;
mod decoder;
mod font;
mod gl_video;
mod hosts;
pub mod hud;
mod instance;
mod launcher;
mod net;
mod pair_ui;
mod pacing;
mod pointer;
mod recovery;
mod settings;
pub mod theme;
mod ui;
mod updater;

use anyhow::{Context, Result};
use clap::{Parser, ValueEnum};
use streamdeck_proto::packet::{LauncherApp, LauncherAppList, VideoCodec, buttons};
use hosts::{HostStore, SavedHost};
use launcher::{LauncherExit, LauncherOutcome, StreamProfile};
use pair_ui::HostPickOutcome;
use sdl2::controller::Button;
use sdl2::event::{Event, WindowEvent};
use sdl2::keyboard::{Mod, Scancode};
use sdl2::pixels::Color;
use std::net::SocketAddr;
use updater::{ClientUpdateState, HostUpdateCtx};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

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
#[command(name = "streamdeck-client", about = "Ultra-low-latency Steam Deck OLED streaming client & game launcher")]
struct Args {
    /// Host endpoint(s) to race (LAN IP + IPv6 + Tailscale IP for automatic Home/Remote switching). Give it with
    /// --psk, or leave both out to pick (or pair) a PC on screen
    #[arg(short = 'H', long = "host")]
    hosts: Vec<String>,

    /// Default UDP port if omitted in --host
    #[arg(short, long, default_value_t = net::default_port())]
    port: u16,

    /// Pre-shared pairing key from streamdeck-host (~/.config/streamdeck/psk); goes with --host
    #[arg(long)]
    psk: Option<String>,

    /// Largest stream width. 1080p scaled down on the Deck beats a panel-sized stream at every bitrate
    #[arg(long, default_value_t = 1920)]
    width: u16,

    /// Largest stream height; the host keeps its monitor's aspect ratio inside this
    #[arg(long, default_value_t = 1080)]
    height: u16,

    /// Requested refresh rate (Steam Deck OLED native = 90)
    #[arg(long, default_value_t = 90)]
    fps: u16,

    /// Preferred hardware codec (HEVC10 10-bit eliminates OLED banding; falls back automatically to HEVC)
    #[arg(short, long, value_enum, default_value_t = CodecArg::Hevc10)]
    codec: CodecArg,

    /// Maximum target bitrate in kbps (default 65000 unless remembered in client.conf)
    #[arg(long)]
    max_bitrate: Option<u32>,

    /// Launch fullscreen (recommended for Steam Deck Gaming Mode)
    #[arg(long)]
    fullscreen: bool,

    /// Skip the Steam Game Launcher and jump straight into Desktop stream
    #[arg(long)]
    direct: bool,

    /// Hide the live telemetry HUD on startup (toggle anytime with F3 or LB+RB+View)
    #[arg(long)]
    no_hud: bool,

    /// Disable audio playback
    #[arg(long)]
    no_audio: bool,

    /// Run headless for N seconds, decoding real VA-API video frames & printing latency/FPS/brightness stats
    #[arg(long)]
    headless_bench: Option<u64>,

    /// With --headless-bench: write the delivered elementary stream here, plus a `.csv` with one line
    /// per frame (frame_id, keyframe, bytes, host send time, client receive time)
    #[arg(long, hide = true)]
    bench_dump: Option<std::path::PathBuf>,

    /// Fetch and print the host's Desktop + installed Steam games (sorted by Last Played) and exit
    #[arg(long)]
    list_apps: bool,
}

/// What the player asked for on a waiting splash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SplashChoice {
    Wait,
    Quit,
    SwitchHost,
    Update,
    Retry,
}

/// Follows the buttons across the polls of one splash: Y on its press, View on its release and only when pressed
/// on its own (it is part of the quit chord).
struct SplashKeys {
    y_armed: bool,
    x_armed: bool,
    view: launcher::CleanTap,
}

impl SplashKeys {
    /// Buttons already held when the splash appears count only once let go.
    fn new(app: &ui::SdlApp) -> Self {
        let held = ui::read_merged_controllers(&app.controllers).map_or(0, |g| g.buttons);
        Self { y_armed: held & buttons::Y == 0, x_armed: held & buttons::X == 0, view: launcher::CleanTap::default() }
    }

    /// Checks for Quit (window close, Esc, the quit chord) and, when `can_switch`, for Switch or Pair PC (Y, View,
    /// Tab, P).
    fn poll(&mut self, app: &mut ui::SdlApp, can_switch: bool, can_update: bool) -> SplashChoice {
        let mut choice = SplashChoice::Wait;
        let events: Vec<Event> = app.event_pump.poll_iter().collect();
        for ev in events {
            match ev {
                Event::Quit { .. } => return SplashChoice::Quit,
                Event::ControllerDeviceAdded { .. } | Event::ControllerDeviceRemoved { .. } => {
                    app.handle_controller_hotplug(&ev);
                }
                Event::KeyDown { scancode: Some(Scancode::Escape), .. } => return SplashChoice::Quit,
                Event::KeyDown { scancode: Some(Scancode::U), repeat: false, .. } if can_update => {
                    choice = SplashChoice::Update;
                }
                Event::KeyDown { scancode: Some(Scancode::R | Scancode::F5), repeat: false, .. } if can_update => {
                    choice = SplashChoice::Retry;
                }
                Event::KeyDown { scancode: Some(Scancode::Tab | Scancode::P | Scancode::Y), repeat: false, .. }
                    if can_switch =>
                {
                    choice = SplashChoice::SwitchHost;
                }
                _ => {}
            }
        }
        if let Some(gp) = ui::read_merged_controllers(&app.controllers) {
            let quit_chord = buttons::LB | buttons::RB | buttons::START | buttons::BACK;
            if (gp.buttons & quit_chord) == quit_chord {
                return SplashChoice::Quit;
            }
            let view_tapped = self.view.update(gp.buttons, buttons::BACK, quit_chord & !buttons::BACK);
            let y_down = gp.buttons & buttons::Y != 0;
            let y_pressed = y_down && self.y_armed;
            self.y_armed = !y_down;
            let x_down = gp.buttons & buttons::X != 0;
            if can_update && x_down && self.x_armed {
                choice = SplashChoice::Update;
            }
            self.x_armed = !x_down;
            if can_switch && (view_tapped || y_pressed) {
                choice = SplashChoice::SwitchHost;
            }
        }
        choice
    }
}

/// Shows a waiting splash for about 1.2 s, or until the player quits or asks for the PC picker.
fn wait_on_splash(app: &mut ui::SdlApp, can_switch: bool) -> SplashChoice {
    let mut keys = SplashKeys::new(app);
    for _ in 0..12 {
        match keys.poll(app, can_switch, false) {
            SplashChoice::Wait => std::thread::sleep(Duration::from_millis(100)),
            other => return other,
        }
    }
    SplashChoice::Wait
}

/// Keeps the mismatch screen responsive while checking, downloading or waiting for a restart.
fn wait_on_build_mismatch(
    app: &mut ui::SdlApp, host: Option<HostUpdateCtx>, protocol: u8, can_switch: bool,
) -> Result<SplashChoice> {
    let mut keys = SplashKeys::new(app);
    let mut last_state = None;
    let mut redraw_at = Instant::now();
    loop {
        let state = app.updater.state();
        let can_update = matches!(state, ClientUpdateState::Available { .. }
            | ClientUpdateState::ReadyToRestart { .. } | ClientUpdateState::Error(_) | ClientUpdateState::UpToDate { .. });
        if last_state.as_ref() != Some(&state) || redraw_at.elapsed() >= Duration::from_millis(500) {
            let detail = match &state {
                ClientUpdateState::Available { version, source, .. } => format!("v{version} available from {} · U / X to update", source.label()),
                ClientUpdateState::Downloading { version, .. } => format!("Downloading v{version}…"),
                ClientUpdateState::ReadyToRestart { version, .. } => format!("v{version} installed · U / X to restart"),
                ClientUpdateState::Error(_) => "Update check or download failed · U / X to retry".into(),
                ClientUpdateState::UpToDate { .. } => "No compatible update found · U / X to check again".into(),
                _ => "Checking for a compatible client update…".into(),
            };
            let mut cue = if can_switch { "Esc to quit · Y / View to switch PC" } else { "Esc to quit" }.to_owned();
            if can_update {
                cue.push_str(" · R to reconnect");
            }
            app.show_status_splash_with_cue("Your PC runs another StreamDeck build", &detail, &cue, theme::ACCENT_AMBER);
            last_state = Some(state.clone());
            redraw_at = Instant::now();
        }
        match keys.poll(app, can_switch, can_update) {
            SplashChoice::Update => match state {
                ClientUpdateState::ReadyToRestart { .. } => {
                    updater::reexec_self()?;
                    return Ok(SplashChoice::Quit);
                }
                ClientUpdateState::Available { .. } => app.updater.start_download(),
                _ => {
                    app.updater.check_for_protocol(host.clone(), app.settings.auto_update.unwrap_or(false), Some(protocol));
                }
            },
            SplashChoice::Wait => {}
            choice => return Ok(choice),
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

enum SplashWork<T> {
    Done(T),
    Cancelled,
    Quit,
}

fn run_cancellable_splash<T: Send + 'static>(
    sdl_app: &mut ui::SdlApp,
    title: &str,
    detail: &str,
    accent: Color,
    allow_cancel: bool,
    next_req_id: &mut u64,
    work: impl FnOnce(Arc<AtomicBool>) -> T + Send + 'static,
) -> SplashWork<T> {
    let req_id = *next_req_id;
    *next_req_id += 1;
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_worker = Arc::clone(&cancel);
    let (tx, rx) = mpsc::channel::<(u64, T)>();
    std::thread::spawn(move || {
        let result = work(cancel_worker);
        let _ = tx.send((req_id, result));
    });

    let mut redraw = true;
    let mut events = Vec::new();
    loop {
        if redraw {
            sdl_app.show_status_splash(title, detail, accent);
            redraw = false;
        }
        events.extend(sdl_app.event_pump.poll_iter());
        for ev in events.drain(..) {
            match ev {
                Event::Quit { .. } => {
                    cancel.store(true, Ordering::Relaxed);
                    return SplashWork::Quit;
                }
                Event::KeyDown { scancode: Some(Scancode::Q), keymod, repeat: false, .. }
                    if keymod.intersects(Mod::LCTRLMOD | Mod::RCTRLMOD)
                        && keymod.intersects(Mod::LSHIFTMOD | Mod::RSHIFTMOD) =>
                {
                    cancel.store(true, Ordering::Relaxed);
                    return SplashWork::Quit;
                }
                Event::KeyDown { scancode: Some(Scancode::Escape), repeat: false, .. }
                | Event::ControllerButtonDown { button: Button::B, .. } if allow_cancel => {
                    cancel.store(true, Ordering::Relaxed);
                    return SplashWork::Cancelled;
                }
                Event::ControllerDeviceAdded { .. } | Event::ControllerDeviceRemoved { .. } => {
                    sdl_app.handle_controller_hotplug(&ev);
                }
                Event::Window { win_event: WindowEvent::Exposed | WindowEvent::SizeChanged(..), .. } => {
                    redraw = true;
                }
                _ => {}
            }
        }
        match rx.try_recv() {
            Ok((id, result)) if id == req_id => return SplashWork::Done(result),
            Err(mpsc::TryRecvError::Disconnected) => {
                log::error!("Splash worker exited without a result");
                return SplashWork::Cancelled;
            }
            _ => {}
        }
        std::thread::sleep(Duration::from_millis(16));
    }
}

/// Who to stream from: the endpoints and key given on the command line, or a PC paired on this device.
struct Target {
    candidates: Vec<SocketAddr>,
    /// The PSK, or this device's key on a paired PC. Never logged.
    psk: String,
    /// The paired PC, when not streaming from the command line's.
    host: Option<SavedHost>,
}

impl Target {
    fn update_context(&self, peer: SocketAddr) -> Option<HostUpdateCtx> {
        let host = self.host.as_ref()?;
        Some(HostUpdateCtx { peer, psk: self.psk.clone(), device_id: host.device_id.clone() })
    }


    fn saved(host: SavedHost) -> Self {
        Self { candidates: host.endpoint_addrs(), psk: host.device_key.clone(), host: Some(host) }
    }
}

/// The paired PC's own profile on top of the command line's, with a codec this device decodes. The bitrate cap belongs
/// to this device, not to the PC: it is the one last set here.
fn profile_for(host: &SavedHost, base: StreamProfile, max_bitrate_kbps: u32) -> StreamProfile {
    let mut profile = host.apply_profile(StreamProfile { max_bitrate_kbps, ..base });
    profile.codec = decoder::pick_supported_codec(profile.codec);
    profile
}

/// Whether `--host` and `--psk` make a command-line target: both, or neither (`None`: pick a paired PC).
fn cli_target(args: &Args) -> Result<Option<Target>> {
    match (args.hosts.is_empty(), &args.psk) {
        (false, Some(psk)) => {
            let candidates = net::resolve_endpoints(&args.hosts, args.port);
            if candidates.is_empty() {
                anyhow::bail!("Could not resolve any host endpoints from {:?}", args.hosts);
            }
            Ok(Some(Target { candidates, psk: psk.clone(), host: None }))
        }
        (true, None) => Ok(None),
        (false, None) => anyhow::bail!("--host needs --psk too (or leave both out to pick a paired PC on screen)"),
        (true, Some(_)) => anyhow::bail!("--psk needs --host too (or leave both out to pick a paired PC on screen)"),
    }
}

struct StreamDump {
    start: Instant,
    es: std::io::BufWriter<std::fs::File>,
    csv: std::io::BufWriter<std::fs::File>,
}

impl StreamDump {
    fn create(path: &std::path::Path) -> Result<Self> {
        use std::io::BufWriter;
        Ok(Self {
            start: Instant::now(),
            es: BufWriter::new(std::fs::File::create(path)?),
            csv: BufWriter::new(std::fs::File::create(path.with_extension("csv"))?),
        })
    }

    fn frame(&mut self, bytes: &[u8], m: &net::FrameMeta) {
        use std::io::Write;
        let _ = self.es.write_all(bytes);
        let _ = writeln!(
            self.csv,
            "{},{},{},{},{}",
            m.frame_id,
            u8::from(m.is_keyframe),
            bytes.len(),
            m.send_time_us,
            self.start.elapsed().as_micros()
        );
    }
}

/// `q` in 0..=1 of an already sorted slice.
fn percentile(sorted: &[f64], q: f64) -> f64 {
    let idx = ((sorted.len().saturating_sub(1)) as f64 * q).round() as usize;
    sorted.get(idx).copied().unwrap_or(0.0)
}

struct Session {
    route: (SocketAddr, Duration),
    welcome: streamdeck_proto::packet::WelcomePayload,
    client_nonce: [u8; 16],
    stats: Arc<Mutex<net::TelemetryStats>>,
    mailbox: Arc<decoder::FrameMailbox>,
    video_dec: Arc<decoder::VideoDecoder>,
}

#[derive(Debug)]
enum OpenSessionError {
    Decoder(anyhow::Error),
    Handshake(anyhow::Error),
}

impl std::fmt::Display for OpenSessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Decoder(e) | Self::Handshake(e) => std::fmt::Display::fmt(e, f),
        }
    }
}

impl std::error::Error for OpenSessionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Decoder(e) | Self::Handshake(e) => Some(e.as_ref()),
        }
    }
}

/// Builds the decoder first (it takes ~200 ms), then shakes hands: the host starts streaming the moment it
/// answers, and anything not read right away looks like a congested link to the rate controller.
fn open_session(
    socket: &std::net::UdpSocket,
    ranked: &[(SocketAddr, Duration)],
    failures: &net::HandshakeFailures,
    psk: &str,
    profile: &StreamProfile,
    output: decoder::FrameOutput,
    cancel: &AtomicBool,
) -> std::result::Result<Session, OpenSessionError> {
    let stats = Arc::new(Mutex::new(net::TelemetryStats {
        connected: true,
        ..Default::default()
    }));
    let mailbox = decoder::FrameMailbox::new();
    let start_decoder_with_fallback = |codec| {
        match decoder::VideoDecoder::start(codec, output, Arc::clone(&mailbox), Arc::clone(&stats)) {
            Ok(dec) => Ok(dec),
            Err(err) if output != decoder::FrameOutput::Nv12 => {
                log::warn!(
                    "Video decoder failed with {output:?} output ({err:#}); retrying with {:?}",
                    decoder::FrameOutput::Nv12
                );
                decoder::VideoDecoder::start(
                    codec,
                    decoder::FrameOutput::Nv12,
                    Arc::clone(&mailbox),
                    Arc::clone(&stats),
                )
                .map_err(OpenSessionError::Decoder)
            }
            Err(err) => Err(OpenSessionError::Decoder(err)),
        }
    };
    let mut video_dec = start_decoder_with_fallback(profile.codec)?;
    let ((peer, probe_rtt), hs) = net::handshake_ranked_cancellable(
        socket,
        ranked,
        failures,
        psk,
        profile.width,
        profile.height,
        profile.fps,
        profile.codec,
        profile.max_bitrate_kbps,
        cancel,
    )
    .map_err(OpenSessionError::Handshake)?;
    let welcome = hs.welcome;
    if video_dec.codec() != welcome.codec {
        drop(video_dec);
        video_dec = start_decoder_with_fallback(welcome.codec)?;
    }
    if cancel.load(Ordering::Relaxed) {
        let _ = socket.send_to(
            &streamdeck_proto::packet::encode_disconnect_auth(
                welcome.session_id,
                psk,
                &hs.client_nonce,
                &welcome.nonce,
            ),
            peer,
        );
        return Err(OpenSessionError::Handshake(anyhow::anyhow!("Session opening cancelled")));
    }
    video_dec.expect_size(welcome.width as u32, welcome.height as u32);
    {
        let mut stats = stats.lock().unwrap();
        stats.codec = welcome.codec.name().to_string();
        stats.endpoint = peer.to_string();
        stats.path_label = net::classify_path(peer).to_string();
    }
    Ok(Session {
        route: (peer, probe_rtt),
        welcome,
        client_nonce: hs.client_nonce,
        stats,
        mailbox,
        video_dec: Arc::new(video_dec),
    })
}

fn run_headless_benchmark(
    args: &Args,
    psk: &str,
    candidates: &[SocketAddr],
    negotiated_codec: VideoCodec,
    secs: u64,
) -> Result<()> {
    let socket = Arc::new(net::create_dual_stack_client_socket()?);
    let cancel = AtomicBool::new(false);
    let (ranked, advertised) = net::race_endpoints_ranked_cancellable(&socket, candidates, &cancel)?;

    let secs = secs.max(1);
    let fps = args.fps.max(1);
    let profile = StreamProfile {
        width: args.width,
        height: args.height,
        fps,
        codec: negotiated_codec,
        max_bitrate_kbps: args.max_bitrate.unwrap_or(65_000),
    };
    let Session {
        route: (peer, probe_rtt),
        welcome,
        client_nonce,
        stats,
        mailbox,
        video_dec,
    } = open_session(
        &socket, &ranked, &net::HandshakeFailures::default(), psk, &profile, decoder::FrameOutput::TenBit, &cancel,
    )?;
    log::info!(
        "Connected over {peer} [{}] (probe RTT {:.2} ms)",
        net::classify_path(peer),
        probe_rtt.as_secs_f64() * 1000.0,
    );
    let (audio_tx, audio_rx) = mpsc::sync_channel::<(Instant, audio_buffer::AudioPacket)>(64);
    let (rumble_tx, _rumble_rx) = mpsc::sync_channel::<(u16, u16, u16)>(16);
    let stop_flag = Arc::new(AtomicBool::new(false));
    let peer_shared = net::shared_peer(peer);

    let dump = args.bench_dump.as_deref().map(StreamDump::create).transpose()?.map(Mutex::new);
    let vdec_cb = Arc::clone(&video_dec);
    let rx_handle = net::run_recv_loop_auth(
        Arc::clone(&socket),
        Arc::clone(&peer_shared),
        candidates.iter().copied().chain(advertised).collect(),
        welcome.session_id,
        psk.to_string(),
        client_nonce,
        welcome.nonce,
        welcome.codec,
        move |bytes, meta| {
            if let Some(d) = &dump {
                d.lock().unwrap().frame(&bytes, &meta);
            }
            vdec_cb.push_encoded(bytes, meta)
        },
        move |seq, sent_us, cur, prev| {
            let packet = audio_buffer::AudioPacket { seq, sent_us, cur: cur.to_vec(), prev: prev.map(<[u8]>::to_vec) };
            let _ = audio_tx.try_send((Instant::now(), packet));
        },
        move |low, high, dur| {
            let _ = rumble_tx.try_send((low, high, dur));
        },
        Arc::clone(&stats),
        Arc::clone(&stop_flag),
    );

    let input_sender = net::InputSender::new(
        Arc::clone(&socket),
        Arc::clone(&peer_shared),
        welcome.session_id,
        psk,
        &client_nonce,
        &welcome.nonce,
        Arc::clone(&stats),
    );

    let start = Instant::now();
    let epoch_us = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .saturating_sub(start.elapsed())
        .as_micros();
    let end = start + Duration::from_secs(secs);
    let emit_samples = std::env::var_os("STREAMDECK_BENCH_TIMING").is_some();
    let mut arrival_samples = Vec::new();
    let mut playout_samples = Vec::new();
    let mut playout = pacing::Playout::new(start, welcome.fps);
    // Track the UI's two-frame queue using timing metadata, without retaining decoder surfaces.
    let mut held_frames = std::collections::VecDeque::<(Instant, Option<i64>)>::with_capacity(3);
    let mut decoded_frames = 0u64;
    let mut first_frame_ms = None;
    let mut max_y = 0u8;
    let mut min_y = 255u8;
    let mut last_dims = (0u32, 0u32);
    let mut last_frame_at: Option<Instant> = None;
    let mut gaps_ms: Vec<f64> = Vec::new();
    // (local - host clock) per decoded frame; unwrap u32 host send_time_us so 71.5min wraps never corrupt stats.
    let mut delays_ms: Vec<f64> = Vec::new();
    let mut unwrapped_send: Option<(u32, i64)> = None;
    let mut last_resync: Option<Instant> = None;
    while Instant::now() < end {
        while audio_rx.try_recv().is_ok() {}
        // As the app does: frames after one the decoder dropped are broken until the next keyframe.
        if mailbox.needs_keyframe() && last_resync.is_none_or(|t| t.elapsed() >= ui::DECODER_RESYNC_GAP) {
            input_sender.send_keyframe_req();
            last_resync = Some(Instant::now());
        }
        let now = Instant::now();
        let wait = held_frames.front().map_or(Duration::from_millis(25), |(due, _)| {
            due.saturating_duration_since(now)
        }).min(end.saturating_duration_since(now));
        if let Some(f) = mailbox.take_timeout(wait) {
            if first_frame_ms.is_none() {
                first_frame_ms = Some(start.elapsed().as_secs_f64() * 1000.0);
                log::info!(
                    "First decoded hardware frame ({}x{}) arrived in {:.1} ms!",
                    f.width,
                    f.height,
                    first_frame_ms.unwrap()
                );
            }
            last_dims = (f.width, f.height);
            let now = Instant::now();
            if let Some(prev) = last_frame_at.replace(now) {
                gaps_ms.push((now - prev).as_secs_f64() * 1000.0);
            }
            let (due, host_us) = if let Some(m) = f.meta {
                let host_us = match unwrapped_send {
                    Some((raw, acc)) => {
                        let next = acc + i64::from(m.send_time_us.wrapping_sub(raw) as i32);
                        unwrapped_send = Some((m.send_time_us, next));
                        next
                    }
                    None => {
                        unwrapped_send = Some((m.send_time_us, 0));
                        0
                    }
                };
                delays_ms.push(((now - start).as_micros() as i64 - host_us) as f64 / 1000.0);
                (playout.due(m.send_time_us, now), Some(host_us))
            } else {
                (now, None)
            };
            if emit_samples {
                arrival_samples.push((now, host_us));
            }
            held_frames.push_back((due, host_us));
            if held_frames.len() > 2 {
                held_frames.pop_front();
            }
            f.with_planes(|p| {
                // Little-endian P010 keeps its top 8 bits in the odd bytes.
                let (skip, step) = if p.ten_bit { (1, 98) } else { (0, 97) };
                for &b in p.y.iter().skip(skip).step_by(step) {
                    min_y = min_y.min(b);
                    max_y = max_y.max(b);
                }
            });
            decoded_frames += 1;
        }
        let now = Instant::now();
        let mut newest_due = None;
        while held_frames.front().is_some_and(|(due, _)| *due <= now) {
            newest_due = held_frames.pop_front();
        }
        if let Some((_, host_us)) = newest_due.filter(|_| now < end) {
            playout_samples.push((now, host_us));
        }
    }
    input_sender.send_disconnect();
    stop_flag.store(true, Ordering::Relaxed);
    let _ = rx_handle.join();
    let st = stats.lock().unwrap().clone();
    let avg_fps = (decoded_frames as f64) / (secs.max(1) as f64);
    println!(
        "BENCH_SUMMARY codec={} dims={}x{} path={} decoded_frames={} avg_fps={:.1} net_mbps={:.2} rtt_ms={:.2} dec_ms={:.2} jitter_ms={:.2} loss_pct={:.2} fec_recovered={} nacks={} dropped={} luma={}..{}",
        st.codec,
        last_dims.0,
        last_dims.1,
        st.path_label,
        decoded_frames,
        avg_fps,
        st.bitrate_mbps,
        st.rtt_ms,
        st.decode_ms,
        st.jitter_ms,
        st.loss_pct,
        st.fec_recovered_total,
        st.nack_sent_total,
        st.frames_dropped,
        min_y,
        max_y
    );
    gaps_ms.sort_by(f64::total_cmp);
    delays_ms.sort_by(f64::total_cmp);
    let best = delays_ms.first().copied().unwrap_or(0.0);
    let frozen: f64 = gaps_ms
        .iter()
        .filter(|g| **g > 50.0)
        .map(|g| g - 1000.0 / fps as f64)
        .sum();
    println!(
        "BENCH_FEEL added_delay_ms p50={:.1} p95={:.1} p99={:.1} | frame_gap_ms p95={:.1} p99={:.1} max={:.0} | freezes>50ms={} >100ms={} frozen_pct={:.2}",
        percentile(&delays_ms, 0.50) - best,
        percentile(&delays_ms, 0.95) - best,
        percentile(&delays_ms, 0.99) - best,
        percentile(&gaps_ms, 0.95),
        percentile(&gaps_ms, 0.99),
        gaps_ms.last().copied().unwrap_or(0.0),
        gaps_ms.iter().filter(|g| **g > 50.0).count(),
        gaps_ms.iter().filter(|g| **g > 100.0).count(),
        (frozen / (secs as f64 * 10.0)).max(0.0)
    );
    let mut playout_delays: Vec<_> = playout_samples.iter().filter_map(|&(at, host_us)| {
        host_us.map(|sent| ((at - start).as_micros() as i64 - sent) as f64 / 1000.0 - best)
    }).collect();
    playout_delays.sort_by(f64::total_cmp);
    let mut playout_gaps: Vec<_> = playout_samples.windows(2).map(|pair| {
        (pair[1].0 - pair[0].0).as_secs_f64() * 1000.0
    }).collect();
    playout_gaps.sort_by(f64::total_cmp);
    println!(
        "BENCH_PLAYOUT presented_frames={} added_delay_p50_ms={:.1} added_delay_p95_ms={:.1} added_delay_p99_ms={:.1} frame_gap_p95_ms={:.1} frame_gap_p99_ms={:.1} freezes_over_50ms={}",
        playout_samples.len(),
        percentile(&playout_delays, 0.50),
        percentile(&playout_delays, 0.95),
        percentile(&playout_delays, 0.99),
        percentile(&playout_gaps, 0.95),
        percentile(&playout_gaps, 0.99),
        playout_gaps.iter().filter(|&&gap| gap > 50.0).count(),
    );
    if emit_samples {
        println!("BENCH_TIMING epoch_us={epoch_us} duration_us={} fps={fps}", (end - start).as_micros());
        for (kind, samples) in [("arrival", arrival_samples), ("playout", playout_samples)] {
            for (at, host_us) in samples {
                let sent = host_us.map_or_else(|| "-".to_owned(), |us| us.to_string());
                println!("BENCH_SAMPLE {kind} {} {sent}", (at - start).as_micros());
            }
        }
    }
    if decoded_frames == 0 {
        anyhow::bail!("Benchmark decoded 0 frames!");
    }
    Ok(())
}

enum AppMode {
    Launcher,
    Stream(ActiveStreamTarget),
}

enum ActiveStreamTarget {
    Desktop,
    Game { app_id: u32, app_name: String, launch_nonce: [u8; 16] },
}

#[derive(Debug, PartialEq, Eq)]
enum LaunchDecision {
    Open,
    BackToLauncher(Option<String>),
    Quit,
}

impl ActiveStreamTarget {
    fn selected(app_id: u32, app_name: String) -> Self {
        if app_id == 0 {
            Self::Desktop
        } else {
            Self::Game { app_id, app_name, launch_nonce: rand::random() }
        }
    }

    /// A reconnect is another attempt at the same launch, even on a different route.
    fn confirm_game(
        &self,
        launch: impl FnOnce(&str, u32, [u8; 16]) -> SplashWork<Result<String, net::LaunchError>>,
    ) -> LaunchDecision {
        let Self::Game { app_id, app_name, launch_nonce } = self else {
            return LaunchDecision::Open;
        };
        match launch(app_name, *app_id, *launch_nonce) {
            SplashWork::Done(Ok(ack)) => {
                log::info!("Host launch ack: {ack}");
                LaunchDecision::Open
            }
            SplashWork::Quit => LaunchDecision::Quit,
            SplashWork::Cancelled | SplashWork::Done(Err(net::LaunchError::Cancelled)) => {
                LaunchDecision::BackToLauncher(None)
            }
            SplashWork::Done(Err(error)) => {
                log::warn!("Could not launch app_id={app_id}: {error}");
                let notice = match error {
                    net::LaunchError::TimedOut(_) => format!("Timed out waiting for PC to launch {app_name}"),
                    _ => format!("Could not launch {app_name}: {error}"),
                };
                LaunchDecision::BackToLauncher(Some(notice))
            }
        }
    }
}

#[cfg(target_os = "windows")]
#[link(name = "winmm")]
unsafe extern "system" {
    fn timeBeginPeriod(u_period: u32) -> u32;
}

const MAX_CLIENT_LOG_BYTES: u64 = 2 * 1024 * 1024;

struct ClientLogger {
    level: log::LevelFilter,
    file: Option<Mutex<std::io::BufWriter<std::fs::File>>>,
}

fn parse_log_level() -> log::LevelFilter {
    let raw = std::env::var("RUST_LOG").unwrap_or_default();
    let mut best = None;
    for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let lvl_str = part.split_once('=').map_or(part, |(_, v)| v).trim();
        let parsed = match lvl_str.to_ascii_lowercase().as_str() {
            "off" => Some(log::LevelFilter::Off),
            "error" => Some(log::LevelFilter::Error),
            "warn" => Some(log::LevelFilter::Warn),
            "info" => Some(log::LevelFilter::Info),
            "debug" => Some(log::LevelFilter::Debug),
            "trace" => Some(log::LevelFilter::Trace),
            _ => None,
        };
        if let Some(p) = parsed {
            best = Some(best.map_or(p, |cur: log::LevelFilter| cur.max(p)));
        }
    }
    best.unwrap_or(log::LevelFilter::Info)
}

fn format_utc_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Howard Hinnant civil_from_days
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let yr = y + i64::from(mo <= 2);
    format!("{yr:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

fn open_client_log() -> Option<(std::path::PathBuf, std::io::BufWriter<std::fs::File>)> {
    let dir = settings::config_dir()?;
    let _ = std::fs::create_dir_all(&dir);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    let path = dir.join("client.log");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > MAX_CLIENT_LOG_BYTES) {
        let old = dir.join("client.log.old");
        let _ = std::fs::remove_file(&old);
        let _ = std::fs::rename(&path, &old);
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let file = opts.open(&path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    Some((path, std::io::BufWriter::new(file)))
}

impl log::Log for ClientLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= self.level
    }

    fn log(&self, record: &log::Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        use std::io::Write;
        let line = format!(
            "[{} {:<5} {}] {}\n",
            format_utc_now(),
            record.level(),
            record.target(),
            record.args()
        );
        let _ = std::io::stderr().write_all(line.as_bytes());
        if let Some(file) = &self.file
            && let Ok(mut w) = file.lock()
        {
            let _ = w.write_all(line.as_bytes());
            let _ = w.flush();
        }
    }

    fn flush(&self) {
        use std::io::Write;
        let _ = std::io::stderr().flush();
        if let Some(file) = &self.file
            && let Ok(mut w) = file.lock()
        {
            let _ = w.flush();
        }
    }
}

fn init_client_logger() -> Option<std::path::PathBuf> {
    let level = parse_log_level();
    let opened = open_client_log();
    let (path, writer) = match opened {
        Some((p, w)) => (Some(p), Some(Mutex::new(w))),
        None => (None, None),
    };
    let logger = ClientLogger { level, file: writer };
    if log::set_boxed_logger(Box::new(logger)).is_ok() {
        log::set_max_level(level);
    }
    path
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

fn main() -> Result<()> {
    #[cfg(target_os = "windows")]
    configure_bundled_gstreamer("client");
    #[cfg(target_os = "windows")]
    unsafe {
        timeBeginPeriod(1);
    }
    let log_path = init_client_logger();
    if let Some(path) = log_path {
        log::info!("Client log file: {}", path.display());
    }
    gstreamer::init().context("Failed to initialize GStreamer")?;

    let args = Args::parse();
    let cli = cli_target(&args)?;
    if cli.is_none() && (args.list_apps || args.headless_bench.is_some()) {
        anyhow::bail!("--list-apps and --headless-bench need --host and --psk");
    }

    let negotiated_codec = decoder::pick_supported_codec(args.codec.into());
    log::info!(
        "StreamDeck Client starting ({}x{}@{}Hz, codec={}, endpoints={:?})",
        args.width,
        args.height,
        args.fps,
        negotiated_codec.name(),
        cli.as_ref().map(|t| t.candidates.as_slice()).unwrap_or_default()
    );

    if let Some(cli) = cli.as_ref().filter(|_| args.list_apps) {
        let (candidates, psk) = (&cli.candidates, &cli.psk);
        let socket = net::create_dual_stack_client_socket()?;
        let (peer, rtt) = net::race_endpoints(&socket, candidates)?;
        let list = net::fetch_app_list(&socket, peer, psk)?;
        println!(
            "Host: {} ({} [{:.2} ms]) | {} entries | running_app_id={}",
            list.host_name,
            net::classify_path(peer),
            rtt.as_secs_f64() * 1000.0,
            list.apps.len(),
            list.running_app_id
        );
        for (i, a) in list.apps.iter().enumerate() {
            println!(
                "  {:2}. [{:7}] {:<36} last_played={:<10} cover={} running={}",
                i + 1,
                a.app_id,
                a.name,
                a.last_played,
                a.has_cover,
                a.is_running
            );
        }
        // Also verify real UDP cover art fetch for the first game with cover art!
        if let Some(first_game) = list.apps.iter().find(|a| a.app_id != 0 && a.has_cover) {
            let stop = Arc::new(AtomicBool::new(false));
            let covers = net::spawn_cover_fetcher(
                peer, psk.clone(), None, vec![first_game.app_id], Vec::new(), Arc::clone(&stop),
            );
            match covers.decoded.recv_timeout(Duration::from_secs(2)) {
                Ok(cov) => {
                    println!(
                        "Verified cover art transfer: app_id={} ({}x{} RGB24, {} bytes)",
                        cov.app_id,
                        cov.width,
                        cov.height,
                        cov.rgb.len()
                    );
                }
                Err(e) => anyhow::bail!("Cover art transfer failed for {}: {e}", first_game.app_id),
            }
            stop.store(true, Ordering::Relaxed);
        }
        return Ok(());
    }

    if let (Some(cli), Some(secs)) = (cli.as_ref(), args.headless_bench) {
        return run_headless_benchmark(&args, &cli.psk, &cli.candidates, negotiated_codec, secs);
    }

    // The PCs paired on this device. Unreadable: start with none rather than refuse to run.
    let mut store = HostStore::load().unwrap_or_else(|e| {
        log::warn!("Could not read the paired PCs ({e:#}); keeping new pairings in memory only");
        HostStore::in_memory()
    });

    // Create the SDL2 window/canvas/controllers ONCE so Launcher <-> Game transitions never flicker!
    let start_fullscreen = args.fullscreen || settings::Settings::load().fullscreen.unwrap_or(false);
    let mut sdl_app = ui::SdlApp::init(args.width as u32, args.height as u32, start_fullscreen)?;
    // Held to the end of `main`.
    let lock_file = settings::config_dir().map(|d| d.join("client.lock"));
    let Some(_only_client) = instance::acquire(lock_file.as_deref(), Duration::from_secs(2)) else {
        log::warn!("Another StreamDeck client runs on this device; leaving the stream to it");
        for _ in 0..4 {
            sdl_app.show_status_splash(
                "StreamDeck is already open",
                "Close the other StreamDeck window on this device first",
                Color::RGB(251, 191, 36),
            );
            if wait_on_splash(&mut sdl_app, false) == SplashChoice::Quit {
                break;
            }
        }
        return Ok(());
    };
    if let Err(error) = updater::prepare() {
        log::warn!("Could not initialize the client updater: {error:#}");
    }
    // The command line's profile; a paired PC's remembered quality goes on top of it.
    let base_profile = StreamProfile {
        width: args.width,
        height: args.height,
        fps: args.fps.max(1),
        codec: negotiated_codec,
        // Explicit `--max-bitrate` overrides client.conf; otherwise use remembered cap or default 65 Mbps.
        max_bitrate_kbps: args
            .max_bitrate
            .or(sdl_app.settings.max_bitrate_kbps)
            .unwrap_or(65_000),
    };

    // Without --host: the PC used last, or the picker when none is paired yet.
    let mut target = match cli {
        Some(t) => t,
        None => match store.most_recent() {
            Some(host) => Target::saved(host),
            None => match pair_ui::run_host_picker(&mut sdl_app, &mut store, false)? {
                HostPickOutcome::Connect(host) => Target::saved(host),
                HostPickOutcome::Back | HostPickOutcome::Quit => return Ok(()),
            },
        },
    };
    let mut profile = target.host.as_ref().map_or(base_profile, |h| profile_for(h, base_profile, base_profile.max_bitrate_kbps));

    let mut mode = if args.direct {
        AppMode::Stream(ActiveStreamTarget::Desktop)
    } else {
        AppMode::Launcher
    };
    let mut active_routes: Option<net::RankedEndpoints> = None;
    let mut handshake_failures = Arc::new(net::HandshakeFailures::default());
    let mut last_selected_app_id: Option<u32> = None;
    let mut pending_library_notice: Option<String> = None;
    let mut launcher_catalog = None;
    let mut next_req_id: u64 = 1;
    let mut switch_host = false;
    let mut checked_update_peer = None;

    loop {
        if std::mem::take(&mut switch_host) {
            match pair_ui::run_host_picker(&mut sdl_app, &mut store, true)? {
                HostPickOutcome::Connect(host) => {
                    log::info!("Switching to {} ({})", host.host_name, host.host_id);
                    profile = profile_for(&host, base_profile, profile.max_bitrate_kbps);
                    target = Target::saved(host);
                    handshake_failures = Arc::new(net::HandshakeFailures::default());
                    checked_update_peer = None;
                    last_selected_app_id = None;
                    pending_library_notice = None;
                    launcher_catalog = None;
                }
                HostPickOutcome::Back => {}
                HostPickOutcome::Quit => return Ok(()),
            }
            mode = AppMode::Launcher;
            active_routes = None;
        }
        // A paired PC can be switched from every waiting splash; a command-line one only from the launcher.
        let can_switch = target.host.is_some();
        let switch_hint = if can_switch { " · Press Y / View for Switch or Pair PC" } else { "" };
        let mut socket = Arc::new(net::create_dual_stack_client_socket()?);

        // 1. Discover fastest host path (reuse recent probe when launching directly from Launcher!)
        let mut ranked = match active_routes.take() {
            Some(existing) => existing,
            None => {
                let connecting = match &target.host {
                    Some(h) => format!("Connecting to {}…", h.host_name),
                    None => "Connecting to your PC…".to_string(),
                };
                let probe_socket = Arc::clone(&socket);
                let mut candidates = target.candidates.clone();
                let host_id = target.host.as_ref().map(|saved| saved.host_id.clone());
                let port = args.port;
                let race_result = match run_cancellable_splash(
                    &mut sdl_app,
                    "StreamDeck",
                    &connecting,
                    Color::RGB(56, 189, 248),
                    true,
                    &mut next_req_id,
                    move |cancel| {
                        let result = net::race_endpoints_ranked_cancellable(&probe_socket, &candidates, &cancel);
                        if let Err(ref error) = result
                            && error.downcast_ref::<net::OtherBuild>().is_none()
                            && let Some(host_id) = host_id
                            && let Some(found) = net::discover_remote_host_cancellable(
                                &host_id, port, Duration::from_millis(1200), &cancel,
                            )
                        {
                            log::info!(
                                "Discovered paired PC '{}' at {} [{}] ({:.2} ms)",
                                found.host_name, found.addr, net::classify_path(found.addr),
                                found.rtt.as_secs_f64() * 1000.0
                            );
                            let mut seen = found.endpoints;
                            seen.insert(0, found.addr);
                            candidates.extend(seen.iter().copied());
                            return match net::race_endpoints_ranked_cancellable(&probe_socket, &candidates, &cancel) {
                                Ok((ranked, mut advertised)) => {
                                    advertised.extend(seen);
                                    Ok((ranked, advertised))
                                }
                                Err(error) if cancel.load(Ordering::Relaxed) => Err(error),
                                Err(_) => Ok((vec![(found.addr, found.rtt)], seen)),
                            };
                        }
                        result
                    },
                ) {
                    SplashWork::Done(result) => result,
                    SplashWork::Cancelled => {
                        switch_host = true;
                        continue;
                    }
                    SplashWork::Quit => return Ok(()),
                };
                match race_result {
                    Ok((ranked, advertised)) => {
                        // A paired PC's saved endpoints follow its address changes.
                        if let Some(host_id) = target.host.as_ref().map(|h| h.host_id.clone()) {
                            let seen: Vec<_> = ranked.iter().map(|&(peer, _)| peer).chain(advertised).collect();
                            if let Err(e) = store.merge_endpoints(&host_id, &seen) {
                                log::warn!("Could not save the PC's new addresses: {e:#}");
                            }
                            if let Err(e) = store.touch_connected(&host_id, hosts::now_unix()) {
                                log::warn!("Could not save when the PC was last used: {e:#}");
                            }
                            if let Some(updated) = store.get(&host_id) {
                                target.candidates = updated.endpoint_addrs();
                                target.host = Some(updated.clone());
                            }
                        } else {
                            // CLI --host mode: keep live-advertised endpoints (including Tailscale) in memory
                            // so mid-stream failover and reconnect can swap to them too.
                            for ep in advertised {
                                let canonical = SocketAddr::new(ep.ip().to_canonical(), ep.port());
                                if target.candidates.len() < 16 && !target.candidates.contains(&canonical) {
                                    target.candidates.push(canonical);
                                }
                            }
                        }
                        ranked
                    }
                    Err(e) => {
                        log::warn!("{e} — retrying in 1.2s...");
                        let choice = if let Some(other) = e.downcast_ref::<net::OtherBuild>() {
                            let host = target.update_context(other.1);
                            sdl_app.updater.check_for_protocol(host.clone(), sdl_app.settings.auto_update.unwrap_or(false), Some(other.0));
                            wait_on_build_mismatch(&mut sdl_app, host, other.0, can_switch)?
                        } else {
                            sdl_app.show_status_splash(
                                "Can't reach your PC",
                                &format!("Retrying… · Esc or LB+RB+View+Menu to quit{switch_hint}"),
                                theme::ACCENT_AMBER,
                            );
                            wait_on_splash(&mut sdl_app, can_switch)
                        };
                        match choice {
                            SplashChoice::Quit => return Ok(()),
                            SplashChoice::SwitchHost => switch_host = true,
                            SplashChoice::Wait | SplashChoice::Update | SplashChoice::Retry => {}
                        }
                        continue;
                    }
                }
            }
        };

        handshake_failures.deprioritize(&mut ranked);
        let (peer, probe_rtt) = ranked[0];
        let path_label = net::classify_path(peer);
        log::info!(
            "Selected preferred host path: {peer} [{path_label}] (probe RTT {:.2} ms)",
            probe_rtt.as_secs_f64() * 1000.0
        );

        let update_host = target.update_context(peer);
        if checked_update_peer != Some(peer)
            && sdl_app.updater.check(update_host.clone(), sdl_app.settings.auto_update.unwrap_or(false))
        {
            checked_update_peer = Some(peer);
        }

        // 2. Moonlight-style Steam Game Launcher mode
        if matches!(mode, AppMode::Launcher) {
            let mut library_notice = pending_library_notice.take();
            let catalog = if let Some(cached) = launcher_catalog.take() {
                cached
            } else {
                let library_socket = Arc::clone(&socket);
                let psk = target.psk.clone();
                let fetch = run_cancellable_splash(
                    &mut sdl_app,
                    "StreamDeck",
                    &format!("Loading your Steam library over {path_label}…"),
                    Color::RGB(56, 189, 248),
                    true,
                    &mut next_req_id,
                    move |cancel| net::fetch_app_list_cancellable(&library_socket, peer, &psk, &cancel),
                );
                match fetch {
                    SplashWork::Done(Ok(list)) => list,
                    SplashWork::Quit => return Ok(()),
                    failed => {
                        let message = match failed {
                            SplashWork::Done(Err(e)) => {
                                log::warn!("Could not fetch Steam library ({e}); showing Desktop fallback");
                                if can_switch {
                                    "Could not load the Steam library · press X to retry or P / View to switch or re-pair PC"
                                } else {
                                    "Could not load the Steam library · press X to retry"
                                }
                            }
                            _ => {
                                socket = Arc::new(net::create_dual_stack_client_socket()?);
                                "Library loading cancelled · press X to retry"
                            }
                        };
                        library_notice.get_or_insert_with(|| message.into());
                        let host_name = target.host.as_ref().map_or_else(|| "Host PC".to_string(), |h| h.host_name.clone());
                        LauncherAppList {
                            host_name,
                            running_app_id: 0,
                            apps: vec![LauncherApp {
                                app_id: 0,
                                name: "Desktop".to_string(),
                                last_played: 0,
                                has_cover: false,
                                is_running: false,
                            }],
                        }
                    }
                }
            };

            let LauncherExit { outcome, profile: chosen_profile, keep } = launcher::run_launcher(
                &mut sdl_app,
                update_host,
                peer,
                probe_rtt,
                &target.psk,
                target.host.as_ref().map(|h| h.host_id.as_str()),
                &catalog,
                profile,
                last_selected_app_id,
                library_notice.as_deref(),
            )?;
            // Whatever comes next, a refresh or another PC included, the choices made here stand.
            if chosen_profile.max_bitrate_kbps != profile.max_bitrate_kbps {
                sdl_app.settings.max_bitrate_kbps = Some(chosen_profile.max_bitrate_kbps);
                sdl_app.settings.save();
            }
            profile = chosen_profile;
            if let Some(host_id) = target.host.as_ref().map(|h| h.host_id.clone())
                && let Err(e) = store.keep_choice(&host_id, &keep)
            {
                log::warn!("Could not save the quality for this PC: {e:#}");
            }
            match outcome {
                LauncherOutcome::RestartForUpdate => return updater::reexec_self(),
                LauncherOutcome::Quit => {
                    log::info!("StreamDeck launcher exited cleanly.");
                    return Ok(());
                }
                LauncherOutcome::Refresh => {
                    active_routes = None;
                    continue;
                }
                LauncherOutcome::SwitchHost => {
                    switch_host = true;
                    continue;
                }
                LauncherOutcome::Launch {
                    app_id,
                    app_name,
                } => {
                    last_selected_app_id = Some(app_id);
                    launcher_catalog = Some(catalog);
                    if app_id == 0 {
                        // Explicitly tell the host to clear any pending isolated app launch before Desktop connects.
                        let launch_socket = Arc::clone(&socket);
                        let psk = target.psk.clone();
                        let launch = run_cancellable_splash(
                            &mut sdl_app,
                            "Opening Desktop",
                            &format!("Starting {} stream over {path_label}…", profile.short_label()),
                            Color::RGB(72, 232, 152),
                            true,
                            &mut next_req_id,
                            move |cancel| net::launch_remote_app_cancellable(&launch_socket, peer, &psk, 0, &cancel),
                        );
                        use net::LaunchError;
                        match launch {
                            SplashWork::Done(Ok(msg)) => log::info!("Host desktop ack: {msg}"),
                            SplashWork::Done(Err(LaunchError::Cancelled)) | SplashWork::Cancelled => {
                                active_routes = Some(ranked);
                                continue;
                            }
                            SplashWork::Quit => return Ok(()),
                            SplashWork::Done(Err(e)) => {
                                log::debug!("Desktop reset request did not complete ({e:?}); continuing to stream");
                            }
                        }
                    }
                    mode = AppMode::Stream(ActiveStreamTarget::selected(app_id, app_name));
                }
            }
        }

        // All fresh handshakes, including automatic retries and decoder fallback, pass this gate.
        let AppMode::Stream(stream) = &mode else { continue };
        let launch = stream.confirm_game(|app_name, app_id, nonce| {
            let launch_socket = Arc::clone(&socket);
            let psk = target.psk.clone();
            run_cancellable_splash(
                &mut sdl_app,
                &format!("Launching {app_name}"),
                &format!("Starting {} stream over {path_label}…", profile.short_label()),
                Color::RGB(72, 232, 152),
                true,
                &mut next_req_id,
                move |cancel| net::launch_remote_app_with_nonce_cancellable(
                    &launch_socket, peer, &psk, app_id, nonce, &cancel,
                ),
            )
        });
        match launch {
            LaunchDecision::Open => {}
            LaunchDecision::Quit => return Ok(()),
            LaunchDecision::BackToLauncher(notice) => {
                pending_library_notice = notice;
                mode = AppMode::Launcher;
                active_routes = Some(ranked);
                continue;
            }
        }

        // 3. Authenticated Streaming Session Handshake
        let session_socket = Arc::clone(&socket);
        let output = sdl_app.frame_output;
        let psk = target.psk.clone();
        let session_routes = ranked.clone();
        let failures = Arc::clone(&handshake_failures);
        let opening = run_cancellable_splash(
            &mut sdl_app,
            "Opening stream",
            &format!("Starting {} stream over {path_label}…", profile.short_label()),
            Color::RGB(72, 232, 152),
            true,
            &mut next_req_id,
            move |cancel| open_session(&session_socket, &session_routes, &failures, &psk, &profile, output, &cancel),
        );
        let Session {
            route: (peer, probe_rtt),
            welcome,
            client_nonce,
            stats,
            mailbox,
            video_dec,
        } = match opening {
            SplashWork::Done(Ok(session)) => session,
            SplashWork::Quit => return Ok(()),
            SplashWork::Cancelled => {
                mode = AppMode::Launcher;
                active_routes = Some(ranked);
                continue;
            }
            SplashWork::Done(Err(OpenSessionError::Decoder(e))) => {
                log::error!("Video decoder failed: {e:#}");
                let summary: String = e.to_string().lines().next().unwrap_or("Could not start video decoder").chars().take(90).collect();
                let detail = format!("{summary}{switch_hint}");
                sdl_app.show_status_splash("Video decoder failed", &detail, Color::RGB(255, 105, 97));
                match wait_on_splash(&mut sdl_app, can_switch) {
                    SplashChoice::Quit => return Ok(()),
                    SplashChoice::SwitchHost => switch_host = true,
                    SplashChoice::Wait | SplashChoice::Update | SplashChoice::Retry => {}
                }
                continue;
            }
            SplashWork::Done(Err(OpenSessionError::Handshake(e))) => {
                log::error!("Handshake failed: {e}");
                let detail = if target.host.is_some() {
                    format!("This device may need re-pairing — press P / Y / View to pair again · retrying…{switch_hint}")
                } else {
                    "Check the pairing key / PC · retrying…".to_string()
                };
                sdl_app.show_status_splash("Handshake failed", &detail, Color::RGB(255, 105, 97));
                match wait_on_splash(&mut sdl_app, can_switch) {
                    SplashChoice::Quit => return Ok(()),
                    SplashChoice::SwitchHost => switch_host = true,
                    SplashChoice::Wait | SplashChoice::Update | SplashChoice::Retry => {}
                }
                continue;
            }
        };
        log::info!(
            "Session {} established: {}x{}@{}Hz {} (init {} kbps)",
            welcome.session_id,
            welcome.width,
            welcome.height,
            welcome.fps,
            welcome.codec.name(),
            welcome.initial_bitrate_kbps
        );

        // 4. Zero-copy hardware VA-API video decoder + Native SDL2/Opus RFC-2198 audio + Rumble haptics
        let (audio_tx, audio_rx) = mpsc::sync_channel::<(Instant, audio_buffer::AudioPacket)>(64);
        // Only the newest rumble matters, a stop above all: it replaces whatever the UI has not taken yet.
        let rumble: ui::RumbleSlot = Arc::default();
        let rumble_in = Arc::clone(&rumble);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let peer_shared = net::shared_peer(peer);

        let vdec_cb = Arc::clone(&video_dec);
        let rx_handle = net::run_recv_loop_auth(
            Arc::clone(&socket),
            Arc::clone(&peer_shared),
            target.candidates.clone(),
            welcome.session_id,
            target.psk.clone(),
            client_nonce,
            welcome.nonce,
            welcome.codec,
            move |bytes, meta| vdec_cb.push_encoded(bytes, meta),
            move |seq, sent_us, cur, prev| {
                let packet = audio_buffer::AudioPacket { seq, sent_us, cur: cur.to_vec(), prev: prev.map(<[u8]>::to_vec) };
                let _ = audio_tx.try_send((Instant::now(), packet));
            },
            move |low, high, dur| {
                *rumble_in.lock().unwrap() = Some((low, high, dur));
            },
            Arc::clone(&stats),
            Arc::clone(&stop_flag),
        );

        net::spawn_quality_log(Arc::clone(&stats), Arc::clone(&stop_flag));

        let input_sender = net::InputSender::new(
            Arc::clone(&socket),
            Arc::clone(&peer_shared),
            welcome.session_id,
            &target.psk,
            &client_nonce,
            &welcome.nonce,
            Arc::clone(&stats),
        );

        let prev_saved_bitrate = sdl_app.settings.max_bitrate_kbps;
        let exit_reason = ui::run_ui_session(
            &mut sdl_app,
            welcome.fps,
            profile.max_bitrate_kbps,
            !args.no_hud,
            !args.no_audio,
            !args.direct,
            Arc::clone(&mailbox),
            audio_rx,
            rumble,
            input_sender,
            Arc::clone(&stats),
        )?;

        stop_flag.store(true, Ordering::Relaxed);
        let _ = rx_handle.join();
        if sdl_app.settings.max_bitrate_kbps != prev_saved_bitrate
            && let Some(updated) = sdl_app.settings.max_bitrate_kbps
        {
            profile.max_bitrate_kbps = updated;
        }

        match exit_reason {
            ui::UiExitReason::UserQuit => {
                log::info!("StreamDeck exited cleanly.");
                return Ok(());
            }
            ui::UiExitReason::HostDisconnected => {
                // The PC may be shutting down. Reuse the library and last route without a new probe.
                pending_library_notice = Some("Disconnected by host PC".into());
                let last_peer = *peer_shared.lock().unwrap();
                ranked.retain(|&(peer, _)| peer != last_peer);
                ranked.insert(0, (last_peer, probe_rtt));
                active_routes = Some(ranked);
                mode = AppMode::Launcher;
            }
            ui::UiExitReason::ReturnToLauncher => {
                log::info!("Returning to Steam Game Launcher...");
                launcher_catalog = None;
                mode = AppMode::Launcher;
                active_routes = None;
            }
            ui::UiExitReason::ReconnectRequested | ui::UiExitReason::ReconnectNeeded => {
                log::info!("Reconnecting ({exit_reason:?})...");
                sdl_app.show_status_splash(
                    "Reconnecting",
                    "Finding the fastest path to your PC…",
                    Color::RGB(251, 191, 36),
                );
                if exit_reason == ui::UiExitReason::ReconnectNeeded {
                    std::thread::sleep(Duration::from_millis(400));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn game_reconnect_reuses_launch_nonce_and_requires_ack_each_time() {
        let target = ActiveStreamTarget::selected(724, "Test game".into());
        let mut attempts = Vec::new();
        for _ in 0..2 {
            let result = target.confirm_game(|_, id, nonce| {
                attempts.push((id, nonce));
                SplashWork::Done(Ok("started".into()))
            });
            assert_eq!(result, LaunchDecision::Open);
        }
        assert_eq!(attempts[0].0, 724);
        assert_eq!(attempts[0], attempts[1]);
        let timeout = target.confirm_game(|_, _, _| SplashWork::Done(Err(net::LaunchError::TimedOut("timeout".into()))));
        assert_eq!(timeout, LaunchDecision::BackToLauncher(Some("Timed out waiting for PC to launch Test game".into())));
        assert_eq!(target.confirm_game(|_, _, _| SplashWork::Cancelled), LaunchDecision::BackToLauncher(None));
        assert_eq!(target.confirm_game(|_, _, _| SplashWork::Quit), LaunchDecision::Quit);
        let desktop = ActiveStreamTarget::selected(0, "Desktop".into());
        assert_eq!(desktop.confirm_game(|_, _, _| panic!("stale game launch")), LaunchDecision::Open);
    }
}
