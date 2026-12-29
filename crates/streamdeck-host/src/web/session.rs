//! One browser watching (and maybe playing): its own capture, H.264 encoder, Opus and a WebRTC connection.
//!
//! It runs beside a Deck session rather than instead of it. Browsers cannot decode the Deck's HEVC 10-bit, so the
//! picture is encoded a second time, as H.264 over WebRTC, from a capture of its own. With the Deck as the controller
//! and the TV as a second screen (like a Wii U) the browser sends no input at all, and no extra controller appears on
//! the PC: the virtual devices are only made once the browser sends input.

use super::h264::{self, H264Choice};
use super::protocol::{self, BrowserMessage};
use super::quality::{self, HostStats, QualityLog};
use super::red;
use super::rate::{BrowserFreezeTracker, BrowserLoss, BrowserRate, BrowserRttQueue, DeckLink, Pressure, PropertyRate};
use crate::input::{PointerArea, VirtualInput};
use crate::kwin_capture::{self, KwinCapture};
use crate::rate_gate::RateGate;
use crate::video::VideoSource;
use anyhow::{Context, Result, bail};
use gstreamer as gst;
use gstreamer::glib;
use gstreamer::prelude::*;
use gstreamer_sdp as gst_sdp;
use gstreamer_video as gst_video;
use gstreamer_webrtc as gst_webrtc;
use streamdeck_proto::packet::{GamepadState, InputEvent};
use std::os::fd::IntoRawFd;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Where the browser's picture comes from.
#[derive(Debug, Clone)]
pub enum WebSource {
    /// A KWin screencast of its own, of this monitor (or the main one): the Deck's capture may be reopened or closed
    /// at any time, and one each keeps them apart. The host changes the monitor when it switches the virtual display
    /// on or off; each stream reads it when it starts.
    Kwin { monitor: Arc<Mutex<Option<String>>> },
    /// The source the host was started with (portal, PipeWire node, test pattern).
    Fixed(VideoSource),
}

/// What the browser asked for, already within bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamParams {
    pub width: u16,
    pub height: u16,
    pub fps: u16,
    pub kbps: u32,
    /// The best H.264 profile the browser decodes, and how it names it.
    pub h264: H264Choice,
    /// AV1 instead of H.264: the browser decodes it in hardware and this host can send it (`can_send_av1`).
    pub av1: bool,
    pub audio: bool,
    /// The browser decodes RED: the offer has it for the sound (`red`).
    pub red: bool,
}

impl StreamParams {
    pub fn bounded(width: u32, height: u32, fps: u32, kbps: u32, h264: H264Choice, audio: bool) -> Self {
        // The VA H.264 encoder takes at most 4096 either way; even sizes keep 4:2:0 chroma whole.
        let even = |v: u32, lo: u32, hi: u32| (v.clamp(lo, hi) & !1) as u16;
        Self {
            width: even(width, 320, 3840),
            height: even(height, 240, 2160),
            fps: fps.clamp(24, 120) as u16,
            kbps: kbps.clamp(1_000, 100_000),
            h264,
            av1: false,
            audio,
            red: false,
        }
    }
}

impl StreamParams {
    /// The codec as the log and the page's statistics name it.
    pub fn video_name(&self) -> String {
        if self.av1 { "AV1".to_string() } else { format!("H.264 {}", self.h264.profile.name()) }
    }
}

/// Whether this host can encode and send AV1: the GPU's VA encoder, and `rtpav1pay`, which ships in the optional
/// gst-plugins-rs RTP plugin (`gst-plugin-rsrtp` on Arch and CachyOS).
pub fn can_send_av1() -> bool {
    ["vaav1enc", "av1parse", "rtpav1pay"].iter().all(|e| gst::ElementFactory::find(e).is_some())
}

/// The browser has this long to set up the connection after receiving the offer.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// The browser sends something at least every 250 ms while connected; this much silence means it is gone (a closed
/// tab, a TV switched off) even when WebRTC has not noticed yet.
const SILENCE_TIMEOUT: Duration = Duration::from_secs(6);
/// Like the Deck: without input for this long, nothing stays held on the PC.
const RELEASE_AFTER: Duration = Duration::from_millis(700);
/// How often the session thread looks at rumble and timers.
const TICK: Duration = Duration::from_millis(4);
/// How often `host.log` gets a `quality:` line for a connected browser, like the Deck's.
const QUALITY_EVERY: Duration = Duration::from_secs(5);
/// How often the browser's rate follows link pressure and reports telemetry.
const RATE_EVERY: Duration = Duration::from_secs(1);
/// Minimum wait between browser-requested keyframes.
const KEYFRAME_COOLDOWN: Duration = Duration::from_millis(500);

struct InputFreshness {
    gamepad_at: Option<Instant>,
    gamepad_active: bool,
    kb_mouse_at: Instant,
    kb_mouse_released: bool,
}

impl InputFreshness {
    fn new(now: Instant) -> Self {
        Self { gamepad_at: None, gamepad_active: false, kb_mouse_at: now, kb_mouse_released: true }
    }

    fn record(&mut self, event: InputEvent, now: Instant) {
        match event {
            InputEvent::Gamepad(gamepad) => {
                self.gamepad_at = Some(now);
                self.gamepad_active = gamepad != GamepadState::default();
            }
            InputEvent::Key { .. } | InputEvent::Mouse { .. } | InputEvent::Held(_) => {
                self.kb_mouse_at = now;
                self.kb_mouse_released = false;
            }
        }
    }

    /// Returns the devices to release, once for each period of silence.
    fn poll(&mut self, now: Instant) -> (bool, bool) {
        let reset_gamepad = self.gamepad_active
            && self.gamepad_at.is_some_and(|at| now.saturating_duration_since(at) >= RELEASE_AFTER);
        let reset_kb_mouse = !self.kb_mouse_released
            && now.saturating_duration_since(self.kb_mouse_at) >= RELEASE_AFTER;
        self.gamepad_active &= !reset_gamepad;
        self.kb_mouse_released |= reset_kb_mouse;
        (reset_gamepad, reset_kb_mouse)
    }
}

/// webrtcbin's newest statistics and when they came.
type StatsSlot = Arc<Mutex<Option<(Instant, HostStats)>>>;

#[derive(Default)]
struct LiveTelemetry {
    applied_kbps: AtomicU32,
    rtt_ms_x10: AtomicU32,
    loss_permille_x10: AtomicU32,
}

pub struct WebSession {
    pub id: u64,
    /// The codec in use, as the page shows it: AV1 falls back to H.264 when it cannot start.
    pub video: String,
    pub width: u16,
    pub height: u16,
    pub fps: u16,
    live_kbps: Arc<AtomicU32>,
    telemetry: Arc<LiveTelemetry>,
    pub(super) update_stream: Option<crate::updater::StreamPermit>,
    pipeline: gst::Pipeline,
    webrtc: gst::Element,
    stop: Arc<AtomicBool>,
    ended: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
    /// Keeps the session's own KWin screencast open.
    _kwin: Arc<Option<KwinCapture>>,
    /// The offer names RED for the sound.
    red_offered: bool,
}

impl WebSession {
    /// Starts capturing and encoding and returns the session with its complete SDP offer, ICE candidates included,
    /// so that one answer is all the browser has to send back. Blocks for up to a few seconds.
    pub fn start(id: u64, source: &WebSource, params: StreamParams, input_enabled: bool) -> Result<(Self, String)> {
        match Self::start_codec(id, source, params, input_enabled) {
            Err(e) if params.av1 => {
                log::warn!("Browser stream {id}: AV1 did not start ({e:#}); trying H.264");
                Self::start_codec(id, source, StreamParams { av1: false, ..params }, input_enabled)
            }
            started => started,
        }
    }

    fn start_codec(id: u64, source: &WebSource, params: StreamParams, input_enabled: bool) -> Result<(Self, String)> {
        let (video_source, kwin) = match source {
            WebSource::Kwin { monitor } => {
                let monitor = monitor.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
                let kwin = kwin_capture::open_kwin_primary_screencast(monitor.as_deref())
                    .context("Could not open a KWin screencast for the browser")?;
                (VideoSource::PipeWireNode(kwin.node_id), Some(kwin))
            }
            WebSource::Fixed(s) => (s.clone(), None),
        };
        let (width, height) = match kwin.as_ref().and_then(|k| k.size) {
            Some(size) => crate::fit_stream_size((params.width, params.height), size),
            None => (params.width, params.height),
        };
        let params = StreamParams { width, height, ..params };
        let pointer_area = kwin
            .as_ref()
            .and_then(|k| kwin_capture::desktop_layout(&k.output_name))
            .map(|(monitor, desktop)| PointerArea::full_frame(monitor, desktop))
            .unwrap_or_default();

        let audio_monitor = params
            .audio
            .then(|| crate::audio::linux_monitor_candidates(crate::audio::detect_default_monitor()).into_iter().next())
            .flatten();
        let kwin = Arc::new(kwin);
        if let Some(monitor) = audio_monitor.as_deref() {
            match Self::start_with(id, &video_source, &params, Some(monitor), input_enabled, pointer_area, &kwin) {
                Ok(started) => return Ok(started),
                Err(e) => log::warn!("Browser stream {id}: not with sound ({e:#}); trying the picture alone"),
            }
        }
        let params = StreamParams { audio: false, ..params };
        Self::start_with(id, &video_source, &params, None, input_enabled, pointer_area, &kwin)
    }

    fn start_with(
        id: u64,
        video_source: &VideoSource,
        params: &StreamParams,
        audio_monitor: Option<&str>,
        input_enabled: bool,
        pointer_area: PointerArea,
        kwin: &Arc<Option<KwinCapture>>,
    ) -> Result<(Self, String)> {
        let (pipeline, gate) = build_pipeline(id, video_source, params, audio_monitor)?;
        let webrtc = pipeline.by_name("web").context("webrtcbin missing from the browser pipeline")?;
        // Fixed UDP ports, so that a firewall can let them in (`ufw allow 47991:47995/udp`); otherwise the picture
        // would leave from a random port that a default-deny firewall drops the browser's connection checks to.
        let ice = webrtc.property::<gst::Object>("ice-agent");
        ice.set_property("min-rtp-port", u32::from(*super::WEBRTC_UDP_PORTS.start()));
        ice.set_property("max-rtp-port", u32::from(*super::WEBRTC_UDP_PORTS.end()));
        ice.set_property("ice-tcp", false);
        let live_kbps = Arc::new(AtomicU32::new(params.kbps));
        let telemetry = Arc::new(LiveTelemetry {
            applied_kbps: AtomicU32::new(params.kbps),
            ..LiveTelemetry::default()
        });
        // From here on, dropping `session` (an error included) tears the pipeline down again.
        let mut session = Self {
            id,
            video: params.video_name(),
            width: params.width,
            height: params.height,
            fps: params.fps,
            live_kbps: Arc::clone(&live_kbps),
            telemetry: Arc::clone(&telemetry),
            update_stream: None,
            pipeline: pipeline.clone(),
            webrtc: webrtc.clone(),
            stop: Arc::new(AtomicBool::new(false)),
            ended: Arc::new(AtomicBool::new(false)),
            worker: None,
            _kwin: Arc::clone(kwin),
            red_offered: false,
        };

        let candidates: Arc<Mutex<Vec<(u32, String)>>> = Arc::default();
        let gathered = Arc::clone(&candidates);
        webrtc.connect("on-ice-candidate", false, move |values| {
            if let (Ok(mline), Ok(candidate)) = (values[1].get::<u32>(), values[2].get::<String>()) {
                gathered.lock().unwrap_or_else(|e| e.into_inner()).push((mline, candidate));
            }
            None
        });

        // Data channels have to exist before the offer, so that it carries them, and webrtcbin makes them only once
        // it is READY.
        pipeline.set_state(gst::State::Ready).context("The browser pipeline did not get ready")?;
        let (msg_tx, msg_rx) = mpsc::channel::<Vec<u8>>();
        let opened = Arc::new(AtomicBool::new(false));
        let closed = Arc::new(AtomicBool::new(false));
        let to_browser = Arc::new(Mutex::new(None::<gst_webrtc::WebRTCDataChannel>));
        let reliable = create_channel(&webrtc, "input", None)?;
        let snapshots = create_channel(
            &webrtc,
            "pad",
            Some(gst::Structure::builder("config").field("ordered", false).field("max-retransmits", 0i32).build()),
        )?;
        for channel in [&reliable, &snapshots] {
            let tx: Sender<Vec<u8>> = msg_tx.clone();
            channel.connect_on_message_data(move |_, data| {
                if let Some(data) = data {
                    let _ = tx.send(data.to_vec());
                }
            });
            let opened = Arc::clone(&opened);
            channel.connect_on_open(move |_| opened.store(true, Ordering::Relaxed));
            let closed = Arc::clone(&closed);
            channel.connect_on_close(move |_| closed.store(true, Ordering::Relaxed));
        }
        *to_browser.lock().unwrap_or_else(|e| e.into_inner()) = Some(reliable.clone());
        drop(msg_tx);

        configure_transceivers(&webrtc)?;
        send_sender_reports(&webrtc)?;

        pipeline.set_state(gst::State::Playing).context("The browser pipeline did not start")?;

        // The offer has to name the H.264 profile and carry the parameter sets, which only the first encoded picture
        // gives the payloader.
        wait_for_caps(&pipeline, &webrtc, Duration::from_secs(5))?;

        let offer = create_offer(&webrtc)?;
        wait_for_gathering(&webrtc, Duration::from_secs(3));
        let sdp = complete_description(&webrtc, offer, &candidates.lock().unwrap_or_else(|e| e.into_inner()))?;
        // The encoder's caps name its profile as GStreamer writes it (`640028` for High, `4d0028` for Main); the
        // browser accepts only the bytes it listed itself, such as Constrained High's `640c`.
        let sdp = if params.av1 { sdp } else { h264::rewrite_offer(&sdp, params.h264) };
        let sdp = sound_apart(&sdp);
        let sdp = if params.audio && params.red {
            match red::rewrite_offer(&sdp) {
                Some(with_red) => {
                    session.red_offered = true;
                    with_red
                }
                None => {
                    log::warn!("Browser stream {id}: the offer has no place for RED; the sound goes without it");
                    sdp
                }
            }
        } else {
            sdp
        };

        let worker = Worker {
            id,
            pipeline,
            webrtc,
            gate,
            live_kbps,
            telemetry,
            msg_rx,
            opened,
            closed,
            to_browser,
            stop: Arc::clone(&session.stop),
            ended: Arc::clone(&session.ended),
            input_enabled,
            pointer_area,
            max_kbps: params.kbps,
        };
        let id = session.id;
        session.worker = Some(
            std::thread::Builder::new()
                .name("ds-web-session".into())
                .spawn(move || worker.run())
                .context("starting the browser session thread")?,
        );
        log::info!(
            "Browser stream {id}: {}x{}@{} {} at {} kbps{}",
            params.width,
            params.height,
            params.fps,
            params.video_name(),
            params.kbps,
            match (params.audio, session.red_offered) {
                (true, true) => " with sound, offering RED",
                (true, false) => " with sound",
                _ => "",
            }
        );
        Ok((session, sdp))
    }

    /// The browser's answer to the offer.
    pub fn accept_answer(&self, sdp: &str) -> Result<()> {
        let red_answered = self.red_offered && red::answered(sdp);
        let sdp = gst_sdp::SDPMessage::parse_buffer(sdp.as_bytes()).context("The answer is not SDP")?;
        let answer = gst_webrtc::WebRTCSessionDescription::new(gst_webrtc::WebRTCSDPType::Answer, sdp);
        let (tx, rx) = mpsc::sync_channel(1);
        let promise = gst::Promise::with_change_func(move |reply| {
            let _ = tx.send(match reply {
                Ok(Some(s)) if s.has_field("error") => Err(format!("{s}")),
                Ok(_) => Ok(()),
                Err(e) => Err(format!("{e:?}")),
            });
        });
        self.webrtc.emit_by_name::<()>("set-remote-description", &[&answer, &promise]);
        match rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => bail!("The browser's answer was refused: {e}"),
            Err(_) => bail!("The browser's answer was not taken in time"),
        }
        if red_answered {
            if carry_earlier_sound(&self.webrtc) {
                log::info!("Browser stream {}: each packet of sound carries the one before (RED)", self.id);
            } else {
                log::warn!("Browser stream {}: webrtcbin has no RED encoder; the sound goes without RED", self.id);
            }
        } else if self.red_offered {
            log::info!("Browser stream {}: the browser did not take RED; the sound goes without it", self.id);
        }
        Ok(())
    }

    /// The browser left, the connection failed or the pipeline broke.
    pub fn has_ended(&self) -> bool {
        self.ended.load(Ordering::Relaxed)
    }

    /// The user-selected bitrate ceiling currently in effect for this session.
    pub fn live_kbps(&self) -> u32 {
        self.live_kbps.load(Ordering::Relaxed)
    }

    pub fn live_telemetry(&self) -> (u32, f32, f32) {
        (
            self.telemetry.applied_kbps.load(Ordering::Relaxed),
            self.telemetry.rtt_ms_x10.load(Ordering::Relaxed) as f32 / 10.0,
            self.telemetry.loss_permille_x10.load(Ordering::Relaxed) as f32 / 100.0,
        )
    }
}

impl Drop for WebSession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        let _ = self.pipeline.set_state(gst::State::Null);
        crate::va_live::forget(crate::va_live::Encoder::Browser(self.id));
        log::info!("Browser stream {} closed", self.id);
    }
}

fn create_channel(
    webrtc: &gst::Element,
    label: &str,
    config: Option<gst::Structure>,
) -> Result<gst_webrtc::WebRTCDataChannel> {
    webrtc
        .emit_by_name::<Option<gst_webrtc::WebRTCDataChannel>>("create-data-channel", &[&label, &config])
        .with_context(|| format!("webrtcbin refused data channel '{label}' (is the sctp plugin installed?)"))
}

/// Every stream goes out only (the browser sends nothing back but RTCP), and lost video packets are resent on request
/// (NACK): on a LAN they arrive long before the picture is due. Sound gets no resends (each packet carries the one
/// before instead, where the browser takes RED: see `red`): resends add a second SSRC to the audio section, which
/// older Chromium (a TV's browser, for one) refuses outright ("Failed to add remote stream ssrc ... to {mid: audio0}").
fn configure_transceivers(webrtc: &gst::Element) -> Result<()> {
    for pad in webrtc.sink_pads() {
        let transceiver = pad.property::<gst_webrtc::WebRTCRTPTransceiver>("transceiver");
        let caps = pad.peer().map(|peer| peer.query_caps(None)).context("a webrtcbin input is not linked")?;
        let media = caps.structure(0).and_then(|s| s.get::<&str>("media").ok()).unwrap_or_default().to_string();
        transceiver.set_property("direction", gst_webrtc::WebRTCRTPTransceiverDirection::Sendonly);
        transceiver.set_property("do-nack", media == "video");
    }
    Ok(())
}

/// The GStreamer pipeline for one browser. `audio_monitor`: the Pulse monitor to send, or no sound.
fn build_pipeline(
    id: u64,
    source: &VideoSource,
    params: &StreamParams,
    audio_monitor: Option<&str>,
) -> Result<(gst::Pipeline, Arc<Mutex<RateGate>>)> {
    let StreamParams { width, height, fps, kbps, h264, .. } = *params;
    let mut owned_fd = None;
    let src = match source {
        VideoSource::PipeWirePortal(portal) => {
            let fd = portal.open_pipewire_fd().context("Could not open a PipeWire connection for the browser")?;
            let desc = format!(
                "pipewiresrc fd={} path={} do-timestamp=true keepalive-time=11 max-buffers=3",
                std::os::fd::AsRawFd::as_raw_fd(&fd),
                portal.node_id
            );
            owned_fd = Some(fd);
            desc
        }
        VideoSource::PipeWireNode(node) => {
            format!("pipewiresrc path={node} do-timestamp=true keepalive-time=11 max-buffers=3")
        }
        VideoSource::TestPattern => format!(
            "videotestsrc is-live=true pattern=ball horizontal-speed=16 ! \
             video/x-raw,width={width},height={height},framerate={fps}/1,format=BGRx"
        ),
        VideoSource::WaitingApp { .. } => format!(
            "videotestsrc is-live=true pattern=solid-color foreground-color=0xFF0B0F17 ! \
             video/x-raw,width={width},height={height},framerate={fps}/1,format=BGRx"
        ),
        VideoSource::Custom(desc) => desc.clone(),
    };
    if gst::ElementFactory::find("vapostproc").is_none() || gst::ElementFactory::find("vah264enc").is_none() {
        bail!("The browser stream needs GStreamer's VA plugin (vapostproc, vah264enc)");
    }
    if params.av1 && !can_send_av1() {
        bail!("AV1 needs vaav1enc, av1parse and rtpav1pay");
    }
    // Tighter two-frame VBV/CPB keeps keyframes from causing large single-frame Wi-Fi bursts while leaving room
    // for crisp 1080p/1440p/4K detail.
    let cpb_kb = (kbps * 2 / u32::from(fps.max(30))).clamp(300, 3_500);
    // Long GOP avoids periodic unrequested IDR spikes over Wi-Fi; lost packets are resent, and WebRTC PLI/FIR or
    // manual Refresh Picture triggers an immediate keyframe on demand.
    let key_int = (u32::from(fps) * 30).max(1024);
    // The Deck comes first on the GPU's one video encode engine, which both streams share: the encoder's default
    // effort (target usage 4). The slowest settings (target usage 1, trellis) raised the Deck's longest encode wait
    // from 11-13 ms to 19-20 ms with the TV streaming, longer than a 60 fps frame, and the Deck stuttered.
    let encoder = if params.av1 {
        // One reference frame and no golden-frame hierarchy (nothing waits for a later frame), two tile columns,
        // bitrate shared out per block, as the Deck's AV1. AV1 needs about a third fewer bits than H.264 Main for the
        // same picture.
        format!(
            "vaav1enc name=venc rate-control=cbr bitrate={kbps} cpb-size={cpb_kb} key-int-max={key_int} ref-frames=1 \
               hierarchical-level=1 gf-group-size=1 num-tile-cols=2 mbbrc=enabled target-usage=4 ! \
             av1parse ! video/x-av1,stream-format=obu-stream,alignment=tu ! rtpav1pay mtu=1200 pt=96 ! \
             application/x-rtp,media=video,encoding-name=AV1,payload=96,clock-rate=90000 ! web."
        )
    } else {
        // Bitrate shared out per macroblock costs the encoder next to nothing; min-qp=12 avoids wasting CPB bits on
        // flat areas while keeping sharper detail than the Deck's min-qp=16.
        let profile = h264.profile.encoder_profile();
        format!(
            "vah264enc name=venc rate-control=cbr bitrate={kbps} cpb-size={cpb_kb} b-frames=0 ref-frames=1 \
               key-int-max={key_int} num-slices=1 target-usage=4 mbbrc=enabled min-qp=12 max-qp=51 ! \
             video/x-h264,profile={profile} ! h264parse config-interval=-1 ! \
             rtph264pay config-interval=-1 aggregate-mode=zero-latency mtu=1200 pt=96 ! \
             application/x-rtp,media=video,encoding-name=H264,payload=96,clock-rate=90000 ! web."
        )
    };
    let srgb = crate::video::SRGB_AS_YUV;
    let video = format!(
        "{src} ! queue max-size-buffers=1 leaky=downstream ! vapostproc name=post qos=false add-borders=true ! \
         video/x-raw(memory:VAMemory),width={width},height={height},format=NV12,colorimetry={srgb} ! \
         capssetter join=true caps=\"video/x-raw(memory:VAMemory),framerate={fps}/1\" ! {encoder}"
    );
    let audio = audio_monitor.map_or(String::new(), |device| format!("{} ! web. ", sound_branch(device)));
    let desc = format!("webrtcbin name=web bundle-policy=max-bundle {audio}{video}");
    let pipeline = gst::parse::launch(&desc)
        .with_context(|| format!("Failed to build the browser pipeline: {desc}"))?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow::anyhow!("The browser pipeline is not a pipeline"))?;
    // pipewiresrc closes the fd when it is finalized.
    if let Some(fd) = owned_fd.take() {
        let _ = fd.into_raw_fd();
    }
    use_steady_clock(&pipeline);
    let gate = gate_frames(&pipeline, fps, source.is_pipewire())?;
    // VA encoders create their rate-control buffers in the thread that pushes the frame: this encoder keeps its own
    // rate instead of following the Deck's, and `va_live` retargets it by the stream's number. Events too: a caps event
    // can make the encoder start a new sequence, with a rate-control buffer.
    if let Some(pad) = pipeline.by_name("venc").and_then(|e| e.static_pad("sink")) {
        pad.add_probe(gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_DOWNSTREAM, move |_, _| {
            crate::va_live::set_thread_encoder(crate::va_live::Encoder::Browser(id));
            gst::PadProbeReturn::Ok
        });
    }
    Ok((pipeline, gate))
}

/// Makes webrtcbin send RTCP Sender Reports. By default rtpsession adds the pipeline's latency to each packet's
/// running time and, until it hears that latency, drops the running time ("Can't determine running time for this
/// packet without knowing configured latency"). The pipeline hands its latency out when it starts playing, before
/// webrtcbin has created the network sink that would carry it back, so it never arrived: no Sender Report was ever
/// sent, the browser's receiver reports came back without a timestamp to echo, and the round trip read 0. Browsers
/// also use Sender Reports to line sound up with the picture.
fn send_sender_reports(webrtc: &gst::Element) -> Result<()> {
    let rtpbin =
        webrtc.downcast_ref::<gst::Bin>().and_then(|b| b.by_name("rtpbin")).context("webrtcbin has no rtpbin")?;
    rtpbin.set_property("rtcp-sync-send-time", false);
    Ok(())
}

/// Puts the sound in a stream of its own (`msid`), so that the browser plays it as soon as it can instead of lining it
/// up with the picture. Lined up, the browser follows every change in the picture's delay (Wi-Fi, decoding, a new
/// rate) by stretching and squeezing the sound, which is heard as warble; and the TV's sound fell further behind the
/// Deck's, which plays the same sound. Apart, the sound leads the picture by a few tens of milliseconds at most.
fn sound_apart(sdp: &str) -> String {
    let mut out = String::with_capacity(sdp.len() + 32);
    let mut in_audio = false;
    for line in sdp.split_inclusive('\n') {
        if line.starts_with("m=") {
            in_audio = line.starts_with("m=audio");
        }
        // `a=msid:<stream> <track>` or, as webrtcbin writes it, `a=ssrc:<ssrc> msid:<stream> <track>`.
        let stream_at = if !in_audio {
            None
        } else if let Some(rest) = line.strip_prefix("a=msid:") {
            Some(line.len() - rest.len())
        } else if line.starts_with("a=ssrc:") {
            line.find(" msid:").map(|at| at + " msid:".len())
        } else {
            None
        };
        match stream_at.and_then(|at| line[at..].find([' ', '\r', '\n']).map(|len| (at, at + len))) {
            Some((start, end)) if end > start => {
                out.push_str(&line[..end]);
                out.push_str("-sound");
                out.push_str(&line[end..]);
            }
            _ => out.push_str(line),
        }
    }
    out
}

/// The sound, from the monitor of the PC's output to RTP.
fn sound_branch(device: &str) -> String {
    format!(
        "pulsesrc device=\"{device}\" do-timestamp=true buffer-time=20000 latency-time=10000 ! \
         audioconvert ! audioresample ! audio/x-raw,rate=48000,channels=2 ! {}",
        opus_rtp()
    )
}

/// 48 kHz stereo to Opus RTP: 10 ms a packet, CELT only.
fn opus_rtp() -> String {
    let opus = red::OPUS_PT;
    format!(
        "opusenc bitrate=160000 frame-size=10 audio-type=restricted-lowdelay ! \
         rtpopuspay name=apay pt={opus} ! \
         application/x-rtp,media=audio,encoding-name=OPUS,payload={opus},clock-rate=48000"
    )
}

/// Makes each packet of sound carry the one before it, once the browser's answer took RED. webrtcbin wraps a stream
/// in RED by itself when the negotiated description has RED for it: every transceiver gets an `rtpredenc`, which
/// webrtcbin sets to the negotiated RED payload type (and to pass packets through where there is none). But it never
/// sets the encoder's `distance`, and at 0 every packet is wrapped in RED with nothing earlier in it. Returns whether
/// the sound's RED encoder was there.
fn carry_earlier_sound(webrtc: &gst::Element) -> bool {
    let Some(bin) = webrtc.downcast_ref::<gst::Bin>() else { return false };
    let encoders: Vec<gst::Element> = bin
        .iterate_recurse()
        .into_iter()
        .flatten()
        .filter(|e| e.factory().is_some_and(|f| f.name() == "rtpredenc"))
        // The picture's passes its packets through, with payload type 0.
        .filter(|e| e.property::<i32>("pt") == i32::from(red::RED_PT))
        .collect();
    for encoder in &encoders {
        encoder.set_property("distance", red::DISTANCE);
    }
    !encoders.is_empty()
}

/// Runs the pipeline on the monotonic system clock. Left to choose, it may take pulsesrc's sound clock, which can
/// stand still and then jump: the capture stamps each frame with the time it arrived, so frames bunch up on one
/// timestamp, and the browser sees few pictures and much jitter. The Deck's pipeline has no sound in it.
fn use_steady_clock(pipeline: &gst::Pipeline) {
    pipeline.use_clock(Some(&gst::SystemClock::obtain()));
}

/// Limits the frame rate ahead of vapostproc as the Deck's pipeline does (`RateGate`): it tells the capture's
/// repeats of an unchanged picture (every 11 ms, in the same memory) from new frames, and no caps renegotiation
/// from KWin can trip it, unlike videorate. A frame turned away here costs no GPU work.
fn gate_frames(pipeline: &gst::Pipeline, fps: u16, repeats_share_memory: bool) -> Result<Arc<Mutex<RateGate>>> {
    let pad = pipeline.by_name("post").and_then(|p| p.static_pad("sink")).context("vapostproc missing")?;
    let gate = Arc::new(Mutex::new(RateGate::new(fps)));
    let probe_gate = Arc::clone(&gate);
    let previous = AtomicUsize::new(0);
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        let memory = info.buffer().filter(|b| b.n_memory() > 0).map_or(0, |b| b.peek_memory(0).as_ptr() as usize);
        let is_repeat = previous.swap(memory, Ordering::Relaxed) == memory && memory != 0 && repeats_share_memory;
        if probe_gate.lock().unwrap_or_else(|e| e.into_inner()).admit(Instant::now(), is_repeat) {
            gst::PadProbeReturn::Ok
        } else {
            gst::PadProbeReturn::Drop
        }
    });
    Ok(gate)
}

/// Waits until every stream into webrtcbin has caps, failing early when the pipeline reports an error.
fn wait_for_caps(pipeline: &gst::Pipeline, webrtc: &gst::Element, timeout: Duration) -> Result<()> {
    let bus = pipeline.bus().context("pipeline without bus")?;
    let deadline = Instant::now() + timeout;
    loop {
        let pads = webrtc.sink_pads();
        if !pads.is_empty() && pads.iter().all(|p| p.current_caps().is_some()) {
            return Ok(());
        }
        if let Some(msg) = bus.timed_pop_filtered(gst::ClockTime::from_mseconds(20), &[gst::MessageType::Error])
            && let gst::MessageView::Error(err) = msg.view()
        {
            bail!("The browser pipeline failed: {} ({:?})", err.error(), err.debug());
        }
        if Instant::now() >= deadline {
            bail!("No picture from the capture within {timeout:?}");
        }
    }
}

fn create_offer(webrtc: &gst::Element) -> Result<gst_webrtc::WebRTCSessionDescription> {
    let (tx, rx) = mpsc::sync_channel(1);
    let promise = gst::Promise::with_change_func(move |reply| {
        let offer = match reply {
            Ok(Some(s)) => s.get::<gst_webrtc::WebRTCSessionDescription>("offer").map_err(|e| e.to_string()),
            Ok(None) => Err("empty reply".to_string()),
            Err(e) => Err(format!("{e:?}")),
        };
        let _ = tx.send(offer);
    });
    webrtc.emit_by_name::<()>("create-offer", &[&None::<gst::Structure>, &promise]);
    let offer = match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(offer)) => offer,
        Ok(Err(e)) => bail!("webrtcbin made no offer: {e}"),
        Err(_) => bail!("webrtcbin made no offer in time"),
    };
    webrtc.emit_by_name::<()>("set-local-description", &[&offer, &None::<gst::Promise>]);
    Ok(offer)
}

fn wait_for_gathering(webrtc: &gst::Element, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while webrtc.property::<gst_webrtc::WebRTCICEGatheringState>("ice-gathering-state")
        != gst_webrtc::WebRTCICEGatheringState::Complete
    {
        if Instant::now() >= deadline {
            log::warn!("Browser stream: ICE gathering incomplete after {timeout:?}; offering what there is");
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The local description (the offer, here) with all candidates in it (no trickle ICE: one request, one answer).
fn complete_description(
    webrtc: &gst::Element,
    offer: gst_webrtc::WebRTCSessionDescription,
    candidates: &[(u32, String)],
) -> Result<String> {
    // webrtcbin may already have put the candidates into its local description.
    let local = webrtc.property::<Option<gst_webrtc::WebRTCSessionDescription>>("local-description").unwrap_or(offer);
    let mut sdp = local.sdp().to_owned();
    let text = sdp.as_text().context("SDP to text")?;
    let mut added = 0;
    for (mline, candidate) in candidates {
        let value = candidate.strip_prefix("candidate:").unwrap_or(candidate);
        if text.contains(value) {
            continue;
        }
        if let Some(media) = sdp.media_mut(*mline) {
            media.add_attribute("candidate", Some(value));
            added += 1;
        }
    }
    for i in 0..sdp.medias_len() {
        if let Some(media) = sdp.media_mut(i)
            && media.attribute_val("end-of-candidates").is_none()
        {
            media.add_attribute("end-of-candidates", None);
        }
    }
    log::debug!("Browser offer: {} candidates, {added} added", candidates.len());
    sdp.as_text().context("SDP to text")
}

/// Puts the controller's rate into the browser's encoder: live through `va_live` where it can, without a keyframe.
/// Where it cannot (interposition not in effect, or an encoder that never sent a rate-control buffer), a cut would
/// otherwise be lost while the controller and the log claimed it, so the encoder's `bitrate` property (kbit/s for
/// vah264enc, vaav1enc and x264enc alike) takes it instead: VA encoders start a new sequence for that, with an IDR,
/// so no more often than `PropertyRate` allows.
struct EncoderRate {
    id: u64,
    /// The encoder, if its `bitrate` property can be set.
    venc: Option<gst::Element>,
    applied_target_kbps: u32,
    applied_live_kbps: u32,
    property: PropertyRate,
    warned: bool,
}

impl EncoderRate {
    fn new(id: u64, venc: Option<gst::Element>, kbps: u32) -> Self {
        let venc = venc.filter(|e| e.find_property("bitrate").is_some_and(|p| p.value_type() == u32::static_type()));
        Self {
            id,
            venc,
            applied_target_kbps: kbps,
            applied_live_kbps: kbps,
            property: PropertyRate::default(),
            warned: false,
        }
    }

    /// `target` is the controller's new rate, if it changed. Returns the unscaled target rate the encoder has now.
    #[cfg(test)]
    fn apply(&mut self, now: Instant, target: Option<u32>) -> u32 {
        self.apply_scaled(now, target, target.unwrap_or(self.applied_target_kbps), 1.0)
    }

    /// Applies the target rate scaled for the game's actual frame pacing when the live VA path is available.
    /// Returns the unscaled target rate currently applied to the encoder.
    fn apply_scaled(
        &mut self,
        now: Instant,
        target_changed: Option<u32>,
        target_kbps: u32,
        frame_scale: f64,
    ) -> u32 {
        let scaled = ((f64::from(target_kbps) * frame_scale.clamp(1.0, 1.5)).round() as u32)
            .max(target_kbps)
            .min(100_000);
        let scale_shifted =
            scaled.abs_diff(self.applied_live_kbps) * 100 >= self.applied_live_kbps.max(1) * 3;
        if target_changed.is_some() || scale_shifted {
            if crate::va_live::set_bitrate_of(crate::va_live::Encoder::Browser(self.id), scaled) {
                self.applied_live_kbps = scaled;
                self.applied_target_kbps = target_kbps;
                self.property.cancel();
            } else if let Some(kbps) = target_changed {
                if !self.warned {
                    self.warned = true;
                    match self.venc {
                        Some(_) => log::warn!(
                            "Browser stream {}: the encoder cannot change its rate live; its bitrate property \
                             changes instead, at a keyframe each and at most once every five seconds",
                            self.id
                        ),
                        None => log::warn!(
                            "Browser stream {}: the encoder can change its rate neither live nor by a bitrate \
                             property; it stays at {} kbps",
                            self.id,
                            self.applied_target_kbps
                        ),
                    }
                }
                // Back where the encoder already is: nothing to set, and no keyframe spent on it.
                if kbps == self.applied_target_kbps {
                    self.property.cancel();
                } else {
                    self.property.want(kbps);
                }
            }
        }
        if let Some(venc) = &self.venc
            && let Some(kbps) = self.property.due(now)
        {
            venc.set_property("bitrate", kbps);
            self.applied_target_kbps = kbps;
            self.applied_live_kbps = kbps;
        }
        self.applied_target_kbps
    }
}

/// Everything that happens while the session runs, on its own thread.
struct Worker {
    id: u64,
    pipeline: gst::Pipeline,
    webrtc: gst::Element,
    gate: Arc<Mutex<RateGate>>,
    live_kbps: Arc<AtomicU32>,
    telemetry: Arc<LiveTelemetry>,
    msg_rx: Receiver<Vec<u8>>,
    opened: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    to_browser: Arc<Mutex<Option<gst_webrtc::WebRTCDataChannel>>>,
    stop: Arc<AtomicBool>,
    ended: Arc<AtomicBool>,
    input_enabled: bool,
    pointer_area: PointerArea,
    /// The rate the browser asked for: the most `BrowserRate` gives it.
    max_kbps: u32,
}

impl Worker {
    /// Asks webrtcbin for its statistics without waiting: the answer lands in `slot` from its own thread.
    fn request_stats(&self, slot: &StatsSlot) {
        let slot = Arc::clone(slot);
        let promise = gst::Promise::with_change_func(move |reply| {
            if let Ok(Some(report)) = reply {
                *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), quality::host_stats(report)));
            }
        });
        self.webrtc.emit_by_name::<()>("get-stats", &[&None::<gst::Pad>, &promise]);
    }

    fn run(self) {
        let reason = self.serve();
        log::info!("Browser stream {} ends: {reason}", self.id);
        self.ended.store(true, Ordering::Relaxed);
    }

    fn serve(&self) -> String {
        let started = Instant::now();
        let bus = self.pipeline.bus();
        let mut input: Option<VirtualInput> = None;
        let mut input_failed = false;
        let mut filter = protocol::SnapshotFilter::default();
        let mut heard_at: Option<Instant> = None;
        let mut freshness = InputFreshness::new(started);
        let mut quality = QualityLog::default();
        let mut browser_stats = None;
        let mut freeze_burst = false;
        let host_stats = StatsSlot::default();
        let mut stats_at: Option<Instant> = None;
        let mut logged_at: Option<Instant> = None;
        let mut newest_stats: Option<(Instant, HostStats)> = None;
        let mut loss = BrowserLoss::default();
        let mut rtt_queue = BrowserRttQueue::default();
        let mut freezes = BrowserFreezeTracker::default();
        let mut rate = BrowserRate::new(self.max_kbps);
        let mut encoder = EncoderRate::new(self.id, self.pipeline.by_name("venc"), self.max_kbps);
        let mut deck = DeckLink::new();
        let mut gave_way = 0u32;
        let mut last_keyframe_req: Option<Instant> = None;
        let mut last_reported_rate: Option<(u32, u32)> = None;
        loop {
            if self.stop.load(Ordering::Relaxed) {
                return "replaced or host stopping".into();
            }
            if let Some(inp) = input.as_mut() {
                let (reset_gamepad, reset_kb_mouse) = freshness.poll(Instant::now());
                if reset_gamepad {
                    inp.reset_gamepad();
                }
                if reset_kb_mouse {
                    inp.reset_kb_mouse();
                }
                for (low, high, dur) in inp.poll_rumble() {
                    self.send(&protocol::encode_rumble(low, high, dur));
                }
            }
            match self.msg_rx.recv_timeout(TICK) {
                Ok(bytes) => {
                    let now = Instant::now();
                    heard_at = Some(now);
                    let Some(msg) = protocol::parse(&bytes) else { continue };
                    let event = match msg {
                        BrowserMessage::Alive => continue,
                        BrowserMessage::Snapshot { seq, event } => {
                            if !filter.is_current(&event, seq) {
                                continue;
                            }
                            event
                        }
                        BrowserMessage::Event(event) => event,
                        BrowserMessage::Stats(stats) => {
                            browser_stats = Some(stats);
                            freeze_burst |= freezes.observe(Some(stats));
                            continue;
                        }
                        BrowserMessage::SetBitrate(kbps) => {
                            let bounded = kbps.clamp(1_000, 100_000);
                            let changed = rate.set_max_kbps(bounded, now);
                            self.live_kbps.store(rate.max_kbps(), Ordering::Relaxed);
                            let scale = self.gate.lock().unwrap_or_else(|e| e.into_inner()).bits_per_frame_scale();
                            let applied = encoder.apply_scaled(
                                now,
                                changed.or(Some(rate.kbps())),
                                rate.kbps(),
                                scale,
                            );
                            let report = (applied, rate.max_kbps());
                            self.telemetry.applied_kbps.store(applied, Ordering::Relaxed);
                            self.send(&protocol::encode_rate_status(report.0, report.1));
                            last_reported_rate = Some(report);
                            log::info!("Browser stream {}: live bitrate set to {} kbps", self.id, bounded);
                            continue;
                        }
                        BrowserMessage::RequestKeyframe => {
                            if last_keyframe_req.is_none_or(|t| now.saturating_duration_since(t) >= KEYFRAME_COOLDOWN)
                                && let Some(src_pad) = self.pipeline.by_name("venc").and_then(|e| e.static_pad("src"))
                            {
                                last_keyframe_req = Some(now);
                                let ev = gst_video::UpstreamForceKeyUnitEvent::builder().all_headers(true).build();
                                let sent = src_pad.send_event(ev);
                                log::info!("Browser stream {}: keyframe requested by browser (sent={sent})", self.id);
                            }
                            continue;
                        }
                    };
                    if !self.input_enabled || input_failed {
                        continue;
                    }
                    if input.is_none() {
                        match VirtualInput::new() {
                            Ok(mut v) => {
                                v.set_pointer_area(self.pointer_area);
                                log::info!("Browser stream {}: input from the browser reaches the PC", self.id);
                                input = Some(v);
                            }
                            Err(e) => {
                                log::warn!("Browser stream {}: no virtual input ({e:#})", self.id);
                                input_failed = true;
                                continue;
                            }
                        }
                    }
                    if let Some(inp) = input.as_mut() {
                        let _ = inp.apply(event);
                        freshness.record(event, Instant::now());
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return "data channels gone".into(),
            }

            if let Some(msg) =
                bus.as_ref().and_then(|b| b.pop_filtered(&[gst::MessageType::Error, gst::MessageType::Eos]))
            {
                return match msg.view() {
                    gst::MessageView::Error(err) => format!("pipeline error: {} ({:?})", err.error(), err.debug()),
                    _ => "end of stream".into(),
                };
            }
            if self.closed.load(Ordering::Relaxed) {
                return "the browser closed the connection".into();
            }
            match self.webrtc.property::<gst_webrtc::WebRTCPeerConnectionState>("connection-state") {
                gst_webrtc::WebRTCPeerConnectionState::Failed => return "connection failed".into(),
                gst_webrtc::WebRTCPeerConnectionState::Closed => return "connection closed".into(),
                gst_webrtc::WebRTCPeerConnectionState::Connected
                    if stats_at.is_none_or(|at| at.elapsed() >= RATE_EVERY) =>
                {
                    let now = Instant::now();
                    stats_at = Some(now);
                    // The reply to the previous request, read once.
                    let reply = host_stats.lock().unwrap_or_else(|e| e.into_inner()).take();
                    newest_stats = reply.or(newest_stats);
                    let rtt_ms = BrowserRttQueue::rtt_ms(now, reply);
                    let loss = loss.take(now, reply);
                    let pressure = BrowserRate::pressure_extended(
                        deck.congested_share(),
                        loss,
                        rtt_queue.observe(now, rtt_ms),
                        std::mem::take(&mut freeze_burst),
                    );
                    gave_way += u32::from(pressure.is_some());
                    let scale = self.gate.lock().unwrap_or_else(|e| e.into_inner()).bits_per_frame_scale();
                    let applied = encoder.apply_scaled(now, rate.update(now, pressure), rate.kbps(), scale);
                    let rtt_ms_x10 = (rtt_ms.unwrap_or_default() * 10.0).round() as u16;
                    let loss_permille_x10 = (loss.unwrap_or_default() * 10_000.0).round() as u32;
                    self.telemetry.applied_kbps.store(applied, Ordering::Relaxed);
                    self.telemetry.rtt_ms_x10.store(u32::from(rtt_ms_x10), Ordering::Relaxed);
                    self.telemetry.loss_permille_x10.store(loss_permille_x10, Ordering::Relaxed);
                    self.send(&protocol::encode_link_telemetry(
                        rtt_ms_x10,
                        ((loss_permille_x10 + 5) / 10) as u16,
                        pressure.map_or(0, Pressure::code),
                    ));
                    let report = (applied, rate.max_kbps());
                    if last_reported_rate != Some(report) {
                        self.send(&protocol::encode_rate_status(report.0, report.1));
                        last_reported_rate = Some(report);
                    }
                    if logged_at.is_none_or(|at| now.saturating_duration_since(at) >= QUALITY_EVERY) {
                        logged_at = Some(now);
                        // The first only sets the baseline.
                        if let Some(line) =
                            newest_stats.and_then(|(at, host)| quality.line(at, host, browser_stats))
                        {
                            // The rate the encoder has, and the controller's when the encoder has yet to follow.
                            let target = if applied == rate.kbps() {
                                String::new()
                            } else {
                                format!(" (target {:.1} Mbps)", rate.kbps() as f32 / 1000.0)
                            };
                            log::info!(
                                "Browser stream {} {line} | rate {:.1} Mbps{target}, gave way {gave_way} s",
                                self.id,
                                applied as f32 / 1000.0
                            );
                        }
                        gave_way = 0;
                    }
                    self.request_stats(&host_stats);
                }
                _ => {}
            }
            match heard_at {
                Some(at) if at.elapsed() >= SILENCE_TIMEOUT => return "the browser fell silent".into(),
                None if started.elapsed() >= CONNECT_TIMEOUT => {
                    return if self.opened.load(Ordering::Relaxed) {
                        "the browser connected but sent nothing".into()
                    } else {
                        "the browser never connected".into()
                    };
                }
                _ => {}
            }
        }
    }

    fn send(&self, bytes: &[u8]) {
        if let Some(channel) = self.to_browser.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
            && channel.ready_state() == gst_webrtc::WebRTCDataChannelState::Open
        {
            let _ = channel.send_data_full(Some(&glib::Bytes::from(bytes)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn held_snapshots_keep_keys_held_without_refreshing_gamepad() {
        let start = Instant::now();
        let mut freshness = InputFreshness::new(start);
        freshness.record(InputEvent::Gamepad(GamepadState { lx: 100, ..Default::default() }), start);
        let mut held = streamdeck_proto::packet::HeldInput::default();
        held.set_key(30, true);
        for ms in (0..=700).step_by(100) {
            let now = start + Duration::from_millis(ms);
            freshness.record(InputEvent::Held(held), now);
            assert_eq!(freshness.poll(now), (ms == 700, false));
        }
        assert_eq!(freshness.poll(start + Duration::from_millis(1399)), (false, false));
        assert_eq!(freshness.poll(start + Duration::from_millis(1400)), (false, true));
    }

    /// The offer's sections as (mid, distinct SSRCs, has a resend group).
    fn sections(sdp: &str) -> Vec<(String, Vec<String>, bool)> {
        let mut out: Vec<(String, Vec<String>, bool)> = Vec::new();
        for line in sdp.lines() {
            if line.starts_with("m=") {
                out.push((String::new(), Vec::new(), false));
            } else if let Some(last) = out.last_mut() {
                if let Some(mid) = line.strip_prefix("a=mid:") {
                    last.0 = mid.to_string();
                } else if let Some(rest) = line.strip_prefix("a=ssrc:") {
                    let ssrc = rest.split_whitespace().next().unwrap_or_default().to_string();
                    if !last.1.contains(&ssrc) {
                        last.1.push(ssrc);
                    }
                } else if line.starts_with("a=ssrc-group:FID") {
                    last.2 = true;
                }
            }
        }
        out
    }

    /// Regression: the TV's browser refused offers whose audio section carried a resend SSRC. Built with CPU
    /// encoders, so it needs no GPU; the transceivers are set up by the same function as a real browser stream's.
    #[test]
    fn only_the_sounds_stream_is_renamed() {
        let sdp = "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=ssrc:1 msid:s t0\r\na=ssrc:1 cname:c\r\na=msid:s t0\r\n\
                   m=video 0 UDP/TLS/RTP/SAVPF 96\r\na=ssrc:2 msid:s t1\r\na=msid:s t1\r\n";
        assert_eq!(
            sound_apart(sdp),
            "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=ssrc:1 msid:s-sound t0\r\na=ssrc:1 cname:c\r\n\
             a=msid:s-sound t0\r\nm=video 0 UDP/TLS/RTP/SAVPF 96\r\na=ssrc:2 msid:s t1\r\na=msid:s t1\r\n"
        );
        assert_eq!(sound_apart("m=audio 9 x\na=msid:\n"), "m=audio 9 x\na=msid:\n", "nothing to rename");
    }

    #[test]
    fn audio_has_one_ssrc_and_video_keeps_resends() {
        gst::init().unwrap();
        let encoder = ["x264enc tune=zerolatency speed-preset=ultrafast bitrate=300", "openh264enc"]
            .into_iter()
            .find(|e| gst::ElementFactory::find(e.split(' ').next().unwrap_or_default()).is_some())
            .expect("a CPU H.264 encoder (x264enc or openh264enc) for this test");
        let pipeline = gst::parse::launch(&format!(
            "webrtcbin name=web bundle-policy=max-bundle \
             audiotestsrc is-live=true volume=0 ! audioconvert ! audioresample ! audio/x-raw,rate=48000,channels=2 ! \
             opusenc ! rtpopuspay pt=111 ! \
             application/x-rtp,media=audio,encoding-name=OPUS,payload=111,clock-rate=48000 ! web. \
             videotestsrc is-live=true ! video/x-raw,width=320,height=240,framerate=15/1 ! {encoder} ! \
             h264parse config-interval=-1 ! rtph264pay config-interval=-1 pt=96 ! \
             application/x-rtp,media=video,encoding-name=H264,payload=96,clock-rate=90000 ! web."
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let webrtc = pipeline.by_name("web").unwrap();
        pipeline.set_state(gst::State::Ready).unwrap();
        create_channel(&webrtc, "input", None).unwrap();
        configure_transceivers(&webrtc).unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        wait_for_caps(&pipeline, &webrtc, Duration::from_secs(5)).unwrap();
        let sdp = create_offer(&webrtc).unwrap().sdp().as_text().unwrap();
        pipeline.set_state(gst::State::Null).unwrap();

        let apart = sound_apart(&sdp);
        let stream_of = |sdp: &str, kind: &str| {
            let section = sdp.split("\r\nm=").find(|s| s.starts_with(kind)).unwrap_or_default().to_string();
            section.split(" msid:").nth(1).and_then(|r| r.split(' ').next()).map(str::to_string)
        };
        let (audio_stream, video_stream) = (stream_of(&apart, "audio"), stream_of(&apart, "video"));
        assert!(audio_stream.is_some() && video_stream.is_some(), "{apart}");
        assert_ne!(audio_stream, video_stream, "sound and picture still in one stream\n{apart}");
        assert_eq!(video_stream, stream_of(&sdp, "video"), "the picture's stream changed");
        assert_eq!(apart.len(), sdp.len() + "-sound".len() * apart.matches("-sound").count());

        let sections = sections(&sdp);
        let audio = sections.iter().find(|s| s.0.starts_with("audio")).expect("an audio section");
        assert_eq!(audio.1.len(), 1, "audio SSRCs {:?}\n{sdp}", audio.1);
        assert!(!audio.2, "audio resend group\n{sdp}");
        assert!(!sdp.contains("rtx/48000"), "{sdp}");
        let video = sections.iter().find(|s| s.0.starts_with("video")).expect("a video section");
        assert!(video.2 && video.1.len() == 2, "video lost its resends\n{sdp}");

        // RED rides in the sound's one stream.
        let with_red = red::rewrite_offer(&apart).expect("RED fits into webrtcbin's offer");
        assert_eq!(self::sections(&with_red), self::sections(&apart), "{with_red}");
        assert!(with_red.contains("SAVPF 111 63\r\n") && with_red.contains("a=fmtp:63 111/111\r\n"), "{with_red}");
    }

    /// The host's webrtcbin takes an answer for the profile bytes the browser listed (`640c`, Constrained High),
    /// though its own offer said `6400`: the offer the browser gets is rewritten (see `h264::rewrite_offer`).
    #[test]
    fn answers_to_a_rewritten_profile_are_taken() {
        gst::init().unwrap();
        if gst::ElementFactory::find("x264enc").is_none() {
            eprintln!("skipped: needs x264enc");
            return;
        }
        let pipeline = gst::parse::launch(
            "webrtcbin name=web bundle-policy=max-bundle \
             videotestsrc is-live=true ! video/x-raw,width=320,height=240,framerate=15/1 ! \
             x264enc tune=zerolatency speed-preset=superfast bframes=0 ! video/x-h264,profile=high ! \
             h264parse config-interval=-1 ! rtph264pay config-interval=-1 pt=96 ! \
             application/x-rtp,media=video,encoding-name=H264,payload=96,clock-rate=90000 ! web.",
        )
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let webrtc = pipeline.by_name("web").unwrap();
        pipeline.set_state(gst::State::Ready).unwrap();
        configure_transceivers(&webrtc).unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        wait_for_caps(&pipeline, &webrtc, Duration::from_secs(5)).unwrap();
        let offer = create_offer(&webrtc).unwrap().sdp().as_text().unwrap();
        assert!(offer.contains("profile-level-id=6400"), "{offer}");
        let offer = h264::rewrite_offer(&offer, h264::classify("640c1f").unwrap());
        assert!(offer.contains("profile-level-id=640c"), "{offer}");

        let peer = gst::ElementFactory::make("webrtcbin").build().unwrap();
        let peer_pipe = gst::Pipeline::new();
        peer_pipe.add(&peer).unwrap();
        peer_pipe.set_state(gst::State::Playing).unwrap();
        let offer = gst_sdp::SDPMessage::parse_buffer(offer.as_bytes()).unwrap();
        let offer = gst_webrtc::WebRTCSessionDescription::new(gst_webrtc::WebRTCSDPType::Offer, offer);
        let promise = gst::Promise::new();
        peer.emit_by_name::<()>("set-remote-description", &[&offer, &promise]);
        promise.wait();
        let promise = gst::Promise::new();
        peer.emit_by_name::<()>("create-answer", &[&None::<gst::Structure>, &promise]);
        promise.wait();
        let answer = promise.get_reply().unwrap().get::<gst_webrtc::WebRTCSessionDescription>("answer").unwrap();
        let answer = answer.sdp().as_text().unwrap();
        // What a browser answers: its own profile bytes.
        let answer = answer.replace("profile-level-id=6400", "profile-level-id=640c");
        let answer = gst_sdp::SDPMessage::parse_buffer(answer.as_bytes()).unwrap();
        let answer = gst_webrtc::WebRTCSessionDescription::new(gst_webrtc::WebRTCSDPType::Answer, answer);
        let promise = gst::Promise::new();
        webrtc.emit_by_name::<()>("set-remote-description", &[&answer, &promise]);
        promise.wait();
        let reply = promise.get_reply().map(|r| r.to_string());
        pipeline.set_state(gst::State::Null).unwrap();
        peer_pipe.set_state(gst::State::Null).unwrap();
        assert!(!reply.as_deref().unwrap_or_default().contains("error"), "{reply:?}");
    }

    /// Regression: with pulsesrc in the pipeline, the browser got 3 to 6 frames a second of a 60 fps game.
    #[test]
    fn the_pipeline_runs_on_the_system_clock_even_with_sound() {
        gst::init().unwrap();
        let pipeline = gst::parse::launch("pulsesrc ! fakesink videotestsrc ! fakesink")
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
        use_steady_clock(&pipeline);
        // Fixed: no element may replace it when the pipeline starts.
        let fixed = pipeline.pipeline_flags().contains(gst::PipelineFlags::FIXED_CLOCK);
        assert!(fixed && pipeline.pipeline_clock().is::<gst::SystemClock>());
    }

    /// A host pipeline (`video` ends in `! web.`) and a second webrtcbin playing the browser over loopback, which
    /// decodes the picture with `decode` and counts the pictures. CPU elements only: no GPU, no Wi-Fi.
    struct Loopback {
        host: gst::Pipeline,
        webrtc: gst::Element,
        browser: gst::Pipeline,
        decoded: Arc<std::sync::atomic::AtomicU32>,
        offer: String,
    }

    impl Loopback {
        fn connect(video: &str, decode: &str) -> Self {
            Self::connect_with(video, decode, str::to_string, str::to_string)
        }

        /// The browser gets `edit_offer(offer)`, and the host `edit_answer(answer)`, as the session's offer is
        /// rewritten and a browser answers in its own words.
        fn connect_with(
            video: &str,
            decode: &str,
            edit_offer: impl Fn(&str) -> String,
            edit_answer: impl Fn(&str) -> String,
        ) -> Self {
            gst::init().unwrap();
            let host = gst::parse::launch(&format!("webrtcbin name=web bundle-policy=max-bundle {video}"))
                .unwrap()
                .downcast::<gst::Pipeline>()
                .unwrap();
            use_steady_clock(&host);
            let webrtc = host.by_name("web").unwrap();
            host.set_state(gst::State::Ready).unwrap();
            configure_transceivers(&webrtc).unwrap();
            send_sender_reports(&webrtc).unwrap();
            let gather = |element: &gst::Element| {
                let found: Arc<Mutex<Vec<(u32, String)>>> = Arc::default();
                let into = Arc::clone(&found);
                element.connect("on-ice-candidate", false, move |v| {
                    into.lock().unwrap().push((v[1].get().unwrap(), v[2].get().unwrap()));
                    None
                });
                found
            };
            let host_candidates = gather(&webrtc);
            host.set_state(gst::State::Playing).unwrap();
            wait_for_caps(&host, &webrtc, Duration::from_secs(5)).unwrap();
            let offer = create_offer(&webrtc).unwrap();
            wait_for_gathering(&webrtc, Duration::from_secs(3));
            let offer = edit_offer(&complete_description(&webrtc, offer, &host_candidates.lock().unwrap()).unwrap());

            let browser = gst::Pipeline::new();
            let peer = gst::ElementFactory::make("webrtcbin")
                .property_from_str("bundle-policy", "max-bundle")
                .build()
                .unwrap();
            browser.add(&peer).unwrap();
            peer.connect("on-new-transceiver", false, |v| {
                v[1].get::<gst_webrtc::WebRTCRTPTransceiver>().unwrap().set_property("do-nack", true);
                None
            });
            let decoded = Arc::new(std::sync::atomic::AtomicU32::new(0));
            let counter = Arc::clone(&decoded);
            let weak = browser.downgrade();
            let decode = format!("queue ! {decode} ! fakesink name=out signal-handoffs=true sync=false");
            peer.connect_pad_added(move |_, pad| {
                let Some(browser) = weak.upgrade() else { return };
                let bin = gst::parse::bin_from_description(&decode, true).unwrap();
                let counter = Arc::clone(&counter);
                bin.by_name("out").unwrap().connect("handoff", false, move |_| {
                    counter.fetch_add(1, Ordering::Relaxed);
                    None
                });
                browser.add(&bin).unwrap();
                bin.sync_state_with_parent().unwrap();
                pad.link(&bin.static_pad("sink").unwrap()).unwrap();
            });
            let peer_candidates = gather(&peer);
            browser.set_state(gst::State::Playing).unwrap();
            let describe = |kind, sdp: &str| {
                gst_webrtc::WebRTCSessionDescription::new(
                    kind,
                    gst_sdp::SDPMessage::parse_buffer(sdp.as_bytes()).unwrap(),
                )
            };
            let promise = gst::Promise::new();
            peer.emit_by_name::<()>(
                "set-remote-description",
                &[&describe(gst_webrtc::WebRTCSDPType::Offer, &offer), &promise],
            );
            promise.wait();
            let promise = gst::Promise::new();
            peer.emit_by_name::<()>("create-answer", &[&None::<gst::Structure>, &promise]);
            promise.wait();
            let answer = promise.get_reply().unwrap().get::<gst_webrtc::WebRTCSessionDescription>("answer").unwrap();
            let answer = describe(gst_webrtc::WebRTCSDPType::Answer, &edit_answer(&answer.sdp().as_text().unwrap()));
            peer.emit_by_name::<()>("set-local-description", &[&answer, &None::<gst::Promise>]);
            wait_for_gathering(&peer, Duration::from_secs(3));
            let answer = complete_description(&peer, answer, &peer_candidates.lock().unwrap()).unwrap();
            let promise = gst::Promise::new();
            webrtc.emit_by_name::<()>(
                "set-remote-description",
                &[&describe(gst_webrtc::WebRTCSDPType::Answer, &answer), &promise],
            );
            promise.wait();
            let reply = promise.get_reply().map(|r| r.to_string());
            assert!(!reply.as_deref().unwrap_or_default().contains("error"), "the host refused the answer: {reply:?}");
            Self { host, webrtc, browser, decoded, offer }
        }

        fn host_stats(&self) -> HostStats {
            let promise = gst::Promise::new();
            self.webrtc.emit_by_name::<()>("get-stats", &[&None::<gst::Pad>, &promise]);
            promise.wait();
            quality::host_stats(promise.get_reply().unwrap())
        }
    }

    impl Drop for Loopback {
        fn drop(&mut self) {
            let _ = self.host.set_state(gst::State::Null);
            let _ = self.browser.set_state(gst::State::Null);
        }
    }

    /// Drops every `every`th packet of the picture (payload type 96) on its way out of the host, after webrtcbin kept
    /// it for resends: the peer sees loss in its receiver reports and asks for the packets again.
    fn drop_video_packets(webrtc: &gst::Element, every: u32) {
        drop_packets(webrtc, 96, every);
    }

    /// Drops every `every`th packet of payload type `pt` on its way out of the host, the last stop before the network,
    /// and gives the RTP timestamps of those it dropped.
    fn drop_packets(webrtc: &gst::Element, pt: u8, every: u32) -> Arc<Mutex<Vec<u32>>> {
        let bin = webrtc.clone().downcast::<gst::Bin>().unwrap();
        let sink = bin
            .iterate_recurse()
            .into_iter()
            .flatten()
            .find(|e| e.factory().is_some_and(|f| f.name() == "nicesink"))
            .unwrap();
        let seen = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let dropped: Arc<Mutex<Vec<u32>>> = Arc::default();
        let dropping = Arc::clone(&dropped);
        let pad = sink.static_pad("sink").unwrap();
        pad.add_probe(gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST, move |_, info| {
            // SRTP leaves the RTP header readable: version 2, then the payload type (RTCP's types are 200 and up).
            let drop = |b: &gst::BufferRef| {
                let m = b.map_readable().unwrap();
                let ours = m.len() > 12 && m[0] >> 6 == 2 && m[1] & 0x7f == pt;
                let drop = ours && seen.fetch_add(1, Ordering::Relaxed).is_multiple_of(every);
                if drop {
                    dropping.lock().unwrap().push(rtp_timestamp(&m));
                }
                drop
            };
            match info.data.as_mut() {
                Some(gst::PadProbeData::Buffer(b)) if drop(b) => return gst::PadProbeReturn::Drop,
                Some(gst::PadProbeData::BufferList(list)) => {
                    list.make_mut().foreach_mut(|b, _| std::ops::ControlFlow::Continue((!drop(&b)).then_some(b)));
                }
                _ => {}
            }
            gst::PadProbeReturn::Ok
        });
        dropped
    }

    fn rtp_timestamp(packet: &[u8]) -> u32 {
        u32::from_be_bytes(packet[4..8].try_into().unwrap())
    }

    fn have(elements: &[&str]) -> bool {
        gst::init().unwrap();
        let missing: Vec<_> = elements.iter().filter(|e| gst::ElementFactory::find(e).is_none()).collect();
        if !missing.is_empty() {
            eprintln!("skipped: needs {missing:?}");
        }
        missing.is_empty()
    }

    /// Regression: the quality line always said "rtt 0.0 ms" because no Sender Report ever left the host; the
    /// browser's receiver reports have to come back with a measurable round trip.
    #[test]
    fn sender_reports_give_a_round_trip() {
        if !have(&["x264enc", "avdec_h264"]) {
            return;
        }
        let link = Loopback::connect(
            "videotestsrc is-live=true ! video/x-raw,width=320,height=240,framerate=30/1 ! \
             x264enc tune=zerolatency speed-preset=ultrafast ! h264parse config-interval=-1 ! \
             rtph264pay config-interval=-1 pt=96 ! \
             application/x-rtp,media=video,encoding-name=H264,payload=96,clock-rate=90000 ! web.",
            "rtph264depay ! h264parse ! avdec_h264",
        );
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut stats = HostStats::default();
        while Instant::now() < deadline && !stats.rtt_s.is_some_and(|rtt| rtt > 0.0) {
            std::thread::sleep(Duration::from_millis(500));
            stats = link.host_stats();
        }
        assert!(stats.packets_sent > 0, "nothing was sent: {stats:?}");
        assert!(stats.rtt_s.is_some_and(|rtt| rtt > 0.0 && rtt < 0.5), "no round trip: {stats:?}");
    }

    /// On webrtcbin's own reports: the picture's stream is found (not its resends', which the offer pairs with it),
    /// and a lost twenty-fifth of its packets reads as 4%, counted once per receiver report although every reply
    /// carries the newest one and the peer reports only every five seconds or so.
    #[test]
    fn real_reports_give_the_pictures_loss_once_per_receiver_report() {
        if !have(&["x264enc", "avdec_h264"]) {
            return;
        }
        let link = Loopback::connect(
            "videotestsrc is-live=true ! video/x-raw,width=320,height=240,framerate=30/1 ! \
             x264enc tune=zerolatency speed-preset=ultrafast ! h264parse config-interval=-1 ! \
             rtph264pay config-interval=-1 pt=96 ! \
             application/x-rtp,media=video,encoding-name=H264,payload=96,clock-rate=90000 ! web.",
            "rtph264depay ! h264parse ! avdec_h264",
        );
        let fid: Vec<u32> = link
            .offer
            .lines()
            .find_map(|l| l.strip_prefix("a=ssrc-group:FID "))
            .map(|l| l.split_whitespace().map(|n| n.parse().unwrap()).collect())
            .unwrap_or_default();
        assert_eq!(fid.len(), 2, "the picture and its resends: {}", link.offer);
        drop_video_packets(&link.webrtc, 25);

        let mut loss = BrowserLoss::default();
        let (mut first, mut previous): (Option<HostStats>, Option<HostStats>) = (None, None);
        let mut reports = 0;
        // The peer's first report comes after about seven seconds, then one every five or so (randomised).
        let deadline = Instant::now() + Duration::from_secs(30);
        while reports < 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_secs(1));
            let stats = link.host_stats();
            assert_eq!(stats.media_ssrc, Some(fid[0]), "not the picture's stream: {stats:?}");
            let tick = loss.take(Instant::now(), Some((Instant::now(), stats)));
            if stats.packets_lost.is_none() {
                continue;
            }
            assert!(stats.highest_seq.is_some(), "no sequence number in the report: {stats:?}");
            if let Some(before) = previous {
                if stats.highest_seq == before.highest_seq {
                    assert_eq!(tick, Some(0.0), "the same report read again: {stats:?}");
                } else {
                    reports += 1;
                    assert!(tick.is_some_and(|l| (0.025..0.06).contains(&l)), "{tick:?}: {stats:?} {before:?}");
                }
            }
            first.get_or_insert(stats);
            previous = Some(stats);
        }
        assert!(reports >= 2, "too few receiver reports");
        let window = previous.unwrap().loss_since(&first.unwrap());
        assert!(window.is_some_and(|l| (0.02..0.06).contains(&l)), "{window:?}");
    }

    /// `answer` with its audio codecs in the words of Chrome's answer to an offer with RED (`CHROME_ANSWER_AUDIO`).
    fn chrome_answer(answer: &str) -> String {
        let chrome: Vec<&str> = red::tests::CHROME_ANSWER_AUDIO.split_inclusive('\n').collect();
        let codec_line = |l: &str| ["a=rtpmap:", "a=rtcp-fb:", "a=fmtp:"].iter().any(|p| l.starts_with(p));
        let mut out = String::new();
        let (mut in_audio, mut placed) = (false, false);
        for line in answer.split_inclusive('\n') {
            if line.starts_with("m=") {
                in_audio = line.starts_with("m=audio ");
                if in_audio {
                    out.push_str(chrome[0]);
                    continue;
                }
            }
            if in_audio && codec_line(line) {
                if !placed {
                    chrome.iter().filter(|l| codec_line(l)).for_each(|l| out.push_str(l));
                    placed = true;
                }
                continue;
            }
            out.push_str(line);
        }
        out
    }

    /// The browser stream's Opus over a test tone (10 ms packets that each differ) and a peer that decodes it, with
    /// RED in the offer as the session makes it, and `answer` editing the peer's answer. Returns the link and the RTP
    /// timestamps of the Opus packets (not RED) that reach the peer's depayloader, behind its RED decoder.
    fn sound_link(answer: impl Fn(&str) -> String) -> (Loopback, Arc<Mutex<Vec<u32>>>) {
        let link = Loopback::connect_with(
            &format!(
                "audiotestsrc is-live=true wave=ticks ! audioconvert ! audioresample ! \
                 audio/x-raw,rate=48000,channels=2 ! {} ! web.",
                opus_rtp()
            ),
            "rtpopusdepay name=depay ! opusdec",
            |offer| red::rewrite_offer(offer).expect("RED fits into webrtcbin's offer"),
            answer,
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        let depay = loop {
            match link.browser.by_name("depay") {
                Some(depay) => break depay,
                None if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
                None => panic!("no sound reached the peer"),
            }
        };
        // GStreamer's receiver keeps the copies a RED decoder takes out in `rtpstorage` and lets one out only when the
        // jitter buffer gives its packet up for lost, through `rtpulpfecdec`, which webrtcbin leaves passing packets
        // through unless ULPFEC was negotiated too. Chrome's NetEq puts the copy into its buffer at once.
        for fec in link.browser.iterate_recurse().into_iter().flatten() {
            if fec.factory().is_some_and(|f| f.name() == "rtpulpfecdec") {
                fec.set_property("passthrough", false);
            }
        }
        let arrived: Arc<Mutex<Vec<u32>>> = Arc::default();
        let into = Arc::clone(&arrived);
        depay.static_pad("sink").unwrap().add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let Some(m) = info.buffer().and_then(|b| b.map_readable().ok())
                && m[1] & 0x7f == red::OPUS_PT
            {
                into.lock().unwrap().push(rtp_timestamp(&m));
            }
            gst::PadProbeReturn::Ok
        });
        (link, arrived)
    }

    /// Each packet carries the one before (RED): with every seventh packet of sound lost on its way out of the host,
    /// the peer still gets every one of them, out of the next packet. With webrtcbin's RED encoder as it leaves it
    /// (distance 0), none came back. The host takes the answer in Chrome's words (`CHROME_ANSWER_AUDIO`).
    #[test]
    fn lost_sound_comes_back_from_red() {
        if !have(&["opusenc", "opusdec", "rtpredenc", "rtpreddec"]) {
            return;
        }
        let (link, arrived) = sound_link(chrome_answer);
        let dropped = drop_packets(&link.webrtc, red::RED_PT, 7);
        // Losses up to now, and what arrived a second later: the peer's jitter buffer gives a packet up for lost (and
        // so lets the copy out, see `sound_link`) once it has stopped asking for it, within its 200 ms latency.
        let lost_and_arrived = |for_: Duration| {
            std::thread::sleep(for_);
            let dropped: Vec<u32> = std::mem::take(&mut *dropped.lock().unwrap());
            std::thread::sleep(Duration::from_secs(1));
            let arrived: Vec<u32> = std::mem::take(&mut *arrived.lock().unwrap());
            let back = dropped.iter().filter(|ts| arrived.contains(ts)).count();
            (dropped.len(), back, arrived.len())
        };
        let (lost, back, _) = lost_and_arrived(Duration::from_secs(2));
        assert!(lost >= 20, "only {lost} packets dropped");
        assert_eq!(back, 0, "lost packets came back without redundancy");

        assert!(carry_earlier_sound(&link.webrtc), "no RED encoder in webrtcbin");
        // Losses from before, which nothing carries.
        std::thread::sleep(Duration::from_millis(100));
        dropped.lock().unwrap().clear();
        let (lost, back, arrived) = lost_and_arrived(Duration::from_secs(3));
        eprintln!("{back} of {lost} lost packets came back; {arrived} packets reached the peer in all");
        assert!(lost >= 30, "only {lost} packets dropped");
        assert_eq!(back, lost, "lost packets did not come back from the next one");
        assert!(arrived >= 250, "only {arrived} packets of sound in about 3 s");
        assert!(link.decoded.load(Ordering::Relaxed) >= 300, "decoded {}", link.decoded.load(Ordering::Relaxed));
    }

    /// A browser that lists RED but answers without it gets plain Opus: webrtcbin's RED encoder passes the packets
    /// through, and there is none at RED's payload type to give redundancy to. Every packet at RED's payload type is
    /// dropped on its way out, and the sound still arrives.
    #[test]
    fn a_browser_that_answers_without_red_gets_plain_opus() {
        if !have(&["opusenc", "opusdec"]) {
            return;
        }
        // webrtcbin answers with the first codec only: Opus.
        let (link, arrived) = sound_link(|answer| {
            assert!(!red::answered(answer), "{answer}");
            answer.to_string()
        });
        assert!(!carry_earlier_sound(&link.webrtc));
        let dropped = drop_packets(&link.webrtc, red::RED_PT, 1);
        std::thread::sleep(Duration::from_secs(1));
        let arrived = arrived.lock().unwrap().len();
        assert!(arrived >= 50, "only {arrived} packets of sound in a second");
        assert!(dropped.lock().unwrap().is_empty(), "the sound went out as RED");
    }

    /// x264enc, like a VA encoder that `va_live` cannot reach, has no live path: its `bitrate` property (kbit/s)
    /// takes the cut at once, then no more than once every five seconds.
    #[test]
    fn an_encoder_without_a_live_path_takes_its_bitrate_property() {
        if !have(&["x264enc"]) {
            return;
        }
        let pipeline = gst::parse::launch(
            "videotestsrc is-live=true pattern=snow ! video/x-raw,width=320,height=240,framerate=30/1 ! \
             x264enc name=venc tune=zerolatency speed-preset=ultrafast bitrate=2000 ! fakesink",
        )
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let venc = pipeline.by_name("venc").unwrap();
        let bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let counting = Arc::clone(&bytes);
        venc.static_pad("src").unwrap().add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let Some(buffer) = info.buffer() {
                counting.fetch_add(buffer.size() as u64, Ordering::Relaxed);
            }
            gst::PadProbeReturn::Ok
        });
        let kbps = || {
            let before = bytes.load(Ordering::Relaxed);
            std::thread::sleep(Duration::from_secs(2));
            (bytes.load(Ordering::Relaxed) - before) * 8 / 2 / 1000
        };
        pipeline.set_state(gst::State::Playing).unwrap();
        std::thread::sleep(Duration::from_secs(1));
        let before = kbps();
        // A stream number no VA encoder has: the live path refuses it.
        let mut encoder = EncoderRate::new(4_242, Some(venc.clone()), 2_000);
        let t0 = Instant::now();
        assert_eq!(encoder.apply(t0, Some(500)), 500);
        assert_eq!(venc.property::<u32>("bitrate"), 500);
        assert_eq!(encoder.apply(t0 + Duration::from_secs(1), Some(300)), 500, "too soon after the last change");
        assert_eq!(encoder.apply(t0 + Duration::from_secs(4), None), 500);
        assert_eq!(venc.property::<u32>("bitrate"), 500);
        std::thread::sleep(Duration::from_millis(500));
        let after = kbps();
        assert_eq!(encoder.apply(t0 + Duration::from_secs(5), None), 300, "the newest target, five seconds on");
        assert_eq!(venc.property::<u32>("bitrate"), 300);
        assert_eq!(encoder.apply(t0 + Duration::from_secs(6), Some(400)), 300);
        assert_eq!(encoder.apply(t0 + Duration::from_secs(7), Some(300)), 300, "back where it is: nothing to set");
        assert_eq!(encoder.apply(t0 + Duration::from_secs(10), None), 300);
        assert_eq!(venc.property::<u32>("bitrate"), 300);
        pipeline.set_state(gst::State::Null).unwrap();
        eprintln!("x264enc {before} -> {after} kbps");
        assert!(after * 2 < before, "x264enc did not follow its new bitrate: {before} -> {after} kbps");
    }

    /// AV1 the way the browser stream sends it (`av1parse` to OBU stream, `rtpav1pay`), with a CPU encoder in place
    /// of vaav1enc, reaches a WebRTC peer and decodes. Needs `rtpav1pay` and `rtpav1depay` (gst-plugin-rsrtp).
    #[test]
    fn av1_reaches_a_peer() {
        if !have(&["svtav1enc", "av1parse", "rtpav1pay", "rtpav1depay", "av1dec"]) {
            return;
        }
        let link = Loopback::connect(
            "videotestsrc is-live=true ! video/x-raw,width=320,height=240,framerate=30/1,format=I420 ! \
             svtav1enc preset=12 target-bitrate=500 ! av1parse ! video/x-av1,stream-format=obu-stream,alignment=tu ! \
             rtpav1pay mtu=1200 pt=96 ! \
             application/x-rtp,media=video,encoding-name=AV1,payload=96,clock-rate=90000 ! web.",
            "rtpav1depay ! av1parse ! av1dec",
        );
        assert!(link.offer.contains("AV1/90000"), "{}", link.offer);
        let deadline = Instant::now() + Duration::from_secs(15);
        while link.decoded.load(Ordering::Relaxed) < 30 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(link.decoded.load(Ordering::Relaxed) >= 30, "decoded {}", link.decoded.load(Ordering::Relaxed));
    }

    #[test]
    fn requests_are_bounded() {
        let p = StreamParams::bounded(99_999, 1, 1_000, 1, H264Choice::default(), false);
        assert_eq!((p.width, p.height, p.fps, p.kbps), (3840, 240, 120, 1_000));
        let p = StreamParams::bounded(1921, 1081, 60, 20_000, H264Choice::default(), true);
        assert_eq!((p.width, p.height), (1920, 1080), "sizes stay even");
    }

    #[test]
    fn apply_scaled_never_restarts_encoder_for_frame_scale_only() {
        let mut encoder = EncoderRate::new(99_999, None, 20_000);
        let t0 = Instant::now();
        // Frame scale shifts alone without a live VA path must not warn or queue a property restart.
        assert_eq!(encoder.apply_scaled(t0, None, 20_000, 1.35), 20_000);
        assert!(!encoder.warned);
        assert_eq!(encoder.property.due(t0 + Duration::from_secs(10)), None);
        // An explicit target change does warn and keeps the unscaled target tracked.
        assert_eq!(encoder.apply_scaled(t0 + Duration::from_secs(1), Some(35_000), 35_000, 1.35), 20_000);
        assert!(encoder.warned);
        assert_eq!(encoder.property.due(t0 + Duration::from_secs(1)), Some(35_000));
    }

    /// A second webrtcbin playing the browser: answers `offer`, decodes the picture (counted in the returned counter)
    /// and collects the data channels the host opens.
    struct Peer {
        pipe: gst::Pipeline,
        decoded: Arc<std::sync::atomic::AtomicU32>,
        channels: Arc<Mutex<Vec<gst_webrtc::WebRTCDataChannel>>>,
    }

    impl Peer {
        fn connect(session: &WebSession, offer: &str) -> Self {
            use std::sync::atomic::AtomicU32;
            let pipe = gst::Pipeline::new();
            let peer = gst::ElementFactory::make("webrtcbin")
                .property_from_str("bundle-policy", "max-bundle")
                .build()
                .unwrap();
            pipe.add(&peer).unwrap();
            let decoded = Arc::new(AtomicU32::new(0));
            let pipe_weak = pipe.downgrade();
            let counter = Arc::clone(&decoded);
            peer.connect_pad_added(move |_, pad| {
                let Some(pipe) = pipe_weak.upgrade() else { return };
                let caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
                let field = |name: &str| caps.structure(0).and_then(|s| s.get::<&str>(name).ok()).unwrap_or("").to_string();
                let desc = match (field("media").as_str(), field("encoding-name").as_str()) {
                    ("video", "AV1") => {
                        "queue ! rtpav1depay ! av1parse ! av1dec ! fakesink name=out signal-handoffs=true sync=false"
                    }
                    ("video", _) => {
                        "queue ! rtph264depay ! h264parse ! avdec_h264 ! fakesink name=out signal-handoffs=true sync=false"
                    }
                    _ => "fakesink sync=false",
                };
                let bin = gst::parse::bin_from_description(desc, true).unwrap();
                if let Some(out) = bin.by_name("out") {
                    let counter = Arc::clone(&counter);
                    out.connect("handoff", false, move |_| {
                        counter.fetch_add(1, Ordering::Relaxed);
                        None
                    });
                }
                pipe.add(&bin).unwrap();
                bin.sync_state_with_parent().unwrap();
                pad.link(&bin.static_pad("sink").unwrap()).unwrap();
            });
            let channels = Arc::new(Mutex::new(Vec::<gst_webrtc::WebRTCDataChannel>::new()));
            let seen = Arc::clone(&channels);
            peer.connect("on-data-channel", false, move |values| {
                seen.lock().unwrap().push(values[1].get::<gst_webrtc::WebRTCDataChannel>().unwrap());
                None
            });
            let candidates: Arc<Mutex<Vec<(u32, String)>>> = Arc::default();
            let gathered = Arc::clone(&candidates);
            peer.connect("on-ice-candidate", false, move |values| {
                gathered.lock().unwrap().push((values[1].get::<u32>().unwrap(), values[2].get::<String>().unwrap()));
                None
            });
            pipe.set_state(gst::State::Playing).unwrap();

            let offer = gst_sdp::SDPMessage::parse_buffer(offer.as_bytes()).unwrap();
            let offer = gst_webrtc::WebRTCSessionDescription::new(gst_webrtc::WebRTCSDPType::Offer, offer);
            let promise = gst::Promise::new();
            peer.emit_by_name::<()>("set-remote-description", &[&offer, &promise]);
            promise.wait();
            let promise = gst::Promise::new();
            peer.emit_by_name::<()>("create-answer", &[&None::<gst::Structure>, &promise]);
            promise.wait();
            let answer = promise.get_reply().unwrap().get::<gst_webrtc::WebRTCSessionDescription>("answer").unwrap();
            peer.emit_by_name::<()>("set-local-description", &[&answer, &None::<gst::Promise>]);
            wait_for_gathering(&peer, Duration::from_secs(3));
            let answer = complete_description(&peer, answer, &candidates.lock().unwrap()).unwrap();
            session.accept_answer(&answer).unwrap();
            Self { pipe, decoded, channels }
        }

        /// What a browser sends when there is nothing else to say.
        fn keep_alive(&self) {
            for channel in self.channels.lock().unwrap().iter() {
                if channel.ready_state() == gst_webrtc::WebRTCDataChannelState::Open {
                    channel.send_data(Some(&glib::Bytes::from(&[0u8][..])));
                }
            }
        }
    }

    /// Answers the offer, decodes the picture and keeps the data channel alive, then leaves and expects the host to
    /// notice.
    fn peer_receives_the_picture(listed: &str) {
        gst::init().unwrap();
        let choice = h264::classify(listed).unwrap();
        let params = StreamParams::bounded(640, 360, 30, 4_000, choice, false);
        let (session, offer) =
            WebSession::start(7, &WebSource::Fixed(VideoSource::TestPattern), params, false).unwrap();
        // The browser's own profile bytes, at the encoder's level.
        assert!(offer.contains(&format!("profile-level-id={}", &listed[..4])), "{offer}");
        assert_eq!(session.video, format!("H.264 {}", choice.profile.name()));
        peer_decodes(session, &offer);
    }

    /// Plays the browser for `session`: answers, decodes 30 pictures, then leaves and expects the host to notice.
    fn peer_decodes(session: WebSession, offer: &str) {
        assert!(offer.contains("a=candidate:"), "{offer}");
        assert!(offer.contains("webrtc-datachannel"), "{offer}");
        for line in offer.lines().filter(|l| l.starts_with("a=candidate:")) {
            // foundation component transport priority address port "typ" type
            let fields: Vec<&str> = line.split_whitespace().collect();
            assert_eq!(fields[2], "UDP", "{line}");
            let port: u16 = fields[5].parse().unwrap();
            assert!(super::super::WEBRTC_UDP_PORTS.contains(&port), "{line}");
        }

        let peer = Peer::connect(&session, offer);
        let deadline = Instant::now() + Duration::from_secs(10);
        while peer.decoded.load(Ordering::Relaxed) < 30 && Instant::now() < deadline {
            peer.keep_alive();
            std::thread::sleep(Duration::from_millis(100));
        }
        let labels: Vec<String> = peer
            .channels
            .lock()
            .unwrap()
            .iter()
            .map(|c| c.label().map(|l| l.to_string()).unwrap_or_default())
            .collect();
        assert!(labels.contains(&"input".to_string()) && labels.contains(&"pad".to_string()), "{labels:?}");
        assert!(
            peer.decoded.load(Ordering::Relaxed) >= 30,
            "decoded {} pictures",
            peer.decoded.load(Ordering::Relaxed)
        );
        assert!(!session.has_ended());

        // The browser goes away without a word: the host has to notice.
        peer.channels.lock().unwrap().clear();
        peer.pipe.set_state(gst::State::Null).unwrap();
        let deadline = Instant::now() + SILENCE_TIMEOUT + Duration::from_secs(2);
        while !session.has_ended() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(session.has_ended(), "the host kept streaming to a browser that left");
    }

    /// Rates in kbps before and after a change, and whether a browser keyframe followed it within a second (the
    /// encoder makes one every ten seconds anyway).
    struct TwoEncoders {
        deck: (u64, u64),
        web: (u64, u64),
        web_keyframe_after: bool,
    }

    /// The Deck's encoder and a browser's run at once, on noise (every bit of the target is spent, so a rate change
    /// shows in the output); `change` retargets one of them halfway.
    fn two_encoders(av1: bool, change: impl FnOnce(&mut crate::video::VideoEncoder)) -> TwoEncoders {
        use crate::video::{VideoEncoder, frame_channel};
        use streamdeck_proto::{abr::AbrController, packet::VideoCodec};
        use std::sync::atomic::AtomicU64;
        gst::init().unwrap();
        let noise = VideoSource::Custom(
            "videotestsrc is-live=true pattern=snow ! video/x-raw,width=640,height=360,framerate=30/1,format=BGRx"
                .into(),
        );
        let (frame_tx, frame_rx) = frame_channel();
        let abr = Arc::new(Mutex::new(AbrController::new(16_000, 1_000, 16_000, 30)));
        let mut deck =
            VideoEncoder::start(&noise, VideoCodec::Hevc, 640, 360, 30, 16_000, frame_tx, Arc::default(), abr).unwrap();
        let deck_bytes = Arc::new(AtomicU64::new(0));
        let counting = Arc::clone(&deck_bytes);
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let drain = std::thread::spawn(move || {
            while !stopping.load(Ordering::Relaxed) {
                if let Ok(frame) = frame_rx.recv_timeout(Duration::from_millis(50)) {
                    counting.fetch_add(frame.data.len() as u64, Ordering::Relaxed);
                }
            }
        });

        let params = StreamParams {
            av1,
            ..StreamParams::bounded(640, 360, 30, 8_000, h264::classify("640c1f").unwrap(), false)
        };
        let (web, offer) = WebSession::start(9, &WebSource::Fixed(noise), params, false).unwrap();
        // Without a connected browser webrtcbin holds the encoder back.
        let peer = Peer::connect(&web, &offer);
        let alive = Arc::new(AtomicBool::new(true));
        let pinging = Arc::clone(&alive);
        let channels = Arc::clone(&peer.channels);
        let pinger = std::thread::spawn(move || {
            let peer = Peer { pipe: gst::Pipeline::new(), decoded: Arc::default(), channels };
            while pinging.load(Ordering::Relaxed) {
                peer.keep_alive();
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        let web_bytes = Arc::new(AtomicU64::new(0));
        let web_keyframes: Arc<Mutex<Vec<Instant>>> = Arc::default();
        let (counting, keyframes) = (Arc::clone(&web_bytes), Arc::clone(&web_keyframes));
        web.pipeline.by_name("venc").unwrap().static_pad("src").unwrap().add_probe(
            gst::PadProbeType::BUFFER,
            move |_, info| {
                if let Some(buffer) = info.buffer() {
                    counting.fetch_add(buffer.size() as u64, Ordering::Relaxed);
                    if !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT) {
                        keyframes.lock().unwrap().push(Instant::now());
                    }
                }
                gst::PadProbeReturn::Ok
            },
        );
        let kbps = |bytes: &AtomicU64| {
            let before = bytes.load(Ordering::Relaxed);
            std::thread::sleep(Duration::from_secs(3));
            (bytes.load(Ordering::Relaxed) - before) * 8 / 3 / 1000
        };
        std::thread::sleep(Duration::from_secs(1));
        let (deck_before, web_before) = std::thread::scope(|s| {
            let (d, w) = (s.spawn(|| kbps(&deck_bytes)), s.spawn(|| kbps(&web_bytes)));
            (d.join().unwrap(), w.join().unwrap())
        });
        let changed_at = Instant::now();
        change(&mut deck);
        std::thread::sleep(Duration::from_millis(500));
        let (deck_after, web_after) = std::thread::scope(|s| {
            let (d, w) = (s.spawn(|| kbps(&deck_bytes)), s.spawn(|| kbps(&web_bytes)));
            (d.join().unwrap(), w.join().unwrap())
        });
        let web_keyframe_after = web_keyframes
            .lock()
            .unwrap()
            .iter()
            .any(|&at| at >= changed_at && at - changed_at < Duration::from_secs(1));
        stop.store(true, Ordering::Relaxed);
        drain.join().unwrap();
        alive.store(false, Ordering::Relaxed);
        pinger.join().unwrap();
        assert!(!web.has_ended(), "the browser stream broke during the test");
        let _ = peer.pipe.set_state(gst::State::Null);
        drop(web);
        drop(deck);
        eprintln!(
            "Deck {deck_before} -> {deck_after} kbps, browser {web_before} -> {web_after} kbps, \
             browser keyframe right after the change: {web_keyframe_after}"
        );
        TwoEncoders { deck: (deck_before, deck_after), web: (web_before, web_after), web_keyframe_after }
    }

    /// Retargeting the Deck's bitrate live must not move the browser's.
    #[test]
    #[ignore = "needs the GPU's VA encoder"]
    fn deck_rate_changes_leave_the_browser_alone() {
        let r = two_encoders(false, |deck| deck.force_update_rate(2_000));
        assert!(r.deck.1 * 3 < r.deck.0, "the Deck's encoder did not follow its new rate");
        assert!(r.web.1 * 3 > r.web.0 * 2, "the browser's encoder followed the Deck's rate");
        assert!(r.web.1 > 4_000, "the browser's encoder lost its own rate");
    }

    /// The browser's encoder gives way live, without a keyframe, and the Deck's keeps its rate.
    #[test]
    #[ignore = "needs the GPU's VA encoder"]
    fn browser_rate_changes_live_and_leave_the_deck_alone() {
        let r = two_encoders(false, |_| {
            assert!(crate::va_live::set_bitrate_of(crate::va_live::Encoder::Browser(9), 2_000))
        });
        assert!(r.web.1 * 2 < r.web.0, "the browser's encoder did not follow its new rate");
        assert!(!r.web_keyframe_after, "the change cost the browser a keyframe");
        assert!(r.deck.1 * 3 > r.deck.0 * 2, "the Deck's encoder followed the browser's rate");
    }

    /// AV1 takes its rate the same way, without a keyframe.
    #[test]
    #[ignore = "needs the GPU's VA encoder"]
    fn browser_av1_rate_changes_live() {
        gst::init().unwrap();
        if !can_send_av1() {
            eprintln!("skipped: needs vaav1enc and rtpav1pay (gst-plugin-rsrtp)");
            return;
        }
        let r = two_encoders(true, |_| {
            assert!(crate::va_live::set_bitrate_of(crate::va_live::Encoder::Browser(9), 2_000), "no live AV1 rate")
        });
        assert!(r.web.1 * 2 < r.web.0, "the AV1 encoder did not follow its new rate");
        assert!(!r.web_keyframe_after, "the change cost the browser a keyframe");
    }

    /// Every packet of sound carries 10 ms, so every RTP timestamp must be 480 (48 kHz) after the one before. Any other
    /// step is a gap or an overlap to the browser, which it conceals or stretches: clicks and warble.
    #[test]
    #[ignore = "records the PC's sound monitor for ten seconds"]
    fn browser_sound_timestamps_are_steady() {
        gst::init().unwrap();
        let device = crate::audio::linux_monitor_candidates(crate::audio::detect_default_monitor())
            .into_iter()
            .next()
            .expect("no sound monitor");
        let pipeline = gst::parse::launch(&format!("{} ! fakesink sync=false", sound_branch(&device)))
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
        use_steady_clock(&pipeline);
        let stamps: Arc<Mutex<Vec<u32>>> = Arc::default();
        let recording = Arc::clone(&stamps);
        pipeline.by_name("apay").unwrap().static_pad("src").unwrap().add_probe(
            gst::PadProbeType::BUFFER,
            move |_, info| {
                if let Some(map) = info.buffer().and_then(|b| b.map_readable().ok())
                    && let Some(ts) = map.get(4..8)
                {
                    recording.lock().unwrap().push(u32::from_be_bytes(ts.try_into().unwrap()));
                }
                gst::PadProbeReturn::Ok
            },
        );
        pipeline.set_state(gst::State::Playing).unwrap();
        std::thread::sleep(Duration::from_secs(10));
        let _ = pipeline.set_state(gst::State::Null);
        let stamps = stamps.lock().unwrap();
        let steps: Vec<i32> = stamps.windows(2).map(|w| w[1].wrapping_sub(w[0]) as i32).collect();
        let off: Vec<i32> = steps.iter().copied().filter(|&d| d != 480).collect();
        eprintln!("{device}: {} packets, {} steps not 480: {:?}", stamps.len(), off.len(), &off[..off.len().min(40)]);
        assert!(stamps.len() > 900, "only {} packets in 10 s", stamps.len());
        assert!(off.len() * 200 <= steps.len(), "{} of {} steps were not 10 ms", off.len(), steps.len());
    }

    /// The whole path: the Deck's feedback shows a standing queue, and the session's worker lowers the browser's rate.
    #[test]
    #[ignore = "needs the GPU's VA encoder"]
    fn browser_gives_way_to_a_backed_up_deck() {
        let backed_up = Arc::new(AtomicBool::new(true));
        let feeding = Arc::clone(&backed_up);
        let mut deck = None;
        let r = two_encoders(false, |_| {
            deck = Some(std::thread::spawn(move || {
                while feeding.load(Ordering::Relaxed) {
                    super::super::rate::note_deck_feedback(Some(50_000));
                    std::thread::sleep(Duration::from_millis(20));
                }
            }));
        });
        // The next test must not find a backed-up Deck.
        backed_up.store(false, Ordering::Relaxed);
        deck.unwrap().join().unwrap();
        // A cut a second from 8 Mbps: about 4.6 Mbps on average over the three seconds measured.
        assert!(r.web.1 * 10 < r.web.0 * 7, "the browser did not give way");
        assert!(!r.web_keyframe_after, "giving way cost the browser a keyframe");
    }

    #[test]
    #[ignore = "needs the GPU's VA encoder"]
    fn peer_receives_high_profile() {
        peer_receives_the_picture("64001f");
    }

    #[test]
    #[ignore = "needs the GPU's VA encoder"]
    fn peer_receives_constrained_high_profile() {
        peer_receives_the_picture("640c1f");
    }

    #[test]
    #[ignore = "needs the GPU's VA encoder"]
    fn peer_receives_main_profile() {
        peer_receives_the_picture("4d001f");
    }

    #[test]
    #[ignore = "needs the GPU's VA encoder"]
    fn peer_receives_constrained_baseline() {
        peer_receives_the_picture("42e01f");
    }

    #[test]
    #[ignore = "needs the GPU's VA encoder"]
    fn peer_receives_av1() {
        gst::init().unwrap();
        if !can_send_av1() || gst::ElementFactory::find("av1dec").is_none() {
            eprintln!("skipped: needs vaav1enc, rtpav1pay (gst-plugin-rsrtp) and av1dec");
            return;
        }
        let params =
            StreamParams { av1: true, ..StreamParams::bounded(640, 360, 30, 4_000, H264Choice::default(), false) };
        let (session, offer) =
            WebSession::start(8, &WebSource::Fixed(VideoSource::TestPattern), params, false).unwrap();
        assert_eq!(session.video, "AV1");
        assert!(offer.contains("AV1/90000"), "{offer}");
        peer_decodes(session, &offer);
    }
}
