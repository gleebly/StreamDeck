use crate::gl_video::Planes;
#[cfg(target_os = "linux")]
use crate::gl_video::{DmaPicture, DmaPlane};
use crate::net::{FrameMeta, TelemetryStats};
use anyhow::{Context, Result, bail};
use streamdeck_proto::packet::VideoCodec;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use gstreamer_video::VideoFrameExt;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// What the renderer can take, best last.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameOutput {
    Nv12,
    /// P010 for 10-bit streams, NV12 otherwise.
    TenBit,
    /// The decoder's GPU surface itself.
    DmaBuf,
}

/// A decoded picture (NV12 or P010), still in the decoder's own buffer.
pub struct DecodedFrame {
    sample: gst::Sample,
    /// `None` for DMABuf frames, which the CPU cannot read.
    info: Option<gst_video::VideoInfo>,
    pub width: u32,
    pub height: u32,
    pub meta: Option<FrameMeta>,
}

impl DecodedFrame {
    #[cfg(target_os = "linux")]
    pub fn is_dmabuf(&self) -> bool {
        self.info.is_none()
    }

    /// Describes the GPU surface. The file descriptors stay valid for as long as this frame does.
    #[cfg(target_os = "linux")]
    pub fn dma_picture(&self) -> Option<DmaPicture> {
        use gstreamer_allocators::DmaBufMemory;
        let buffer = self.sample.buffer()?;
        let layout = buffer.meta::<gst_video::VideoMeta>()?;
        // "P010:0x0200000020801b04"; linear formats come without a modifier.
        let drm = self.sample.caps()?.structure(0)?.get::<String>("drm-format").ok()?;
        let (fourcc, modifier) = drm.split_once(':').unwrap_or((&drm, "0x0"));
        let modifier = u64::from_str_radix(modifier.trim_start_matches("0x"), 16).ok()?;
        let ten_bit = match fourcc {
            "P010" => true,
            "NV12" => false,
            _ => return None,
        };
        let plane = |i: usize| {
            let at = *layout.offset().get(i)?;
            let (memories, skip) = buffer.find_memory(at..at + 1)?;
            let memory = buffer.peek_memory(memories.start);
            let stride = usize::try_from(*layout.stride().get(i)?).ok()?;
            Some(DmaPlane {
                fd: memory.downcast_memory_ref::<DmaBufMemory>()?.fd(),
                offset: memory.offset() + skip,
                stride,
            })
        };
        let planes = [plane(0)?, plane(1)?];
        Some(DmaPicture { width: self.width, height: self.height, ten_bit, modifier, planes })
    }

    /// Maps the picture for reading without copying it.
    pub fn with_planes<R>(&self, f: impl FnOnce(&Planes) -> R) -> Option<R> {
        let buffer = self.sample.buffer()?;
        let info = self.info.as_ref()?;
        let vframe = gst_video::VideoFrameRef::from_buffer_ref_readable(buffer, info).ok()?;
        let y_stride = usize::try_from(*vframe.plane_stride().first()?).ok()?;
        let uv_stride = usize::try_from(*vframe.plane_stride().get(1)?).ok()?;
        Some(f(&Planes {
            width: self.width,
            height: self.height,
            ten_bit: info.format() == gst_video::VideoFormat::P01010le,
            y: vframe.plane_data(0).ok()?,
            y_stride,
            uv: vframe.plane_data(1).ok()?,
            uv_stride,
        }))
    }
}

/// Zero-buffer latest-frame mailbox: ALWAYS drops stale unrendered frames and delivers the absolute
/// newest decoded frame to SDL2 with <0.05ms wakeup latency!
pub struct FrameMailbox {
    slot: Mutex<Option<DecodedFrame>>,
    cv: Condvar,
    /// The decoder fell behind and lost encoded frames: the pictures after them lack their references until the next
    /// keyframe.
    needs_keyframe: AtomicBool,
}

impl FrameMailbox {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            slot: Mutex::new(None),
            cv: Condvar::new(),
            needs_keyframe: AtomicBool::new(false),
        })
    }

    /// True from when the decoder dropped encoded frames until a keyframe reaches it. The UI asks the host for one,
    /// again if need be: a request can get lost.
    pub fn needs_keyframe(&self) -> bool {
        self.needs_keyframe.load(Ordering::Relaxed)
    }

    pub fn publish(&self, frame: DecodedFrame) {
        let mut guard = self.slot.lock().unwrap();
        *guard = Some(frame);
        self.cv.notify_one();
    }

    pub fn take_timeout(&self, timeout: Duration) -> Option<DecodedFrame> {
        let mut guard = self.slot.lock().unwrap();
        if let Some(f) = guard.take() {
            return Some(f);
        }
        let (mut guard, _) = self.cv.wait_timeout(guard, timeout).unwrap();
        guard.take()
    }
}

type PendingMeta = Arc<Mutex<(u64, VecDeque<(u64, FrameMeta)>)>>;

/// Encoded frames in front of a decoder that keeps up.
const QUEUED_INPUT: u64 = 2;
/// Frames that may wait at all: what the longest Wi-Fi gaps hold back and then deliver at once.
const MAX_QUEUED_INPUT: u64 = 48;
/// Time to work through such a burst. A hardware decoder drains a burst in ~20 ms, so 120 ms catches a truly
/// lagging decoder promptly without letting 400 ms of stale frames pile up.
const CATCH_UP_TIME: Duration = Duration::from_millis(120);

/// Arrival times for frames still waiting in appsrc.
#[derive(Default)]
struct InputBacklog {
    arrivals: VecDeque<Instant>,
}

impl InputBacklog {
    fn reconcile(&mut self, queued: u64) {
        // The decoder and the downstream-leaky queue both remove frames from the front.
        let consumed = self.arrivals.len().saturating_sub(queued as usize);
        self.arrivals.drain(..consumed);
    }

    fn expired(&self, now: Instant) -> bool {
        self.arrivals.front().is_some_and(|&oldest| now.saturating_duration_since(oldest) >= CATCH_UP_TIME)
    }
}

/// The decoder's appsrc with a bounded queue that drops its oldest frames.
struct BoundedInput {
    backlog: InputBacklog,
    mailbox: Arc<FrameMailbox>,
}

impl BoundedInput {
    /// `None` on older GStreamer builds, whose appsrc cannot drop frames.
    fn new(appsrc: &gst_app::AppSrc, mailbox: Arc<FrameMailbox>) -> Option<Self> {
        let needed = ["max-buffers", "leaky-type", "current-level-buffers"];
        if !needed.iter().all(|p| appsrc.find_property(p).is_some()) {
            return None;
        }
        // One keyframe can exceed the 200 kB default, which would drop it as well: count frames only.
        appsrc.set_property("max-bytes", 0u64);
        appsrc.set_property("max-buffers", MAX_QUEUED_INPUT);
        appsrc.set_property_from_str("leaky-type", "downstream");
        // An empty GAP buffer can trigger appsrc's leaky queue without reaching the decoder.
        appsrc.static_pad("src")?.add_probe(gst::PadProbeType::BUFFER, |_, info| {
            if info.buffer().is_some_and(|buf| buf.size() == 0 && buf.flags().contains(gst::BufferFlags::GAP)) {
                gst::PadProbeReturn::Drop
            } else {
                gst::PadProbeReturn::Ok
            }
        })?;
        Some(Self { backlog: InputBacklog::default(), mailbox })
    }

    /// Queues a frame and returns how many frames were dropped that later ones still need.
    fn push(&mut self, appsrc: &gst_app::AppSrc, buf: gst::Buffer, keyframe: bool, now: Instant) -> u64 {
        let queued: u64 = appsrc.property("current-level-buffers");
        self.backlog.reconcile(queued);
        let limit = if queued >= QUEUED_INPUT && keyframe {
            1
        } else if queued >= QUEUED_INPUT && self.backlog.expired(now) {
            QUEUED_INPUT
        } else {
            MAX_QUEUED_INPUT
        };
        appsrc.set_property("max-buffers", limit);
        if appsrc.push_buffer(buf).is_err() {
            return 0;
        }
        self.backlog.arrivals.push_back(now);
        self.backlog.reconcile(appsrc.property("current-level-buffers"));
        // Counted here because appsrc's own `dropped` is newer than the rest (GStreamer 1.28).
        let lost = if keyframe { 0 } else { (queued + 1).saturating_sub(limit) };
        if lost > 0 {
            self.request_keyframe(lost);
        } else if keyframe {
            self.mailbox.needs_keyframe.store(false, Ordering::Relaxed);
        }
        lost
    }

    fn poll_catch_up(&mut self, appsrc: &gst_app::AppSrc, now: Instant) {
        let queued = appsrc.property("current-level-buffers");
        self.backlog.reconcile(queued);
        if !self.backlog.expired(now) {
            return;
        }

        // Force appsrc to evict stale encoded frames even when the producer has stopped.
        let mut marker = gst::Buffer::new();
        marker.get_mut().unwrap().set_flags(gst::BufferFlags::GAP);
        appsrc.set_property("max-buffers", 1u64);
        let flushed = appsrc.push_buffer(marker).is_ok();
        appsrc.set_property("max-buffers", MAX_QUEUED_INPUT);
        if flushed {
            self.backlog.arrivals.clear();
            self.request_keyframe(queued);
        }
    }

    fn request_keyframe(&self, lost: u64) {
        log::warn!("The decoder fell behind: dropped {lost} queued frames; asking for a keyframe");
        self.mailbox.needs_keyframe.store(true, Ordering::Relaxed);
    }
}
/// Decoder surfaces held downstream at once in zero-copy mode: two being drawn (`in_use`), two waiting for their
/// time (`held_frames`), one in the mailbox and one in the appsink.
const DOWNSTREAM_SURFACES: u32 = 6;

/// The VA and D3D11 decoders hand out P010 themselves, so a 10-bit picture needs no conversion step after them.
fn direct_ten_bit_chain(chain: &str, output: FrameOutput) -> Option<&str> {
    if output == FrameOutput::Nv12 {
        return None;
    }
    chain
        .strip_suffix(" ! vapostproc qos=false")
        .or_else(|| chain.strip_suffix(" ! d3d11convert ! d3d11download"))
        .or_else(|| chain.strip_suffix(" ! d3d11convert"))
}

fn output_stage(
    decode_chain: &str,
    direct: bool,
    dmabuf: bool,
    native_nv12: bool,
    has_d3d11download: bool,
    has_videoconvert: bool,
) -> &'static str {
    let needs_d3d11_download =
        decode_chain.contains("d3d11") && !decode_chain.ends_with("d3d11download") && has_d3d11download;
    if dmabuf {
        "video/x-raw(memory:DMABuf),format=DMA_DRM"
    } else if direct {
        if needs_d3d11_download {
            "d3d11download ! video/x-raw,format=P010_10LE"
        } else {
            "video/x-raw,format=P010_10LE"
        }
    } else if native_nv12 {
        if needs_d3d11_download {
            "d3d11download ! video/x-raw,format=NV12"
        } else {
            "video/x-raw,format=NV12"
        }
    } else if has_videoconvert {
        "videoconvert ! video/x-raw,format=NV12"
    } else {
        "video/x-raw,format=NV12"
    }
}

pub struct VideoDecoder {
    pipeline: gst::Pipeline,
    appsrc: gst_app::AppSrc,
    codec: VideoCodec,
    expected_size: Arc<Mutex<(u32, u32)>>,
    decode_epoch: Instant,
    /// (last_pts_ns, PTS -> metadata for frames currently inside the decoder).
    pending: PendingMeta,
    /// `None` when this GStreamer's appsrc cannot drop frames.
    input: Option<Arc<Mutex<BoundedInput>>>,
    stop_bus: Arc<std::sync::atomic::AtomicBool>,
    bus_thread: Option<std::thread::JoinHandle<()>>,
}

fn has_element(name: &str) -> bool {
    gst::ElementFactory::find(name).is_some()
}

/// Checks if `vah265dec` advertises `main-10` hardware decode AND `vapostproc` is available
/// for zero-copy GPU P010_10LE -> NV12 conversion!
fn supports_hevc_main10_va() -> bool {
    if !has_element("vapostproc") {
        return false;
    }
    let Some(factory) = gst::ElementFactory::find("vah265dec") else {
        return false;
    };
    for tpl in factory.static_pad_templates() {
        if tpl.direction() == gst::PadDirection::Sink {
            let caps_str = tpl.caps().to_string();
            if caps_str.contains("main-10") {
                return true;
            }
        }
    }
    false
}

fn supports_hevc_main10_d3d11() -> bool {
    if !has_element("d3d11convert") || !has_element("d3d11download") {
        return false;
    }
    let Some(factory) = gst::ElementFactory::find("d3d11h265dec") else {
        return false;
    };
    for tpl in factory.static_pad_templates() {
        if tpl.direction() == gst::PadDirection::Sink {
            let caps_str = tpl.caps().to_string();
            if caps_str.contains("main-10") {
                return true;
            }
        }
    }
    false
}

fn find_decoder_chain(codec: VideoCodec) -> Option<(&'static str, &'static str, bool)> {
    // Third bool = outputs NV12 natively on GPU (skip CPU videoconvert!)
    match codec {
        VideoCodec::Hevc10 => {
            let caps = "video/x-h265,stream-format=byte-stream,alignment=au";
            if supports_hevc_main10_d3d11() {
                return Some(if has_element("h265parse") {
                    (caps, "h265parse ! d3d11h265dec ! d3d11convert ! d3d11download", true)
                } else {
                    (caps, "d3d11h265dec ! d3d11convert ! d3d11download", true)
                });
            }
            if !supports_hevc_main10_va() {
                return None;
            }
            if has_element("h265parse") {
                Some((
                    caps,
                    "h265parse ! vah265dec discard-corrupted-frames=true ! vapostproc qos=false",
                    true,
                ))
            } else {
                Some((
                    caps,
                    "vah265dec discard-corrupted-frames=true ! vapostproc qos=false",
                    true,
                ))
            }
        }
        VideoCodec::Av1 => {
            let caps = "video/x-av1,alignment=tu";
            if has_element("av1parse") {
                for (dec, chain, native_nv12) in [
                    ("d3d11av1dec", "av1parse ! d3d11av1dec", true),
                    ("vaav1dec", "av1parse ! vaav1dec discard-corrupted-frames=true", true),
                    ("vaapiav1dec", "av1parse ! vaapiav1dec", true),
                    ("vulkanav1dec", "av1parse ! vulkanav1dec", true),
                    ("dav1ddec", "av1parse ! dav1ddec max-frame-delay=1", false),
                    ("avdec_av1", "av1parse ! avdec_av1", false),
                ] {
                    if has_element(dec) {
                        return Some((caps, chain, native_nv12));
                    }
                }
            }
            for (dec, chain, native_nv12) in [
                ("d3d11av1dec", "d3d11av1dec", true),
                ("vaav1dec", "vaav1dec discard-corrupted-frames=true", true),
                ("dav1ddec", "dav1ddec max-frame-delay=1", false),
                ("avdec_av1", "avdec_av1", false),
            ] {
                if has_element(dec) {
                    return Some((caps, chain, native_nv12));
                }
            }
            None
        }
        VideoCodec::Hevc => {
            let caps = "video/x-h265,stream-format=byte-stream,alignment=au";
            if has_element("h265parse") {
                for (dec, chain, native_nv12) in [
                    ("d3d11h265dec", "h265parse ! d3d11h265dec", true),
                    ("mfh265dec", "h265parse ! mfh265dec", true),
                    ("vah265dec", "h265parse ! vah265dec discard-corrupted-frames=true", true),
                    ("vaapih265dec", "h265parse ! vaapih265dec", true),
                    ("vulkanh265dec", "h265parse ! vulkanh265dec", true),
                    ("avdec_h265", "h265parse ! avdec_h265 thread-type=slice", false),
                ] {
                    if has_element(dec) {
                        return Some((caps, chain, native_nv12));
                    }
                }
            }
            for (dec, chain, native_nv12) in [
                ("d3d11h265dec", "d3d11h265dec", true),
                ("mfh265dec", "mfh265dec", true),
                ("vah265dec", "vah265dec discard-corrupted-frames=true", true),
                ("vaapih265dec", "vaapih265dec", true),
                ("avdec_h265", "avdec_h265 thread-type=slice", false),
            ] {
                if has_element(dec) {
                    return Some((caps, chain, native_nv12));
                }
            }
            None
        }
        VideoCodec::H264 => {
            let caps = "video/x-h264,stream-format=byte-stream,alignment=au";
            if has_element("h264parse") {
                for (dec, chain, native_nv12) in [
                    ("d3d11h264dec", "h264parse ! d3d11h264dec", true),
                    ("mfh264dec", "h264parse ! mfh264dec", true),
                    ("vah264dec", "h264parse ! vah264dec discard-corrupted-frames=true compliance=flexible", true),
                    ("vaapih264dec", "h264parse ! vaapih264dec", true),
                    ("vulkanh264dec", "h264parse ! vulkanh264dec", true),
                    ("avdec_h264", "h264parse ! avdec_h264 thread-type=slice", false),
                ] {
                    if has_element(dec) {
                        return Some((caps, chain, native_nv12));
                    }
                }
            }
            for (dec, chain, native_nv12) in [
                ("d3d11h264dec", "d3d11h264dec", true),
                ("mfh264dec", "mfh264dec", true),
                ("vah264dec", "vah264dec discard-corrupted-frames=true compliance=flexible", true),
                ("vaapih264dec", "vaapih264dec", true),
                ("avdec_h264", "avdec_h264 thread-type=slice", false),
            ] {
                if has_element(dec) {
                    return Some((caps, chain, native_nv12));
                }
            }
            None
        }
    }
}

pub fn pick_supported_codec(preferred: VideoCodec) -> VideoCodec {
    let order = match preferred {
        VideoCodec::Hevc10 => [VideoCodec::Hevc10, VideoCodec::Hevc, VideoCodec::Av1, VideoCodec::H264],
        VideoCodec::Av1 => [VideoCodec::Av1, VideoCodec::Hevc10, VideoCodec::Hevc, VideoCodec::H264],
        VideoCodec::Hevc => [VideoCodec::Hevc, VideoCodec::Hevc10, VideoCodec::Av1, VideoCodec::H264],
        VideoCodec::H264 => [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Hevc10, VideoCodec::Av1],
    };
    for c in order {
        if let Some((_, chain, native_nv12)) = find_decoder_chain(c) {
            if c != preferred {
                log::warn!(
                    "Requested codec {} has no local GStreamer decoder; falling back to {} ({chain})",
                    preferred.name(),
                    c.name()
                );
            } else {
                log::info!(
                    "Selected local decoder chain for {}: {chain} (native_nv12={native_nv12})",
                    c.name()
                );
            }
            return c;
        }
    }
    log::warn!(
        "No explicit VA-API/libav decoder found for HEVC10/AV1/HEVC/H264; will try decodebin for {}",
        preferred.name()
    );
    preferred
}

impl VideoDecoder {
    pub fn start(
        codec: VideoCodec,
        output: FrameOutput,
        mailbox: Arc<FrameMailbox>,
        stats: Arc<Mutex<TelemetryStats>>,
    ) -> Result<Self> {
        let (caps_str, decode_chain, native_nv12) = match find_decoder_chain(codec) {
            Some(x) => x,
            None => {
                let caps = match codec {
                    VideoCodec::Av1 => "video/x-av1,alignment=tu",
                    VideoCodec::Hevc | VideoCodec::Hevc10 => {
                        "video/x-h265,stream-format=byte-stream,alignment=au"
                    }
                    VideoCodec::H264 => "video/x-h264,stream-format=byte-stream,alignment=au",
                };
                let fb = if has_element("decodebin3") {
                    "decodebin3"
                } else {
                    "decodebin"
                };
                (caps, fb, false)
            }
        };

        let direct = direct_ten_bit_chain(decode_chain, output);
        let dmabuf = output == FrameOutput::DmaBuf
            && (decode_chain.contains("vah26") || decode_chain.contains("vaav1"));
        let decode_chain = direct.unwrap_or(decode_chain);
        let post = output_stage(
            decode_chain,
            direct.is_some(),
            dmabuf,
            native_nv12,
            has_element("d3d11download"),
            has_element("videoconvert"),
        );

        // `do-timestamp=false` preserves our exact per-frame monotonic nanosecond PTS for exact decode_ms!
        // `enable-last-sample=false async=false` keeps GstBaseSink from holding an extra DMABuf surface reference.
        let pipeline_str = format!(
            "appsrc name=src is-live=true emit-signals=false format=time do-timestamp=false caps=\"{caps_str}\" ! \
             {decode_chain} ! {post} ! \
             appsink name=sink sync=false async=false enable-last-sample=false emit-signals=false max-buffers=1 drop=true"
        );

        log::info!(
            "Starting zero-copy client video decoder ({}):\n  {pipeline_str}",
            codec.name()
        );

        let element = gst::parse::launch(&pipeline_str)
            .with_context(|| format!("Failed to construct decoder pipeline: {pipeline_str}"))?;
        let pipeline = element
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow::anyhow!("Parsed decoder is not a gst::Pipeline"))?;

        let appsrc = pipeline
            .by_name("src")
            .context("appsrc missing")?
            .downcast::<gst_app::AppSrc>()
            .map_err(|_| anyhow::anyhow!("src is not AppSrc"))?;

        // A decoder that stalls must not leave the frames after it queued for good.
        let input = BoundedInput::new(&appsrc, Arc::clone(&mailbox))
            .map(|input| Arc::new(Mutex::new(input)));
        if input.is_none() {
            log::warn!("This GStreamer's appsrc cannot drop old frames; a stalled decoder may queue up delay");
        }

        let sink = pipeline
            .by_name("sink")
            .context("appsink missing")?
            .downcast::<gst_app::AppSink>()
            .map_err(|_| anyhow::anyhow!("sink is not AppSink"))?;

        // Without this the decoder copies every picture whose coded size is padded (1080p is coded as 1088).
        if let Some(pad) = sink.static_pad("sink") {
            pad.add_probe(gst::PadProbeType::QUERY_DOWNSTREAM, move |_, info| {
                if let Some(query) = info.query_mut()
                    && let gst::QueryViewMut::Allocation(q) = query.view_mut()
                {
                    q.add_allocation_meta::<gst_video::VideoMeta>(None);
                    if dmabuf {
                        // Ask for enough surfaces that the decoder never waits for one held by the renderer. The
                        // decoder sizes DMA_DRM surfaces itself, so their size stays 0.
                        let size = q
                            .get()
                            .0
                            .and_then(|caps| gst_video::VideoInfo::from_caps(caps).ok())
                            .and_then(|info| u32::try_from(info.size()).ok())
                            .unwrap_or(0);
                        q.add_allocation_pool(None::<&gst::BufferPool>, size, DOWNSTREAM_SURFACES, 0);
                    }
                    return gst::PadProbeReturn::Handled;
                }
                gst::PadProbeReturn::Ok
            });
        }

        let decode_epoch = Instant::now();
        let stats_cb = Arc::clone(&stats);
        let pending: PendingMeta = Arc::default();
        let pending_cb = Arc::clone(&pending);
        let expected_size: Arc<Mutex<(u32, u32)>> = Arc::default();
        let expected_cb = Arc::clone(&expected_size);
        let mailbox_cb = Arc::clone(&mailbox);

        sink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |appsink| {
                    let sample = appsink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let caps = sample.caps().ok_or(gst::FlowError::Error)?;
                    // On Linux VA-API DMABuf (amdgpu/i915/xe), Mesa synchronizes GL texture sampling on the
                    // DMABuf's kernel dma_resv fence inside the GPU scheduler, so publishing immediately overlaps
                    // EGL import and GL draw submission with VCN finishing the last macroblocks (~1-2 ms saved).
                    let info = if dmabuf {
                        None
                    } else {
                        Some(gst_video::VideoInfo::from_caps(caps).map_err(|_| gst::FlowError::Error)?)
                    };
                    let (raw_w, raw_h) = caps
                        .structure(0)
                        .and_then(|s| {
                            let w = s.get::<i32>("width").ok()?;
                            let h = s.get::<i32>("height").ok()?;
                            (w > 0 && h > 0).then_some((w as u32, h as u32))
                        })
                        .ok_or(gst::FlowError::Error)?;

                    // Trim AMD VCN 4.0 AV1 1080->1082 macroblock padding cleanly to exact even dimensions!
                    let (expected_width, expected_height) = *expected_cb.lock().unwrap();
                    let width = if expected_width > 0 && raw_w > expected_width && raw_w - expected_width <= 16 {
                        expected_width
                    } else {
                        raw_w
                    } & !1;
                    let height = if expected_height > 0 && raw_h > expected_height && raw_h - expected_height <= 16 {
                        expected_height
                    } else {
                        raw_h
                    } & !1;

                    // Exact per-frame hardware decode latency via preserved monotonic PTS (immune to dropped frames!)
                    let dec_ms = sample.buffer().and_then(|b| b.pts()).map(|pts| {
                        let now_ns = decode_epoch.elapsed().as_nanos() as u64;
                        let push_ns = pts.nseconds();
                        now_ns.saturating_sub(push_ns) as f32 / 1_000_000.0
                    });
                    if let Ok(mut st) = stats_cb.lock() {
                        st.decoded_frames += 1;
                        st.awaiting_decode_since = None;
                        if let Some(ms) = dec_ms
                            && ms > 0.0
                            && ms < 80.0
                        {
                            st.decode_ms = if st.decode_ms == 0.0 {
                                ms
                            } else {
                                0.85 * st.decode_ms + 0.15 * ms
                            };
                        }
                    }

                    let meta = sample.buffer().and_then(|b| b.pts()).and_then(|pts| {
                        let pts = pts.nseconds();
                        let mut guard = pending_cb.lock().unwrap();
                        let q = &mut guard.1;
                        while q.front().is_some_and(|&(p, _)| p < pts) {
                            q.pop_front();
                        }
                        if q.front().is_some_and(|&(p, _)| p == pts) {
                            q.pop_front().map(|(_, m)| m)
                        } else {
                            None
                        }
                    });
                    mailbox_cb.publish(DecodedFrame {
                        sample,
                        info,
                        width,
                        height,
                        meta,
                    });
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );

        pipeline
            .set_state(gst::State::Playing)
            .context("Failed to start video decoder pipeline")?;

        let stop_bus = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut bus_thread = None;
        if let Some(bus) = pipeline.bus() {
            if let Some(msg) = bus.timed_pop_filtered(
                gst::ClockTime::from_mseconds(20),
                &[gst::MessageType::Error],
            ) && let gst::MessageView::Error(err) = msg.view()
            {
                let _ = pipeline.set_state(gst::State::Null);
                bail!("Decoder error: {} ({:?})", err.error(), err.debug());
            }
            let bus_clone = bus.clone();
            let stats_bus = Arc::clone(&stats);
            let stop_c = Arc::clone(&stop_bus);
            let poll_input = input.clone();
            let poll_src = appsrc.clone();
            bus_thread = std::thread::Builder::new()
                .name("ds-dec-bus".into())
                .spawn(move || {
                    while !stop_c.load(std::sync::atomic::Ordering::Relaxed) {
                        if let Some(input) = &poll_input {
                            input.lock().unwrap().poll_catch_up(&poll_src, Instant::now());
                        }
                        let Some(msg) = bus_clone.timed_pop(gst::ClockTime::from_mseconds(10))
                        else {
                            continue;
                        };
                        match msg.view() {
                            gst::MessageView::Error(err) => {
                                let msg_txt = format!(
                                    "{}: {}",
                                    err.src()
                                        .map(|s| s.name().to_string())
                                        .unwrap_or_else(|| "gst".into()),
                                    err.error()
                                );
                                log::error!(
                                    "GStreamer decoder runtime error from {:?}: {} ({:?})",
                                    err.src().map(|s| s.path_string()),
                                    err.error(),
                                    err.debug()
                                );
                                if let Ok(mut st) = stats_bus.lock() {
                                    st.decoder_error = Some(msg_txt);
                                }
                                break;
                            }
                            gst::MessageView::Warning(w) => {
                                log::warn!("GStreamer decoder warning: {}", w.error());
                            }
                            gst::MessageView::Eos(_) => {
                                stats_bus.lock().unwrap().decoder_eos = true;
                                break;
                            }
                            _ => {}
                        }
                    }
                })
                .ok();
        }

        Ok(Self {
            pipeline,
            appsrc,
            codec,
            expected_size,
            decode_epoch,
            pending,
            input,
            stop_bus,
            bus_thread,
        })
    }

    /// The host may grant a different codec than requested.
    pub fn codec(&self) -> VideoCodec {
        self.codec
    }

    /// The decoder adapts to any stream size; this only lets it trim encoder padding.
    pub fn expect_size(&self, width: u32, height: u32) {
        *self.expected_size.lock().unwrap() = (width, height);
    }

    pub fn push_encoded(&self, data: Vec<u8>, meta: FrameMeta) {
        let now_ns = self.decode_epoch.elapsed().as_nanos() as u64;
        let pts_ns = {
            let mut guard = self.pending.lock().unwrap();
            let pts = now_ns.max(guard.0.saturating_add(1));
            guard.0 = pts;
            guard.1.push_back((pts, meta));
            if guard.1.len() > 64 {
                guard.1.pop_front();
            }
            pts
        };
        let mut buf = gst::Buffer::from_slice(data);
        if let Some(buf_ref) = buf.get_mut() {
            buf_ref.set_pts(gst::ClockTime::from_nseconds(pts_ns));
            if meta.is_keyframe {
                buf_ref.unset_flags(gst::BufferFlags::DELTA_UNIT);
                if meta.after_gap {
                    buf_ref.set_flags(gst::BufferFlags::DISCONT);
                }
            } else {
                buf_ref.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        let Some(input) = &self.input else {
            let _ = self.appsrc.push_buffer(buf);
            return;
        };
        input.lock().unwrap().push(&self.appsrc, buf, meta.is_keyframe, Instant::now());
    }
}

impl Drop for VideoDecoder {
    fn drop(&mut self) {
        self.stop_bus
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = self.pipeline.set_state(gst::State::Null);
        if let Some(handle) = self.bus_thread.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::gl_video::GlVideo;
    use sdl2::pixels::PixelFormatEnum;
    use sdl2::rect::Rect;

    fn encode_test_card(width: u32, height: u32, count: u32) -> Vec<Vec<u8>> {
        let pipeline = gst::parse::launch(&format!(
            "videotestsrc num-buffers={count} pattern=smpte ! video/x-raw,format=BGRx,width={width},height={height},framerate=90/1 ! \
             vapostproc ! video/x-raw(memory:VAMemory),format=P010_10LE ! vah265enc b-frames=0 ! \
             h265parse config-interval=-1 ! video/x-h265,stream-format=byte-stream,alignment=au ! appsink name=sink sync=false"
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let sink = pipeline.by_name("sink").unwrap().downcast::<gst_app::AppSink>().unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        let mut out = Vec::new();
        while let Ok(sample) = sink.pull_sample() {
            out.push(sample.buffer().unwrap().map_readable().unwrap().to_vec());
        }
        pipeline.set_state(gst::State::Null).unwrap();
        out
    }

    /// Decodes `stream` and returns the last picture as it appears on a Deck-sized window.
    fn screen(stream: &[Vec<u8>], output: FrameOutput) -> Vec<u8> {
        let sdl = sdl2::init().unwrap();
        sdl2::hint::set("SDL_RENDER_DRIVER", "opengl");
        let window = sdl.video().unwrap().window("test", 1280, 800).build().unwrap();
        let canvas = window.into_canvas().build().unwrap();
        let mut gl = GlVideo::new(&canvas).unwrap();
        let mailbox = FrameMailbox::new();
        let decoder = VideoDecoder::start(VideoCodec::Hevc10, output, Arc::clone(&mailbox), Arc::default()).unwrap();
        let mut shown = None;
        for (i, au) in stream.iter().enumerate() {
            let meta = FrameMeta { frame_id: i as u32, is_keyframe: i == 0, after_gap: false, send_time_us: 0 };
            decoder.push_encoded(au.clone(), meta);
            let frame = mailbox.take_timeout(Duration::from_secs(2)).expect("no picture");
            assert_eq!(frame.meta.map(|m| m.frame_id), Some(i as u32));
            assert_eq!(frame.is_dmabuf(), output == FrameOutput::DmaBuf);
            if frame.is_dmabuf() {
                gl.import(&canvas, &frame.dma_picture().unwrap()).unwrap();
            } else {
                frame.with_planes(|p| gl.upload(&canvas, p)).unwrap().unwrap();
            }
            shown = Some(frame);
        }
        gl.draw(&canvas, Rect::new(0, 40, 1280, 720)).unwrap();
        let pixels = canvas.read_pixels(None, PixelFormatEnum::RGB24).unwrap();
        drop(shown);
        drop(gl);
        pixels
    }

    #[test]
    fn ten_bit_skips_the_conversion_after_the_decoder() {
        let va = "h265parse ! vah265dec discard-corrupted-frames=true ! vapostproc qos=false";
        let d3d11 = "h265parse ! d3d11h265dec ! d3d11convert";
        let d3d11_dl = "h265parse ! d3d11h265dec ! d3d11convert ! d3d11download";
        for output in [FrameOutput::TenBit, FrameOutput::DmaBuf] {
            assert_eq!(direct_ten_bit_chain(va, output), Some("h265parse ! vah265dec discard-corrupted-frames=true"));
            assert_eq!(direct_ten_bit_chain(d3d11, output), Some("h265parse ! d3d11h265dec"));
            assert_eq!(direct_ten_bit_chain(d3d11_dl, output), Some("h265parse ! d3d11h265dec"));
            assert_eq!(direct_ten_bit_chain("d3d11h265dec ! d3d11convert", output), Some("d3d11h265dec"));
            assert_eq!(
                direct_ten_bit_chain("d3d11h265dec ! d3d11convert ! d3d11download", output),
                Some("d3d11h265dec")
            );
            // Nothing to skip: 8-bit chains and software decoders stay as they are.
            assert_eq!(direct_ten_bit_chain("h265parse ! vah265dec discard-corrupted-frames=true", output), None);
            assert_eq!(direct_ten_bit_chain("av1parse ! dav1ddec", output), None);
            assert_eq!(direct_ten_bit_chain("", output), None);
        }
        // An NV12 renderer needs the conversion.
        assert_eq!(direct_ten_bit_chain(va, FrameOutput::Nv12), None);
        assert_eq!(direct_ten_bit_chain(d3d11, FrameOutput::Nv12), None);
        assert_eq!(direct_ten_bit_chain(d3d11_dl, FrameOutput::Nv12), None);
    }

    #[test]
    fn d3d11_chains_download_to_system_memory_without_duplication() {
        // Hevc10 NV12 already ends with d3d11download — do not duplicate it.
        assert_eq!(
            output_stage(
                "h265parse ! d3d11h265dec ! d3d11convert ! d3d11download",
                false,
                false,
                true,
                true,
                true
            ),
            "video/x-raw,format=NV12"
        );
        // Hevc10 TenBit strips " ! d3d11convert ! d3d11download", so output_stage adds d3d11download once.
        let ten_bit = direct_ten_bit_chain("h265parse ! d3d11h265dec ! d3d11convert ! d3d11download", FrameOutput::TenBit);
        assert_eq!(ten_bit, Some("h265parse ! d3d11h265dec"));
        assert_eq!(
            output_stage(ten_bit.unwrap(), true, false, true, true, true),
            "d3d11download ! video/x-raw,format=P010_10LE"
        );
        // 8-bit D3D11 decoders targeting system-memory NV12 get d3d11download appended once.
        for chain in [
            "h265parse ! d3d11h265dec",
            "h264parse ! d3d11h264dec",
            "av1parse ! d3d11av1dec",
        ] {
            assert_eq!(
                output_stage(chain, false, false, true, true, true),
                "d3d11download ! video/x-raw,format=NV12"
            );
            assert_eq!(
                output_stage(chain, false, false, true, false, true),
                "video/x-raw,format=NV12"
            );
        }
        // Linux VA-API paths stay unchanged.
        let va = "h265parse ! vah265dec discard-corrupted-frames=true ! vapostproc qos=false";
        let va_direct = direct_ten_bit_chain(va, FrameOutput::DmaBuf).unwrap();
        assert_eq!(
            output_stage(va_direct, true, true, true, true, true),
            "video/x-raw(memory:DMABuf),format=DMA_DRM"
        );
        assert_eq!(
            output_stage(va_direct, true, false, true, true, true),
            "video/x-raw,format=P010_10LE"
        );
        assert_eq!(
            output_stage(va, false, false, true, true, true),
            "video/x-raw,format=NV12"
        );
    }

    /// Needs a GPU: `SDL_VIDEODRIVER=offscreen cargo test -p streamdeck-client -- --ignored --test-threads=1`
    #[test]
    #[ignore]
    fn gpu_zero_copy_shows_exactly_the_same_picture() {
        gst::init().unwrap();
        for (w, h) in [(1920, 1080), (1280, 720)] {
            let stream = encode_test_card(w, h, 5);
            assert_eq!(stream.len(), 5);
            let copied = screen(&stream, FrameOutput::TenBit);
            let direct = screen(&stream, FrameOutput::DmaBuf);
            assert!(copied.iter().any(|&b| b > 150), "{w}x{h}: picture is black");
            let wrong = copied.iter().zip(&direct).filter(|(a, b)| a != b).count();
            assert_eq!(wrong, 0, "{w}x{h}: {wrong} differing samples");
        }
    }

    #[test]
    fn catch_up_tracks_the_oldest_frame_still_queued() {
        let t0 = Instant::now();
        let later = t0 + Duration::from_millis(20);
        let mut backlog = InputBacklog { arrivals: VecDeque::from([t0, later]) };
        assert!(backlog.expired(t0 + CATCH_UP_TIME));
        backlog.reconcile(1);
        assert!(!backlog.expired(t0 + CATCH_UP_TIME));
        assert!(backlog.expired(later + CATCH_UP_TIME));
        backlog.reconcile(0);
        assert!(!backlog.expired(later + CATCH_UP_TIME));
    }

    /// The same against a real appsrc whose consumer is stuck.
    #[test]
    fn a_stuck_decoder_keeps_only_the_newest_frames() {
        gst::init().unwrap();
        let pipeline = gst::parse::launch("appsrc name=src ! identity sleep-time=300000 ! fakesink sync=false")
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
        let src = pipeline.by_name("src").unwrap().downcast::<gst_app::AppSrc>().unwrap();
        let mut input = BoundedInput::new(&src, FrameMailbox::new()).expect("appsrc without a bounded queue");
        pipeline.set_state(gst::State::Playing).unwrap();
        let t0 = Instant::now();
        let queued = || src.property::<u64>("current-level-buffers");
        let mut push = |keyframe, ms| input.push(&src, gst::Buffer::new(), keyframe, t0 + Duration::from_millis(ms));
        assert_eq!((0..20).map(|_| push(false, 0)).sum::<u64>(), 0, "a burst is kept whole");
        let waiting = queued();
        assert!(waiting >= 18, "{waiting}");
        assert_eq!(push(false, 400), waiting + 1 - QUEUED_INPUT);
        assert_eq!(queued(), QUEUED_INPUT);
        assert_eq!((0..5).map(|_| push(false, 410)).sum::<u64>(), 1);
        assert_eq!(push(true, 420), 0, "frames before a keyframe are not missed");
        assert_eq!(queued(), 1);
        pipeline.set_state(gst::State::Null).unwrap();
    }

    #[test]
    fn a_stuck_decoder_drops_a_burst_when_no_more_frames_arrive() {
        gst::init().unwrap();
        let pipeline = gst::parse::launch("appsrc name=src ! identity sleep-time=300000 ! fakesink sync=false")
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
        let src = pipeline.by_name("src").unwrap().downcast::<gst_app::AppSrc>().unwrap();
        let mailbox = FrameMailbox::new();
        let mut input = BoundedInput::new(&src, Arc::clone(&mailbox)).unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        let t0 = Instant::now();
        for _ in 0..20 {
            assert_eq!(input.push(&src, gst::Buffer::new(), false, t0), 0);
        }
        assert!(src.property::<u64>("current-level-buffers") >= 18);
        input.poll_catch_up(&src, t0 + CATCH_UP_TIME - Duration::from_millis(1));
        assert!(!mailbox.needs_keyframe());
        input.poll_catch_up(&src, t0 + CATCH_UP_TIME);
        assert!(src.property::<u64>("current-level-buffers") <= 1);
        assert!(mailbox.needs_keyframe());
        pipeline.set_state(gst::State::Null).unwrap();
    }

    /// Frames held up on the Wi-Fi arrive all at once; each is the reference of the next, so none may be lost.
    #[test]
    #[ignore]
    fn gpu_a_burst_after_a_stall_is_decoded_whole() {
        gst::init().unwrap();
        let stream = encode_test_card(1920, 1080, 30);
        for output in [FrameOutput::TenBit, FrameOutput::DmaBuf] {
            let mailbox = FrameMailbox::new();
            let decoder = VideoDecoder::start(VideoCodec::Hevc10, output, Arc::clone(&mailbox), Arc::default()).unwrap();
            let start = Instant::now();
            for (i, au) in stream.iter().enumerate() {
                let meta = FrameMeta { frame_id: i as u32, is_keyframe: i == 0, after_gap: false, send_time_us: 0 };
                decoder.push_encoded(au.clone(), meta);
            }
            let mut last = None;
            while last != Some(29) {
                let frame = mailbox.take_timeout(Duration::from_secs(2)).unwrap_or_else(|| panic!("stopped at {last:?}"));
                last = frame.meta.map(|m| m.frame_id);
            }
            println!("{output:?}: 30 frames in {:?}", start.elapsed());
            assert!(!mailbox.needs_keyframe(), "{output:?}: frames of the burst were lost");
        }
    }

    /// A keyframe request can get lost, so the need for one lasts until it is there.
    #[test]
    #[ignore]
    fn gpu_a_keyframe_is_wanted_until_it_arrives() {
        gst::init().unwrap();
        let stream = encode_test_card(1280, 720, 3);
        let mailbox = FrameMailbox::new();
        let decoder =
            VideoDecoder::start(VideoCodec::Hevc10, FrameOutput::DmaBuf, Arc::clone(&mailbox), Arc::default()).unwrap();
        let push = |i: usize| {
            let meta = FrameMeta { frame_id: i as u32, is_keyframe: i == 0, after_gap: false, send_time_us: 0 };
            decoder.push_encoded(stream[i].clone(), meta);
        };
        push(0);
        mailbox.needs_keyframe.store(true, Ordering::Relaxed);
        push(1);
        push(2);
        assert!(mailbox.needs_keyframe());
        push(0);
        assert!(!mailbox.needs_keyframe());
    }
}
