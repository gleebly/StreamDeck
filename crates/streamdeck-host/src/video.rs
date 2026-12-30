use crate::rate_gate::RateGate;
use anyhow::{Context, Result, bail};
use streamdeck_proto::{abr::AbrController, packet::VideoCodec};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use std::collections::VecDeque;
#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, IntoRawFd, OwnedFd};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    mpsc::{Receiver, RecvTimeoutError, Sender},
};
use std::time::{Duration, Instant};

/// The finest quantizer for HEVC and H.264. Finer steps cost air time, which adds delay and stalls, for little: on a
/// synthetic moving 1080p90 HEVC scene, 16 instead of 10 sent 24% less for 0.4 dB PSNR compared at 1280x720. At native
/// 1080p, textures lose 0.6-0.8 dB; at 18 fine ones drop to about 40 dB. Not measured on real games or with H.264.
#[cfg(not(target_os = "windows"))]
const MIN_QP: u32 = 16;

#[derive(Debug, Clone)]
pub enum VideoSource {
    /// A portal screencast: every pipeline opens its own PipeWire connection through the session.
    #[cfg(target_os = "linux")]
    PipeWirePortal(Arc<crate::portal::PortalCapture>),
    #[cfg(target_os = "linux")]
    PipeWireNode(u32),
    #[cfg(target_os = "windows")]
    WindowsDesktop,
    TestPattern,
    /// Dark placeholder frame shown while waiting for an isolated app window (or after it closes).
    WaitingApp { title: String, detail: String },
    /// Raw GStreamer source description supplied by the benchmark harness (`--test-source`).
    Custom(String),
}

impl VideoSource {
    pub(crate) fn is_pipewire(&self) -> bool {
        #[cfg(target_os = "linux")]
        return matches!(self, Self::PipeWirePortal(_) | Self::PipeWireNode(_));
        #[cfg(not(target_os = "linux"))]
        false
    }
}

pub struct EncodedFrame {
    pub frame_id: u32,
    pub data: Vec<u8>,
    pub is_keyframe: bool,
}

/// BT.709 matrix and primaries, studio range, but the *sRGB* transfer curve (GStreamer's
/// range:matrix:transfer:primaries). Plain `bt709` makes vapostproc re-encode the desktop with the BT.709 camera
/// curve, which the Deck then shows as sRGB: shadows come out far too bright (level 8 shown as 21).
#[cfg(not(target_os = "windows"))]
pub(crate) const SRGB_AS_YUV: &str = "2:3:7:1";

/// Encoder-to-network handoff. Backpressure holds frames before encoding to preserve the reference chain.
/// A staged encoder starts sending only when activated, beginning with a keyframe.
#[derive(Clone)]
pub struct FrameSender {
    tx: Sender<EncodedFrame>,
    queued: Arc<AtomicUsize>,
    encoder: Arc<()>,
    output: Arc<Mutex<FrameOutput>>,
}

struct FrameOutput {
    encoder: Option<Arc<()>>,
    waiting_for_keyframe: bool,
}

pub struct FrameReceiver {
    rx: Receiver<EncodedFrame>,
    queued: Arc<AtomicUsize>,
}

pub fn frame_channel() -> (FrameSender, FrameReceiver) {
    let (tx, rx) = std::sync::mpsc::channel();
    let queued = Arc::new(AtomicUsize::new(0));
    let encoder = Arc::new(());
    let output = Arc::new(Mutex::new(FrameOutput {
        encoder: Some(Arc::clone(&encoder)),
        waiting_for_keyframe: false,
    }));
    let sender = FrameSender { tx, queued: Arc::clone(&queued), encoder, output };
    (sender, FrameReceiver { rx, queued })
}

impl FrameSender {
    pub(crate) fn staged(&self) -> Self {
        Self { encoder: Arc::new(()), ..self.clone() }
    }

    pub(crate) fn pause(&self) {
        self.output.lock().unwrap().encoder = None;
    }

    pub(crate) fn activate(&self) {
        let mut output = self.output.lock().unwrap();
        output.encoder = Some(Arc::clone(&self.encoder));
        output.waiting_for_keyframe = true;
    }

    fn send(&self, counter: &std::sync::atomic::AtomicU32, data: Vec<u8>, is_keyframe: bool) {
        let mut output = self.output.lock().unwrap();
        if !output.encoder.as_ref().is_some_and(|active| Arc::ptr_eq(active, &self.encoder))
            || (output.waiting_for_keyframe && !is_keyframe)
        {
            return;
        }
        output.waiting_for_keyframe = false;
        let frame_id = counter.fetch_add(1, Ordering::Relaxed);
        self.queued.fetch_add(1, Ordering::Relaxed);
        let _ = self.tx.send(EncodedFrame { frame_id, data, is_keyframe });
    }

    fn is_backed_up(&self) -> bool {
        // Keep at most 1 encoded frame waiting for ds-video-tx (cuts +11-22 ms intra-host queue during bursts).
        self.queued.load(Ordering::Relaxed) >= 1
    }
}

impl FrameReceiver {
    pub fn recv_timeout(&self, timeout: Duration) -> std::result::Result<EncodedFrame, RecvTimeoutError> {
        let frame = self.rx.recv_timeout(timeout)?;
        self.queued.fetch_sub(1, Ordering::Relaxed);
        Ok(frame)
    }
}

/// The slowest moments on the way from the game to the network. A freeze on the Deck with none of these raised came
/// from the link.
#[derive(Default)]
pub struct HostDelays {
    last_capture: Option<Instant>,
    last_new_picture: Option<Instant>,
    entered_gpu: VecDeque<Instant>,
    worst: WorstDelays,
}

#[derive(Default, Clone, Copy)]
pub struct WorstDelays {
    /// Between any two captured frames. Repeats come every 11 ms, so more than that is the capture stalling.
    pub capture: Duration,
    /// Between two new pictures: the game stuttering, or the compositor.
    pub new_picture: Duration,
    /// One frame's conversion and encoding.
    pub gpu: Duration,
    /// Frames not encoded because the link had stopped answering.
    pub held_back: u32,
}

impl HostDelays {
    fn since(last: &mut Option<Instant>, now: Instant, worst: &mut Duration) {
        if let Some(t) = last.replace(now) {
            *worst = (*worst).max(now.saturating_duration_since(t));
        }
    }
}

pub struct VideoEncoder {
    #[cfg(target_os = "linux")]
    va_slot: crate::va_live::DeckSlot,
    delays: Arc<Mutex<HostDelays>>,
    gate: Option<Arc<Mutex<RateGate>>>,
    pipeline: gst::Pipeline,
    encoder: gst::Element,
    codec: VideoCodec,
    last_bitrate_kbps: u32,
    last_rate_update: Instant,
    last_keyframe_req: Option<Instant>,
    pipeline_failed: Arc<AtomicBool>,
    stop_bus: Arc<AtomicBool>,
    bus_thread: Option<std::thread::JoinHandle<()>>,
    started_at: Instant,
    last_encoded_elapsed_ms: Arc<AtomicU64>,
    last_held_back_elapsed_ms: Arc<AtomicU64>,
    frames_encoded: Arc<AtomicU64>,
}

fn has_element(name: &str) -> bool {
    gst::ElementFactory::find(name).is_some()
}

impl VideoEncoder {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        source: &VideoSource,
        codec: VideoCodec,
        width: u16,
        height: u16,
        fps: u16,
        initial_bitrate_kbps: u32,
        frame_tx: FrameSender,
        frame_id_counter: Arc<std::sync::atomic::AtomicU32>,
        abr: Arc<Mutex<AbrController>>,
    ) -> Result<Self> {
        // Scale VBV/CPB modestly with initial bitrate (1-3.5 Mbit) so keyframes stay compact on Wi-Fi
        // without over-quantizing high-detail 1080p/1440p WAN scenes.
        #[cfg(not(target_os = "windows"))]
        let initial_cpb_kb: u32 =
            (initial_bitrate_kbps * 2 / u32::from(fps.max(30))).clamp(1_000, 3_500);

        #[cfg(target_os = "linux")]
        let mut owned_pw_fd: Option<OwnedFd> = None;

        let src_desc = match source {
            #[cfg(target_os = "linux")]
            VideoSource::PipeWirePortal(portal) => {
                // pipewiresrc takes ownership of the fd and closes it on stop, so each pipeline gets a fresh
                // connection. Held in OwnedFd until gst::parse::launch succeeds so early errors never leak it.
                let fd = portal.open_pipewire_fd().context(
                    "Could not open a PipeWire connection through the screencast portal",
                )?;
                let raw = fd.as_raw_fd();
                owned_pw_fd = Some(fd);
                format!(
                    "pipewiresrc fd={raw} path={} do-timestamp=true keepalive-time=11 max-buffers=3",
                    portal.node_id
                )
            }
            #[cfg(target_os = "linux")]
            VideoSource::PipeWireNode(node_id) => {
                format!("pipewiresrc path={node_id} do-timestamp=true keepalive-time=11 max-buffers=3")
            }
            #[cfg(target_os = "windows")]
            VideoSource::WindowsDesktop => {
                if has_element("d3d11screencapturesrc") {
                    "d3d11screencapturesrc show-cursor=true do-timestamp=true".to_string()
                } else {
                    "gdiscreencapsrc cursor=true".to_string()
                }
            }
            VideoSource::TestPattern => {
                "videotestsrc is-live=true pattern=ball horizontal-speed=16".to_string()
            }
            VideoSource::WaitingApp { .. } => {
                "videotestsrc is-live=true pattern=solid-color foreground-color=0xFF0B0F17".to_string()
            }
            VideoSource::Custom(desc) => desc.clone(),
        };
        let waiting_text = match source {
            VideoSource::WaitingApp { title, detail } => Some(format!("{title}\n\n{detail}")),
            _ => None,
        };
        let use_text_overlay = waiting_text.is_some() && has_element("textoverlay");
        let overlay_desc = if use_text_overlay {
            "textoverlay name=wait_text halignment=center valignment=center shaded-background=false color=0xFFF0F4FC font-desc=\"Sans Bold 26\" ! "
        } else {
            ""
        };

        // Long GOP (~11.4s at 90Hz) eliminates periodic 4s keyframe Wi-Fi spikes; keyframes still fire
        // instantaneously (<15ms) on startup or on-demand via PLI whenever a frame is lost!
        // On AMD VCN, ref-frames, trellis and cpb-size make no measurable difference to quality; what does is
        // the quality level that va_live injects.
        let key_int: u32 = 1024;
        let is_10bit = matches!(codec, VideoCodec::Hevc10);
        let pixel_fmt = if is_10bit { "P010_10LE" } else { "NV12" };

        #[cfg(target_os = "windows")]
        let pipeline_str = {
            let enc_desc = build_windows_encoder_desc(codec, initial_bitrate_kbps, key_int)?;
            let rate_cap = if has_element("videorate") {
                format!("videorate drop-only=true max-rate={fps} ! ")
            } else {
                String::new()
            };
            let use_d3d11_conv = has_element("d3d11convert") && has_element("d3d11scale");
            match source {
                VideoSource::TestPattern => format!(
                    "{src_desc} ! video/x-raw,width={width},height={height},framerate={fps}/1,format={pixel_fmt},colorimetry=bt709 ! \
                     {enc_desc} ! \
                     appsink name=sink sync=false emit-signals=false max-buffers=1 drop=false"
                ),
                VideoSource::WaitingApp { .. } => format!(
                    "{src_desc} ! video/x-raw,width={width},height={height},framerate=30/1,format=BGRx ! \
                     {overlay_desc}videoconvert ! \
                     video/x-raw,width={width},height={height},format={pixel_fmt},colorimetry=bt709 ! \
                     {rate_cap}{enc_desc} ! \
                     appsink name=sink sync=false emit-signals=false max-buffers=1 drop=false"
                ),
                _ => {
                    if use_d3d11_conv {
                        format!(
                            "{src_desc} ! queue max-size-buffers=1 leaky=downstream ! \
                             d3d11convert ! d3d11scale add-borders=true ! \
                             video/x-raw(memory:D3D11Memory),width={width},height={height},format={pixel_fmt},colorimetry=bt709 ! \
                             {rate_cap}{enc_desc} ! \
                             appsink name=sink sync=false emit-signals=false max-buffers=1 drop=false"
                        )
                    } else {
                        format!(
                            "{src_desc} ! queue max-size-buffers=1 leaky=downstream ! \
                             videoscale ! videoconvert ! \
                             video/x-raw,width={width},height={height},format={pixel_fmt},colorimetry=bt709 ! \
                             {rate_cap}{enc_desc} ! \
                             appsink name=sink sync=false emit-signals=false max-buffers=1 drop=false"
                        )
                    }
                }
            }
        };

        #[cfg(not(target_os = "windows"))]
        let pipeline_str = {
            let enc_desc = match codec {
                VideoCodec::Av1 => format!(
                    "vaav1enc name=enc rate-control=cbr bitrate={initial_bitrate_kbps} cpb-size={initial_cpb_kb} key-int-max={key_int} ref-frames=1 hierarchical-level=1 gf-group-size=1 num-tile-cols=2 mbbrc=enabled target-usage=2 ! av1parse ! video/x-av1,alignment=tu"
                ),
                VideoCodec::Hevc | VideoCodec::Hevc10 => format!(
                    "vah265enc name=enc rate-control=cbr bitrate={initial_bitrate_kbps} cpb-size={initial_cpb_kb} b-frames=0 key-int-max={key_int} ref-frames=2 num-slices=1 mbbrc=enabled trellis=true target-usage=1 min-qp={MIN_QP} max-qp=51 ! h265parse config-interval=-1 ! video/x-h265,stream-format=byte-stream,alignment=au"
                ),
                VideoCodec::H264 => format!(
                    "vah264enc name=enc rate-control=cbr bitrate={initial_bitrate_kbps} cpb-size={initial_cpb_kb} b-frames=0 key-int-max={key_int} ref-frames=2 num-slices=1 mbbrc=enabled trellis=true target-usage=1 min-qp={MIN_QP} max-qp=51 ! h264parse config-interval=-1 ! video/x-h264,stream-format=byte-stream,alignment=au"
                ),
            };

            // With vapostproc the frame rate is limited by a pad probe (`RateGate`): unlike videorate it cannot
            // trip over KWin renegotiating DRM modifiers, and it knows repeats from new frames.
            let use_va_post = has_element("vapostproc");
            if is_10bit && !use_va_post {
                bail!("HEVC 10-bit (P010_10LE) requires vapostproc on host");
            }
            let rate_cap = if has_element("videorate") {
                format!("videorate drop-only=true max-rate={fps} ! ")
            } else {
                String::new()
            };
            let va_fps_fix = if has_element("capssetter") {
                format!(
                    "capssetter join=true caps=\"video/x-raw(memory:VAMemory),framerate={fps}/1\" ! "
                )
            } else {
                String::new()
            };
            let raw_fps_fix = if has_element("capssetter") {
                format!("capssetter join=true caps=\"video/x-raw,framerate={fps}/1\" ! ")
            } else {
                String::new()
            };

            match source {
                VideoSource::TestPattern => {
                    if use_va_post {
                        format!(
                            "{src_desc} ! video/x-raw,width={width},height={height},framerate={fps}/1,format=BGRx ! \
                             vapostproc qos=false ! \
                             video/x-raw(memory:VAMemory),width={width},height={height},format={pixel_fmt},colorimetry={SRGB_AS_YUV} ! \
                             {va_fps_fix}{enc_desc} ! \
                             appsink name=sink sync=false emit-signals=false max-buffers=1 drop=false"
                        )
                    } else {
                        format!(
                            "{src_desc} ! video/x-raw,width={width},height={height},framerate={fps}/1,format={pixel_fmt},colorimetry=bt709 ! \
                             {raw_fps_fix}{enc_desc} ! \
                             appsink name=sink sync=false emit-signals=false max-buffers=1 drop=false"
                        )
                    }
                }
                VideoSource::WaitingApp { .. } => {
                    if use_va_post {
                        format!(
                            "{src_desc} ! video/x-raw,width={width},height={height},framerate=30/1,format=BGRx ! \
                             {overlay_desc}vapostproc qos=false ! \
                             video/x-raw(memory:VAMemory),width={width},height={height},format={pixel_fmt},colorimetry={SRGB_AS_YUV} ! \
                             {va_fps_fix}{enc_desc} ! \
                             appsink name=sink sync=false emit-signals=false max-buffers=1 drop=false"
                        )
                    } else {
                        format!(
                            "{src_desc} ! video/x-raw,width={width},height={height},framerate=30/1,format=BGRx ! \
                             {overlay_desc}videoconvert ! \
                             video/x-raw,width={width},height={height},format={pixel_fmt},colorimetry=bt709 ! \
                             {raw_fps_fix}{enc_desc} ! \
                             appsink name=sink sync=false emit-signals=false max-buffers=1 drop=false"
                        )
                    }
                }
                _ => {
                    if use_va_post {
                        format!(
                            "{src_desc} ! queue name=captured max-size-buffers=1 leaky=downstream ! \
                             vapostproc name=post qos=false add-borders=true ! \
                             video/x-raw(memory:VAMemory),width={width},height={height},format={pixel_fmt},colorimetry={SRGB_AS_YUV} ! \
                             {va_fps_fix}{enc_desc} ! \
                             appsink name=sink sync=false async=false enable-last-sample=false emit-signals=false max-buffers=1 drop=false"
                        )
                    } else {
                        format!(
                            "{src_desc} ! queue max-size-buffers=1 leaky=downstream ! \
                             videoscale add-borders=true ! videoconvert ! \
                             video/x-raw,width={width},height={height},format={pixel_fmt},colorimetry=bt709 ! \
                             {rate_cap}{raw_fps_fix}{enc_desc} ! \
                             appsink name=sink sync=false emit-signals=false max-buffers=1 drop=false"
                        )
                    }
                }
            }
        };

        log::info!(
            "Starting zero-lookahead GPU host pipeline ({}, {width}x{height}@{fps}):\n  {pipeline_str}",
            codec.name()
        );

        #[cfg(target_os = "linux")]
        let va_slot = crate::va_live::DeckSlot::new();
        let element = gst::parse::launch(&pipeline_str)
            .with_context(|| format!("Failed to construct video pipeline: {pipeline_str}"))?;
        // pipewiresrc now owns the fd and will close it when the element is finalized.
        #[cfg(target_os = "linux")]
        if let Some(fd) = owned_pw_fd.take() {
            let _ = fd.into_raw_fd();
        }
        let pipeline = element
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow::anyhow!("Parsed element is not a gst::Pipeline"))?;

        // Set waiting text via GObject property so titles containing quotes or `!` cannot alter the pipeline.
        if let Some(text) = waiting_text.as_deref()
            && let Some(overlay) = pipeline.by_name("wait_text")
        {
            overlay.set_property("text", text);
        }

        let encoder = pipeline
            .by_name("enc")
            .context("Encoder element 'enc' missing from pipeline")?;
        // The thread feeding this encoder may have fed a browser's before (threads come from a pool): it is the
        // Deck's now, so `va_live` retargets this one.
        #[cfg(target_os = "linux")]
        if let Some(pad) = encoder.static_pad("sink") {
            pad.add_probe(gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_DOWNSTREAM, move |_, _| {
                crate::va_live::set_thread_encoder(va_slot.0);
                gst::PadProbeReturn::Ok
            });
        }
        let sink = pipeline
            .by_name("sink")
            .context("Sink element 'sink' missing from pipeline")?
            .downcast::<gst_app::AppSink>()
            .map_err(|_| anyhow::anyhow!("'sink' is not AppSink"))?;

        let started_at = Instant::now();
        let last_encoded_elapsed_ms = Arc::new(AtomicU64::new(0));
        let last_held_back_elapsed_ms = Arc::new(AtomicU64::new(0));
        let frames_encoded = Arc::new(AtomicU64::new(0));
        let pipeline_failed = Arc::new(AtomicBool::new(false));
        let stop_bus = Arc::new(AtomicBool::new(false));

        let delays = Arc::new(Mutex::new(HostDelays::default()));
        // In the capture's own thread, ahead of the queue: a busy encoder does not hold this one up.
        if let Some(pad) = pipeline.by_name("captured").and_then(|q| q.static_pad("sink")) {
            let delays = Arc::clone(&delays);
            pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                let d = &mut *delays.lock().unwrap();
                HostDelays::since(&mut d.last_capture, Instant::now(), &mut d.worst.capture);
                gst::PadProbeReturn::Ok
            });
        }

        // Turned away before conversion, so a skipped frame costs no GPU work either.
        let gate = match pipeline.by_name("post").and_then(|post| post.static_pad("sink")) {
            Some(pad) => {
                let gate = Arc::new(Mutex::new(RateGate::new(fps)));
                let gate_probe = Arc::clone(&gate);
                // Other sources allocate per frame, so the same address there means nothing.
                let repeats_share_memory = source.is_pipewire();
                let previous = AtomicUsize::new(0);
                let delays = Arc::clone(&delays);
                let abr_probe = Arc::clone(&abr);
                let tx_probe = frame_tx.clone();
                let last_held_probe = Arc::clone(&last_held_back_elapsed_ms);
                pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                    let now = Instant::now();
                    let memory = info
                        .buffer()
                        .filter(|b| b.n_memory() > 0)
                        .map_or(0, |b| b.peek_memory(0).as_ptr() as usize);
                    let is_repeat =
                        previous.swap(memory, Ordering::Relaxed) == memory && memory != 0 && repeats_share_memory;
                    // Unwanted keepalive repeats are not backpressure drops: drop them quietly before touching
                    // `held_back` or `note_held_back`.
                    if is_repeat && !gate_probe.lock().unwrap().wants_repeat(now) {
                        return gst::PadProbeReturn::Drop;
                    }
                    // While the link is backed up, skip the frame here rather than after conversion: no GPU work,
                    // and nothing enters `entered_gpu` that the encoder will never pop.
                    if tx_probe.is_backed_up() || !abr_probe.lock().unwrap().may_encode(now) {
                        last_held_probe.store(
                            now.saturating_duration_since(started_at).as_millis() as u64,
                            Ordering::Relaxed,
                        );
                        gate_probe.lock().unwrap().note_held_back(now, is_repeat);
                        let d = &mut *delays.lock().unwrap();
                        d.worst.held_back += 1;
                        if !is_repeat {
                            HostDelays::since(&mut d.last_new_picture, now, &mut d.worst.new_picture);
                        }
                        log::trace!(
                            "{:.2} capture: repeat={is_repeat} held back",
                            now.saturating_duration_since(started_at).as_secs_f64() * 1000.0
                        );
                        return gst::PadProbeReturn::Drop;
                    }
                    let admitted = gate_probe.lock().unwrap().admit(now, is_repeat);
                    let d = &mut *delays.lock().unwrap();
                    if !is_repeat {
                        HostDelays::since(&mut d.last_new_picture, now, &mut d.worst.new_picture);
                    }
                    if admitted {
                        if d.entered_gpu.len() >= 16 {
                            d.entered_gpu.pop_front();
                        }
                        d.entered_gpu.push_back(now);
                    }
                    log::trace!(
                        "{:.2} capture: repeat={is_repeat} admitted={admitted}",
                        now.saturating_duration_since(started_at).as_secs_f64() * 1000.0
                    );
                    if admitted {
                        gst::PadProbeReturn::Ok
                    } else {
                        gst::PadProbeReturn::Drop
                    }
                });
                Some(gate)
            }
            None => None,
        };

        // Skip captured frames while the link is backed up. Dropping them before the encoder keeps the
        // reference chain intact, so playback resumes without a keyframe. With `post` present the gate's probe
        // already does this, ahead of the GPU.
        if gate.is_none() {
            let last_held_probe = Arc::clone(&last_held_back_elapsed_ms);
            let tx_probe = frame_tx.clone();
            let delays_probe = Arc::clone(&delays);
            encoder
                .static_pad("sink")
                .context("Encoder has no sink pad")?
                .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                    let now = Instant::now();
                    if !tx_probe.is_backed_up() && abr.lock().unwrap().may_encode(now) {
                        gst::PadProbeReturn::Ok
                    } else {
                        last_held_probe.store(
                            now.saturating_duration_since(started_at).as_millis() as u64,
                            Ordering::Relaxed,
                        );
                        let d = &mut *delays_probe.lock().unwrap();
                        d.entered_gpu.pop_front();
                        d.worst.held_back += 1;
                        gst::PadProbeReturn::Drop
                    }
                });
        }

        let delays_cb = Arc::clone(&delays);
        let last_enc_cb = Arc::clone(&last_encoded_elapsed_ms);
        let frames_cb = Arc::clone(&frames_encoded);

        sink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |appsink| {
                    let sample = appsink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
                    let is_keyframe = !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT);
                    let map = buffer.map_readable().map_err(|_| gst::FlowError::Error)?;
                    last_enc_cb.store(started_at.elapsed().as_millis() as u64, Ordering::Relaxed);
                    frames_cb.fetch_add(1, Ordering::Relaxed);
                    {
                        let d = &mut *delays_cb.lock().unwrap();
                        if let Some(t) = d.entered_gpu.pop_front() {
                            d.worst.gpu = d.worst.gpu.max(t.elapsed());
                        }
                    }

                    frame_tx.send(&frame_id_counter, map.as_slice().to_vec(), is_keyframe);
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );

        if let Err(e) = pipeline.set_state(gst::State::Playing) {
            // Elements that already reached PAUSED hold the capture and the VA context until set back to NULL.
            let _ = pipeline.set_state(gst::State::Null);
            return Err(e).context("Failed to set video encoder pipeline to PLAYING");
        }

        let mut bus_thread = None;
        if let Some(bus) = pipeline.bus() {
            if let Some(msg) = bus.timed_pop_filtered(
                gst::ClockTime::from_mseconds(5),
                &[gst::MessageType::Error, gst::MessageType::Eos],
            ) {
                match msg.view() {
                    gst::MessageView::Error(err) => {
                        let _ = pipeline.set_state(gst::State::Null);
                        bail!(
                            "Video pipeline failed to start: {} ({:?})",
                            err.error(),
                            err.debug()
                        );
                    }
                    gst::MessageView::Eos(_) => {
                        let _ = pipeline.set_state(gst::State::Null);
                        bail!("Video pipeline reached EOS immediately on startup");
                    }
                    _ => {}
                }
            }
            let bus_clone = bus.clone();
            let failed_bus = Arc::clone(&pipeline_failed);
            let stop_c = Arc::clone(&stop_bus);
            bus_thread = std::thread::Builder::new()
                .name("ds-enc-bus".into())
                .spawn(move || {
                    while !stop_c.load(Ordering::Relaxed) {
                        let Some(msg) = bus_clone.timed_pop(gst::ClockTime::from_mseconds(100)) else {
                            continue;
                        };
                        match msg.view() {
                            gst::MessageView::Error(err) => {
                                log::error!(
                                    "Host video pipeline error from {:?}: {} ({:?}) — triggering instant self-heal!",
                                    err.src().map(|s| s.path_string()),
                                    err.error(),
                                    err.debug()
                                );
                                failed_bus.store(true, Ordering::Relaxed);
                                break;
                            }
                            gst::MessageView::Warning(w) => {
                                log::warn!("Host video pipeline warning: {}", w.error());
                            }
                            gst::MessageView::Eos(_) => {
                                log::warn!("Host video pipeline EOS — triggering instant self-heal!");
                                failed_bus.store(true, Ordering::Relaxed);
                                break;
                            }
                            _ => {}
                        }
                    }
                })
                .ok();
        }

        Ok(Self {
            #[cfg(target_os = "linux")]
            va_slot,
            delays,
            gate,
            pipeline,
            encoder,
            codec,
            last_bitrate_kbps: initial_bitrate_kbps,
            last_rate_update: Instant::now(),
            last_keyframe_req: None,
            pipeline_failed,
            stop_bus,
            bus_thread,
            started_at,
            last_encoded_elapsed_ms,
            last_held_back_elapsed_ms,
            frames_encoded,
        })
    }

    /// Before negotiating Main10, give asynchronous format/driver errors a chance to surface.
    /// A quiet capture alone is inconclusive (a static desktop might not deliver a frame).
    pub fn check_main10_startup(self) -> Result<Self> {
        let deadline = Instant::now() + Duration::from_millis(145);
        while self.frames_encoded.load(Ordering::Relaxed) == 0 {
            if self.pipeline_failed.load(Ordering::Relaxed) {
                bail!("Main10 pipeline failed before producing its first frame");
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            std::thread::sleep(remaining.min(Duration::from_millis(2)));
        }
        Ok(self)
    }

    /// New pictures per second the capture delivers; 0 if this pipeline cannot tell.
    pub fn game_fps(&self) -> u8 {
        self.gate.as_ref().map_or(0, |g| g.lock().unwrap().game_fps(Instant::now()))
    }

    /// The worst delays since the last call.
    pub fn take_worst_delays(&self) -> WorstDelays {
        std::mem::take(&mut self.delays.lock().unwrap().worst)
    }

    /// Returns true if the GStreamer video pipeline hit an error/EOS or stalled for >1.5s!
    pub fn needs_restart(&self) -> bool {
        if self.pipeline_failed.load(Ordering::Relaxed) {
            return true;
        }
        let now_ms = self.started_at.elapsed().as_millis() as u64;
        if now_ms < 2_000 {
            return false; // startup grace period
        }
        let last_activity_ms = self
            .last_encoded_elapsed_ms
            .load(Ordering::Relaxed)
            .max(self.last_held_back_elapsed_ms.load(Ordering::Relaxed));
        let frames = self.frames_encoded.load(Ordering::Relaxed);
        if frames == 0 {
            now_ms > 2_500 && now_ms.saturating_sub(last_activity_ms) > 1_500
        } else {
            now_ms.saturating_sub(last_activity_ms) > 1_500
        }
    }

    /// Retargets the encoder. On VA-API this is free (no keyframe, see `va_live`), so it follows every ABR
    /// decision. Elsewhere each change costs an IDR, so small steps are coalesced.
    pub fn update_rate(&mut self, bitrate_kbps: u32) {
        // The encoder divides its bitrate by the nominal frame rate; a 60 fps game would only get two thirds.
        let scale = self
            .gate
            .as_ref()
            .map_or(1.0, |g| g.lock().unwrap().bits_per_frame_scale());
        let scaled_kbps = (f64::from(bitrate_kbps) * scale) as u32;
        let diff = scaled_kbps.abs_diff(self.last_bitrate_kbps);
        #[cfg(target_os = "linux")]
        if diff * 100 >= self.last_bitrate_kbps && crate::va_live::set_bitrate_of(self.va_slot.0, scaled_kbps) {
            self.last_bitrate_kbps = scaled_kbps;
            self.last_rate_update = Instant::now();
            return;
        }

        let elapsed = self.last_rate_update.elapsed();
        let pct = (diff as f32) / (self.last_bitrate_kbps.max(1) as f32);
        let apply = if scaled_kbps < self.last_bitrate_kbps {
            (pct >= 0.18 && elapsed >= Duration::from_millis(180))
                || ((pct >= 0.10 || diff >= 1_500) && elapsed >= Duration::from_millis(320))
        } else {
            (pct >= 0.14 || diff >= 3_000) && elapsed >= Duration::from_millis(1_400)
        };
        if apply {
            self.apply_rate(scaled_kbps);
        }
    }

    /// Applies a bitrate immediately, whatever it costs (used for explicit user cap changes).
    pub fn force_update_rate(&mut self, bitrate_kbps: u32) {
        let scale = self
            .gate
            .as_ref()
            .map_or(1.0, |g| g.lock().unwrap().bits_per_frame_scale());
        let scaled_kbps = (f64::from(bitrate_kbps) * scale) as u32;
        self.apply_rate(scaled_kbps);
    }

    fn apply_rate(&mut self, bitrate_kbps: u32) {
        if bitrate_kbps == self.last_bitrate_kbps {
            return;
        }
        #[cfg(target_os = "linux")]
        let live = crate::va_live::set_bitrate_of(self.va_slot.0, bitrate_kbps);
        #[cfg(not(target_os = "linux"))]
        let live = false;
        if !live {
            self.encoder.set_property("bitrate", bitrate_kbps);
            log::debug!("{} bitrate={bitrate_kbps} kbps (encoder restart)", self.codec.name());
        }
        self.last_bitrate_kbps = bitrate_kbps;
        self.last_rate_update = Instant::now();
    }

    /// Cleanly tears down the current GStreamer pipeline (used before self-heal restart).
    pub fn stop(&self) {
        self.pipeline_failed.store(true, Ordering::Relaxed);
        self.stop_bus.store(true, Ordering::Relaxed);
        let _ = self.pipeline.set_state(gst::State::Null);
    }

    /// Requests an immediate IDR/keyframe from the hardware encoder (PLI),
    /// rate-limited to >=260ms so lossy Wi-Fi never triggers back-to-back IDR keyframe storms.
    /// Returns `true` when a keyframe request was actually emitted.
    pub fn request_keyframe(&mut self) -> bool {
        self.request_keyframe_with_cooldown(Duration::from_millis(260))
    }

    /// RTT-scaled keyframe request for remote WAN sessions so a 200 ms round trip cannot trigger
    /// duplicate back-to-back IDRs while the first one is still in flight.
    pub fn request_keyframe_with_rtt(&mut self, rtt_ms: f32) -> bool {
        let cooldown_ms = (rtt_ms * 1.5 + 120.0).clamp(150.0, 600.0) as u64;
        self.request_keyframe_with_cooldown(Duration::from_millis(cooldown_ms))
    }

    fn request_keyframe_with_cooldown(&mut self, cooldown: Duration) -> bool {
        if self.last_keyframe_req.is_some_and(|t| t.elapsed() < cooldown) {
            return false;
        }
        self.last_keyframe_req = Some(Instant::now());
        Self::send_keyframe_request(self.encoder.static_pad("src"))
    }

    /// Capture the pad so a new pipeline's first keyframe request can run outside the UDP loop.
    pub(crate) fn keyframe_request(&mut self) -> impl FnOnce() + Send + 'static {
        self.last_keyframe_req = Some(Instant::now());
        let pad = self.encoder.static_pad("src");
        move || {
            Self::send_keyframe_request(pad);
        }
    }

    fn send_keyframe_request(pad: Option<gst::Pad>) -> bool {
        let Some(src_pad) = pad else { return false };
        let ev = gst_video::UpstreamForceKeyUnitEvent::builder()
            .all_headers(true)
            .build();
        let ok = src_pad.send_event(ev);
        log::debug!("Requested immediate keyframe (PLI): sent={ok}");
        ok
    }
}

impl Drop for VideoEncoder {
    fn drop(&mut self) {
        self.stop_bus.store(true, Ordering::Relaxed);
        // The va_slot field drops after this shutdown, once streaming callbacks have stopped.
        let _ = self.pipeline.set_state(gst::State::Null);
        if let Some(handle) = self.bus_thread.take() {
            let _ = handle.join();
        }
    }
}

/// Auto-selects the fastest available Windows GPU hardware encoder (AMD AMF -> NVIDIA NVENC -> Intel QSV -> Media Foundation).
#[cfg(target_os = "windows")]
fn build_windows_encoder_desc(codec: VideoCodec, bitrate_kbps: u32, key_int: u32) -> Result<String> {
    match codec {
        VideoCodec::Hevc | VideoCodec::Hevc10 => {
            if has_element("amfh265enc") {
                Ok(format!(
                    "amfh265enc name=enc usage=ultra-low-latency rate-control=cbr bitrate={bitrate_kbps} gop-size={key_int} ! h265parse config-interval=-1 ! video/x-h265,stream-format=byte-stream,alignment=au"
                ))
            } else if has_element("nvd3d11h265enc") {
                Ok(format!(
                    "nvd3d11h265enc name=enc rc-mode=cbr bitrate={bitrate_kbps} gop-size={key_int} bframes=0 zerolatency=true preset=low-latency-hq ! h265parse config-interval=-1 ! video/x-h265,stream-format=byte-stream,alignment=au"
                ))
            } else if has_element("nvh265enc") {
                Ok(format!(
                    "nvh265enc name=enc rc-mode=cbr bitrate={bitrate_kbps} gop-size={key_int} zerolatency=true preset=low-latency-hq ! h265parse config-interval=-1 ! video/x-h265,stream-format=byte-stream,alignment=au"
                ))
            } else if has_element("qsvh265enc") {
                Ok(format!(
                    "qsvh265enc name=enc rate-control=cbr bitrate={bitrate_kbps} gop-size={key_int} b-frames=0 low-latency=true ! h265parse config-interval=-1 ! video/x-h265,stream-format=byte-stream,alignment=au"
                ))
            } else if has_element("mfh265enc") && codec == VideoCodec::Hevc {
                Ok(format!(
                    "mfh265enc name=enc rc-mode=cbr bitrate={bitrate_kbps} gop-size={key_int} low-latency=true ! h265parse config-interval=-1 ! video/x-h265,stream-format=byte-stream,alignment=au"
                ))
            } else {
                bail!("No Windows hardware HEVC encoder found (need amfh265enc / nvd3d11h265enc / qsvh265enc / mfh265enc)")
            }
        }
        VideoCodec::Av1 => {
            if has_element("amfav1enc") {
                Ok(format!(
                    "amfav1enc name=enc usage=ultra-low-latency rate-control=cbr bitrate={bitrate_kbps} gop-size={key_int} ! av1parse ! video/x-av1,alignment=tu"
                ))
            } else if has_element("nvd3d11av1enc") {
                Ok(format!(
                    "nvd3d11av1enc name=enc rc-mode=cbr bitrate={bitrate_kbps} gop-size={key_int} zerolatency=true ! av1parse ! video/x-av1,alignment=tu"
                ))
            } else if has_element("qsvav1enc") {
                Ok(format!(
                    "qsvav1enc name=enc rate-control=cbr bitrate={bitrate_kbps} gop-size={key_int} low-latency=true ! av1parse ! video/x-av1,alignment=tu"
                ))
            } else {
                bail!("No Windows hardware AV1 encoder found (need amfav1enc / nvd3d11av1enc / qsvav1enc)")
            }
        }
        VideoCodec::H264 => {
            if has_element("amfh264enc") {
                Ok(format!(
                    "amfh264enc name=enc usage=ultra-low-latency rate-control=cbr bitrate={bitrate_kbps} gop-size={key_int} ! h264parse config-interval=-1 ! video/x-h264,stream-format=byte-stream,alignment=au"
                ))
            } else if has_element("nvd3d11h264enc") {
                Ok(format!(
                    "nvd3d11h264enc name=enc rc-mode=cbr bitrate={bitrate_kbps} gop-size={key_int} bframes=0 zerolatency=true preset=low-latency-hq ! h264parse config-interval=-1 ! video/x-h264,stream-format=byte-stream,alignment=au"
                ))
            } else if has_element("qsvh264enc") {
                Ok(format!(
                    "qsvh264enc name=enc rate-control=cbr bitrate={bitrate_kbps} gop-size={key_int} b-frames=0 low-latency=true ! h264parse config-interval=-1 ! video/x-h264,stream-format=byte-stream,alignment=au"
                ))
            } else if has_element("mfh264enc") {
                Ok(format!(
                    "mfh264enc name=enc rc-mode=cbr bitrate={bitrate_kbps} gop-size={key_int} low-latency=true ! h264parse config-interval=-1 ! video/x-h264,stream-format=byte-stream,alignment=au"
                ))
            } else {
                bail!("No Windows hardware H.264 encoder found")
            }
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn replacement_frames_begin_at_a_keyframe_after_activation() {
        let (old, receiver) = frame_channel();
        let staged = old.staged();
        let counter = std::sync::atomic::AtomicU32::new(1);
        staged.send(&counter, vec![0], true);
        old.send(&counter, vec![1], true);
        staged.activate();
        old.send(&counter, vec![0], true);
        staged.send(&counter, vec![0], false);
        staged.send(&counter, vec![2], true);
        staged.send(&counter, vec![3], false);

        for expected in 1..=3 {
            let frame = receiver.recv_timeout(Duration::ZERO).unwrap();
            assert_eq!(frame.frame_id, u32::from(expected));
            assert_eq!(frame.data, [expected]);
            assert_eq!(frame.is_keyframe, expected != 3);
        }
        assert!(matches!(receiver.recv_timeout(Duration::ZERO), Err(RecvTimeoutError::Timeout)));
    }

    #[test]
    fn waiting_app_pipeline_handles_special_characters_safely() {
        let _ = gst::init();
        let src = VideoSource::WaitingApp {
            title: "Game's \"Special\" ! Title \\ 100%".into(),
            detail: "Waiting for window — desktop hidden".into(),
        };
        let (tx, _rx) = frame_channel();
        let counter = Arc::new(std::sync::atomic::AtomicU32::new(1));
        let abr = Arc::new(Mutex::new(AbrController::new(6_000, 2_500, 20_000, 30)));
        if has_element("vah264enc") {
            let enc = VideoEncoder::start(&src, VideoCodec::H264, 1280, 720, 30, 6_000, tx, counter, abr);
            assert!(enc.is_ok(), "WaitingApp pipeline failed: {:?}", enc.err());
        }
    }
}
