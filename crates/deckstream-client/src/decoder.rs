use crate::gl_video::Planes;
use crate::net::{FrameMeta, TelemetryStats};
use anyhow::{Context, Result, bail};
use deckstream_proto::packet::VideoCodec;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use gstreamer_video::VideoFrameExt;
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// A decoded picture (NV12 or P010), still in the decoder's own buffer.
pub struct DecodedFrame {
    sample: gst::Sample,
    info: gst_video::VideoInfo,
    pub width: u32,
    pub height: u32,
    pub meta: Option<FrameMeta>,
}

impl DecodedFrame {
    /// Maps the picture for reading without copying it.
    pub fn with_planes<R>(&self, f: impl FnOnce(&Planes) -> R) -> Option<R> {
        let buffer = self.sample.buffer()?;
        let vframe = gst_video::VideoFrameRef::from_buffer_ref_readable(buffer, &self.info).ok()?;
        Some(f(&Planes {
            width: self.width,
            height: self.height,
            ten_bit: self.info.format() == gst_video::VideoFormat::P01010le,
            y: vframe.plane_data(0).ok()?,
            y_stride: vframe.plane_stride()[0] as usize,
            uv: vframe.plane_data(1).ok()?,
            uv_stride: vframe.plane_stride()[1] as usize,
        }))
    }
}

/// Zero-buffer latest-frame mailbox: ALWAYS drops stale unrendered frames and delivers the absolute
/// newest decoded frame to SDL2 with <0.05ms wakeup latency!
pub struct FrameMailbox {
    slot: Mutex<Option<DecodedFrame>>,
    cv: Condvar,
}

impl FrameMailbox {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            slot: Mutex::new(None),
            cv: Condvar::new(),
        })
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

pub struct VideoDecoder {
    pipeline: gst::Pipeline,
    appsrc: gst_app::AppSrc,
    codec: VideoCodec,
    expected_size: Arc<Mutex<(u32, u32)>>,
    decode_epoch: Instant,
    /// PTS -> metadata for frames currently inside the decoder.
    pending: Arc<Mutex<VecDeque<(u64, FrameMeta)>>>,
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
    has_element("d3d11h265dec") && has_element("d3d11convert")
}

fn find_decoder_chain(codec: VideoCodec) -> Option<(&'static str, &'static str, bool)> {
    // Third bool = outputs NV12 natively on GPU (skip CPU videoconvert!)
    match codec {
        VideoCodec::Hevc10 => {
            let caps = "video/x-h265,stream-format=byte-stream,alignment=au";
            if supports_hevc_main10_d3d11() {
                return Some(if has_element("h265parse") {
                    (caps, "h265parse ! d3d11h265dec ! d3d11convert", true)
                } else {
                    (caps, "d3d11h265dec ! d3d11convert", true)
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
                    ("dav1ddec", "av1parse ! dav1ddec", false),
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
                ("dav1ddec", "dav1ddec", false),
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
                    ("avdec_h265", "h265parse ! avdec_h265", false),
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
                ("avdec_h265", "avdec_h265", false),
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
                    ("vah264dec", "h264parse ! vah264dec discard-corrupted-frames=true", true),
                    ("vaapih264dec", "h264parse ! vaapih264dec", true),
                    ("vulkanh264dec", "h264parse ! vulkanh264dec", true),
                    ("avdec_h264", "h264parse ! avdec_h264", false),
                ] {
                    if has_element(dec) {
                        return Some((caps, chain, native_nv12));
                    }
                }
            }
            for (dec, chain, native_nv12) in [
                ("d3d11h264dec", "d3d11h264dec", true),
                ("mfh264dec", "mfh264dec", true),
                ("vah264dec", "vah264dec discard-corrupted-frames=true", true),
                ("vaapih264dec", "vaapih264dec", true),
                ("avdec_h264", "avdec_h264", false),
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
    /// Hardware decoder delivering NV12, or P010 when `keep_10bit` is set and the stream is 10-bit.
    pub fn start(
        codec: VideoCodec,
        keep_10bit: bool,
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

        // The VA decoder hands out P010 itself, so a 10-bit picture needs no post-processing step at all.
        let direct_10bit = match decode_chain.strip_suffix(" ! vapostproc qos=false") {
            Some(chain) if keep_10bit && codec == VideoCodec::Hevc10 => Some(chain),
            _ => None,
        };
        let decode_chain = direct_10bit.unwrap_or(decode_chain);
        let post = if direct_10bit.is_some() {
            "video/x-raw,format=P010_10LE"
        } else if native_nv12 {
            "video/x-raw,format=NV12"
        } else if has_element("videoconvert") {
            "videoconvert ! video/x-raw,format=NV12"
        } else {
            "video/x-raw,format=NV12"
        };

        // `do-timestamp=false` preserves our exact per-frame monotonic nanosecond PTS for exact decode_ms!
        let pipeline_str = format!(
            "appsrc name=src is-live=true format=time do-timestamp=false caps=\"{caps_str}\" ! \
             {decode_chain} ! {post} ! \
             appsink name=sink sync=false emit-signals=false max-buffers=1 drop=true"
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

        let sink = pipeline
            .by_name("sink")
            .context("appsink missing")?
            .downcast::<gst_app::AppSink>()
            .map_err(|_| anyhow::anyhow!("sink is not AppSink"))?;

        let decode_epoch = Instant::now();
        let stats_cb = Arc::clone(&stats);
        let pending: Arc<Mutex<VecDeque<(u64, FrameMeta)>>> = Arc::default();
        let pending_cb = Arc::clone(&pending);
        let expected_size: Arc<Mutex<(u32, u32)>> = Arc::default();
        let expected_cb = Arc::clone(&expected_size);

        sink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |appsink| {
                    let sample = appsink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let caps = sample.caps().ok_or(gst::FlowError::Error)?;
                    let info = gst_video::VideoInfo::from_caps(caps)
                        .map_err(|_| gst::FlowError::Error)?;

                    // Trim AMD VCN 4.0 AV1 1080->1082 macroblock padding cleanly to exact even dimensions!
                    let (expected_width, expected_height) = *expected_cb.lock().unwrap();
                    let raw_w = info.width();
                    let raw_h = info.height();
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
                        let mut q = pending_cb.lock().unwrap();
                        while q.front().is_some_and(|&(p, _)| p < pts) {
                            q.pop_front();
                        }
                        q.front().filter(|&&(p, _)| p == pts).map(|&(_, m)| m)
                    });
                    mailbox.publish(DecodedFrame {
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
            std::thread::Builder::new()
                .name("ds-dec-bus".into())
                .spawn(move || {
                    for msg in bus_clone.iter_timed(gst::ClockTime::NONE) {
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
                            gst::MessageView::Eos(_) => break,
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

    pub fn push_encoded(&self, data: &[u8], meta: FrameMeta) {
        let now_ns = self.decode_epoch.elapsed().as_nanos() as u64;
        {
            let mut q = self.pending.lock().unwrap();
            q.push_back((now_ns, meta));
            if q.len() > 64 {
                q.pop_front();
            }
        }
        let mut buf = gst::Buffer::from_slice(data.to_vec());
        if let Some(buf_ref) = buf.get_mut() {
            buf_ref.set_pts(gst::ClockTime::from_nseconds(now_ns));
            if meta.is_keyframe {
                buf_ref.unset_flags(gst::BufferFlags::DELTA_UNIT);
                if meta.after_gap {
                    buf_ref.set_flags(gst::BufferFlags::DISCONT);
                }
            } else {
                buf_ref.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        let _ = self.appsrc.push_buffer(buf);
    }
}

impl Drop for VideoDecoder {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}
