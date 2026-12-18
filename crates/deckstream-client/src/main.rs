mod audio;
mod audio_buffer;
mod decoder;
mod gl_video;
mod hud;
mod launcher;
mod net;
mod pacing;
mod pointer;
mod recovery;
mod settings;
mod ui;

use anyhow::{Context, Result};
use clap::{Parser, ValueEnum};
use deckstream_proto::packet::{LauncherApp, LauncherAppList, VideoCodec, buttons};
use launcher::{LauncherOutcome, StreamProfile};
use sdl2::event::Event;
use sdl2::keyboard::Scancode;
use sdl2::pixels::Color;
use std::net::SocketAddr;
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
#[command(name = "deckstream-client", about = "Ultra-low-latency Steam Deck OLED streaming client & game launcher")]
struct Args {
    /// Host endpoint(s) to race (LAN IP + IPv6 + Tailscale IP for automatic Home/Remote switching)
    #[arg(short = 'H', long = "host", required = true)]
    hosts: Vec<String>,

    /// Default UDP port if omitted in --host
    #[arg(short, long, default_value_t = net::default_port())]
    port: u16,

    /// Pre-shared pairing key from deckstream-host (~/.config/deckstream/psk)
    #[arg(long)]
    psk: String,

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

/// Checks if the user pressed Quit/Esc/B while waiting on a splash screen.
fn poll_splash_quit(app: &mut ui::SdlApp) -> bool {
    let events: Vec<Event> = app.event_pump.poll_iter().collect();
    for ev in events {
        match ev {
            Event::Quit { .. } => return true,
            Event::ControllerDeviceAdded { .. } | Event::ControllerDeviceRemoved { .. } => {
                app.handle_controller_hotplug(&ev);
            }
            Event::KeyDown {
                scancode: Some(Scancode::Escape),
                ..
            } => return true,
            _ => {}
        }
    }
    if let Some(gp) = ui::read_merged_controllers(&app.controllers) {
        let quit_chord = buttons::LB | buttons::RB | buttons::START | buttons::BACK;
        if (gp.buttons & quit_chord) == quit_chord {
            return true;
        }
    }
    false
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
    welcome: deckstream_proto::packet::WelcomePayload,
    client_nonce: [u8; 16],
    stats: Arc<Mutex<net::TelemetryStats>>,
    mailbox: Arc<decoder::FrameMailbox>,
    video_dec: Arc<decoder::VideoDecoder>,
}

/// Builds the decoder first (it takes ~200 ms), then shakes hands: the host starts streaming the moment it
/// answers, and anything not read right away looks like a congested link to the rate controller.
fn open_session(
    socket: &std::net::UdpSocket,
    peer: SocketAddr,
    psk: &str,
    profile: &StreamProfile,
    output: decoder::FrameOutput,
) -> Result<Session> {
    let stats = Arc::new(Mutex::new(net::TelemetryStats {
        connected: true,
        endpoint: peer.to_string(),
        path_label: net::classify_path(peer).to_string(),
        ..Default::default()
    }));
    let mailbox = decoder::FrameMailbox::new();
    let start_decoder =
        |codec| decoder::VideoDecoder::start(codec, output, Arc::clone(&mailbox), Arc::clone(&stats));
    let mut video_dec = start_decoder(profile.codec)?;
    let hs = net::handshake(
        socket,
        peer,
        psk,
        profile.width,
        profile.height,
        profile.fps,
        profile.codec,
        profile.max_bitrate_kbps,
    )?;
    let welcome = hs.welcome;
    if video_dec.codec() != welcome.codec {
        drop(video_dec);
        video_dec = start_decoder(welcome.codec)?;
    }
    video_dec.expect_size(welcome.width as u32, welcome.height as u32);
    stats.lock().unwrap().codec = welcome.codec.name().to_string();
    Ok(Session {
        welcome,
        client_nonce: hs.client_nonce,
        stats,
        mailbox,
        video_dec: Arc::new(video_dec),
    })
}

fn run_headless_benchmark(
    args: &Args,
    candidates: &[SocketAddr],
    negotiated_codec: VideoCodec,
    secs: u64,
) -> Result<()> {
    let socket = Arc::new(net::create_dual_stack_client_socket()?);
    let (peer, probe_rtt) = net::race_endpoints(&socket, candidates)?;
    let path_label = net::classify_path(peer);
    log::info!(
        "Selected fastest host path: {peer} [{path_label}] (probe RTT {:.2} ms)",
        probe_rtt.as_secs_f64() * 1000.0
    );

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
        welcome,
        client_nonce,
        stats,
        mailbox,
        video_dec,
    } = open_session(
        &socket,
        peer,
        &args.psk,
        &profile,
        decoder::FrameOutput::TenBit,
    )?;
    let (audio_tx, audio_rx) = mpsc::sync_channel::<(Instant, audio_buffer::AudioPacket)>(64);
    let (rumble_tx, _rumble_rx) = mpsc::sync_channel::<(u16, u16, u16)>(16);
    let stop_flag = Arc::new(AtomicBool::new(false));
    let peer_shared = net::shared_peer(peer);

    let dump = args.bench_dump.as_deref().map(StreamDump::create).transpose()?.map(Mutex::new);
    let vdec_cb = Arc::clone(&video_dec);
    let rx_handle = net::run_recv_loop(
        Arc::clone(&socket),
        Arc::clone(&peer_shared),
        candidates.to_vec(),
        welcome.session_id,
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
        &args.psk,
        &client_nonce,
        &welcome.nonce,
        Arc::clone(&stats),
    );

    let start = Instant::now();
    let mut decoded_frames = 0u64;
    let mut first_frame_ms = None;
    let mut max_y = 0u8;
    let mut min_y = 255u8;
    let mut last_dims = (0u32, 0u32);
    let mut last_frame_at: Option<Instant> = None;
    let mut gaps_ms: Vec<f64> = Vec::new();
    // (local - host clock) per displayed frame; unwrap u32 host send_time_us so 71.5min wraps never corrupt stats.
    let mut delays_ms: Vec<f64> = Vec::new();
    let mut unwrapped_send: Option<(u32, i64)> = None;
    while start.elapsed() < Duration::from_secs(secs) {
        while audio_rx.try_recv().is_ok() {}
        if let Some(f) = mailbox.take_timeout(Duration::from_millis(25)) {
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
            if let Some(m) = f.meta {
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
                delays_ms.push((start.elapsed().as_micros() as i64 - host_us) as f64 / 1000.0);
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
    if decoded_frames == 0 {
        anyhow::bail!("Benchmark decoded 0 frames!");
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AppMode {
    Launcher,
    Stream,
}

#[cfg(target_os = "windows")]
#[link(name = "winmm")]
unsafe extern "system" {
    fn timeBeginPeriod(u_period: u32) -> u32;
}

fn main() -> Result<()> {
    #[cfg(target_os = "windows")]
    unsafe {
        timeBeginPeriod(1);
    }
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    gstreamer::init().context("Failed to initialize GStreamer")?;

    let args = Args::parse();
    let candidates = net::resolve_endpoints(&args.hosts, args.port);
    if candidates.is_empty() {
        anyhow::bail!("Could not resolve any host endpoints from {:?}", args.hosts);
    }

    let negotiated_codec = decoder::pick_supported_codec(args.codec.into());
    log::info!(
        "DeckStream Client starting ({}x{}@{}Hz, codec={}, endpoints={:?})",
        args.width,
        args.height,
        args.fps,
        negotiated_codec.name(),
        candidates
    );

    if args.list_apps {
        let socket = net::create_dual_stack_client_socket()?;
        let (peer, rtt) = net::race_endpoints(&socket, &candidates)?;
        let list = net::fetch_app_list(&socket, peer, &args.psk)?;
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
            let rx = net::spawn_cover_fetcher(
                peer,
                args.psk.clone(),
                vec![first_game.app_id],
                Arc::clone(&stop),
            );
            match rx.recv_timeout(Duration::from_secs(2)) {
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

    if let Some(secs) = args.headless_bench {
        return run_headless_benchmark(&args, &candidates, negotiated_codec, secs);
    }

    // Create the SDL2 window/canvas/controllers ONCE so Launcher <-> Game transitions never flicker!
    let mut sdl_app = ui::SdlApp::init(args.width as u32, args.height as u32, args.fullscreen)?;
    let mut profile = StreamProfile {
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

    let mut mode = if args.direct {
        AppMode::Stream
    } else {
        AppMode::Launcher
    };
    let mut active_peer: Option<(SocketAddr, Duration)> = None;
    let mut last_selected_app_id: Option<u32> = None;

    loop {
        let socket = Arc::new(net::create_dual_stack_client_socket()?);

        // 1. Discover fastest host path (reuse recent probe when launching directly from Launcher!)
        let (peer, probe_rtt) = match active_peer.take() {
            Some(existing) => existing,
            None => {
                sdl_app.show_status_splash(
                    "DECKSTREAM",
                    "CONNECTING TO HOST PC...",
                    Color::RGB(56, 189, 248),
                );
                match net::race_endpoints(&socket, &candidates) {
                    Ok(x) => x,
                    Err(e) => {
                        log::warn!("{e} — retrying in 1.2s...");
                        let (title, line) = if e.downcast_ref::<net::OtherBuild>().is_some() {
                            (
                                "HOST PC RUNS ANOTHER DECKSTREAM BUILD",
                                "REDEPLOY THIS DECK SO BOTH MATCH (ESC OR LB+RB+VIEW+MENU TO QUIT)",
                            )
                        } else {
                            (
                                "HOST PC UNREACHABLE",
                                "RETRYING CONNECTION... (ESC OR LB+RB+VIEW+MENU TO QUIT)",
                            )
                        };
                        sdl_app.show_status_splash(title, line, Color::RGB(251, 191, 36));
                        for _ in 0..12 {
                            if poll_splash_quit(&mut sdl_app) {
                                return Ok(());
                            }
                            std::thread::sleep(Duration::from_millis(100));
                        }
                        continue;
                    }
                }
            }
        };

        let path_label = net::classify_path(peer);
        log::info!(
            "Selected fastest host path: {peer} [{path_label}] (probe RTT {:.2} ms)",
            probe_rtt.as_secs_f64() * 1000.0
        );

        // 2. Moonlight-style Steam Game Launcher mode
        if mode == AppMode::Launcher {
            sdl_app.show_status_splash(
                "DECKSTREAM",
                &format!("LOADING STEAM LIBRARY OVER {path_label}..."),
                Color::RGB(56, 189, 248),
            );
            let (catalog, library_notice) = match net::fetch_app_list(&socket, peer, &args.psk) {
                Ok(list) => (list, None),
                Err(e) => {
                    log::warn!("Could not fetch Steam library ({e}); showing Desktop fallback");
                    let fallback = LauncherAppList {
                        host_name: "HOST PC".to_string(),
                        running_app_id: 0,
                        apps: vec![LauncherApp {
                            app_id: 0,
                            name: "Desktop".to_string(),
                            last_played: 0,
                            has_cover: false,
                            is_running: false,
                        }],
                    };
                    (fallback, Some("COULD NOT LOAD STEAM LIBRARY - PRESS X TO RETRY"))
                }
            };

            match launcher::run_launcher(
                &mut sdl_app,
                &socket,
                peer,
                probe_rtt,
                &args.psk,
                &catalog,
                profile,
                last_selected_app_id,
                library_notice,
            )? {
                LauncherOutcome::Quit => {
                    log::info!("DeckStream launcher exited cleanly.");
                    return Ok(());
                }
                LauncherOutcome::Refresh => {
                    active_peer = None;
                    continue;
                }
                LauncherOutcome::Launch {
                    app_id,
                    app_name,
                    profile: chosen_profile,
                } => {
                    if chosen_profile.max_bitrate_kbps != profile.max_bitrate_kbps {
                        sdl_app.settings.max_bitrate_kbps = Some(chosen_profile.max_bitrate_kbps);
                        sdl_app.settings.save();
                    }
                    profile = chosen_profile;
                    last_selected_app_id = Some(app_id);
                    let headline = if app_id == 0 {
                        "CONNECTING TO DESKTOP".to_string()
                    } else {
                        format!("LAUNCHING {}", app_name.to_ascii_uppercase())
                    };
                    sdl_app.show_status_splash(
                        &headline,
                        &format!("STARTING {} STREAM OVER {}...", profile.short_label(), path_label),
                        Color::RGB(72, 232, 152),
                    );
                    if app_id != 0 {
                        match net::launch_remote_app(&socket, peer, &args.psk, app_id) {
                            Ok(msg) => log::info!("Host launch ack: {msg}"),
                            Err(e) => log::warn!("Host launch warning for app_id={app_id}: {e}"),
                        }
                    }
                    active_peer = Some((peer, probe_rtt));
                    mode = AppMode::Stream;
                    continue;
                }
            }
        }

        // 3. Authenticated Streaming Session Handshake
        let Session {
            welcome,
            client_nonce,
            stats,
            mailbox,
            video_dec,
        } = match open_session(&socket, peer, &args.psk, &profile, sdl_app.frame_output) {
            Ok(session) => session,
            Err(e) => {
                log::error!("Handshake failed: {e}");
                sdl_app.show_status_splash(
                    "HANDSHAKE FAILED",
                    "CHECK PAIRING KEY / HOST — RETRYING...",
                    Color::RGB(255, 105, 97),
                );
                for _ in 0..12 {
                    if poll_splash_quit(&mut sdl_app) {
                        return Ok(());
                    }
                    std::thread::sleep(Duration::from_millis(100));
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
        let rx_handle = net::run_recv_loop(
            Arc::clone(&socket),
            Arc::clone(&peer_shared),
            candidates.clone(),
            welcome.session_id,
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
            &args.psk,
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
                log::info!("DeckStream exited cleanly.");
                return Ok(());
            }
            ui::UiExitReason::ReturnToLauncher => {
                log::info!("Returning to Steam Game Launcher...");
                mode = AppMode::Launcher;
                active_peer = None;
            }
            ui::UiExitReason::ReconnectNeeded => {
                log::info!("Reconnecting automatically (sleep/wake or Wi-Fi switch)...");
                sdl_app.show_status_splash(
                    "RECONNECTING",
                    "RE-RACING FASTEST PATH TO PC...",
                    Color::RGB(251, 191, 36),
                );
                std::thread::sleep(Duration::from_millis(400));
            }
        }
    }
}
