use anyhow::{Context, Result};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
#[cfg(target_os = "linux")]
use std::process::Command;
use std::sync::mpsc::SyncSender;

pub struct AudioEncoder {
    pipeline: gst::Pipeline,
}

#[cfg(target_os = "linux")]
fn detect_default_monitor() -> Option<String> {
    let out = Command::new("pactl").arg("get-default-sink").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let sink = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if sink.is_empty() {
        None
    } else {
        Some(format!("{sink}.monitor"))
    }
}

impl AudioEncoder {
    /// Captures host desktop audio (PulseAudio/PipeWire on Linux, WASAPI2 loopback on Windows) and
    /// encodes 10ms low-delay 160kbps Opus frames with in-band FEC (halves Wi-Fi audio packet rate
    /// and doubles RFC-2198 lossless burst protection to 10–20ms!).
    pub fn start(test_tone: bool, audio_tx: SyncSender<Vec<u8>>) -> Result<Self> {
        #[cfg(target_os = "windows")]
        let src_desc = if test_tone {
            "audiotestsrc is-live=true wave=sine freq=440 volume=0.05".to_string()
        } else {
            log::info!("Capturing Windows system audio via WASAPI2 loopback (low-latency)");
            "wasapi2src loopback=true low-latency=true do-timestamp=true".to_string()
        };

        #[cfg(target_os = "linux")]
        let src_desc = if test_tone {
            "audiotestsrc is-live=true wave=sine freq=440 volume=0.05".to_string()
        } else if let Some(monitor) = detect_default_monitor() {
            log::info!("Capturing system audio from Pulse/PipeWire monitor: {monitor}");
            format!("pulsesrc device=\"{monitor}\" do-timestamp=true buffer-time=20000 latency-time=10000")
        } else {
            log::info!("Capturing system audio from default pulsesrc");
            "pulsesrc do-timestamp=true buffer-time=20000 latency-time=10000".to_string()
        };

        let pipeline_str = format!(
            "{src_desc} ! audioconvert ! audioresample ! \
             audio/x-raw,rate=48000,channels=2 ! \
             opusenc bitrate=160000 frame-size=10 audio-type=restricted-lowdelay inband-fec=true packet-loss-percentage=15 ! \
             appsink name=asink sync=false emit-signals=false max-buffers=2 drop=true"
        );

        let element = gst::parse::launch(&pipeline_str)
            .with_context(|| format!("Failed to construct audio pipeline: {pipeline_str}"))?;
        let pipeline = element
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow::anyhow!("Parsed audio element is not a gst::Pipeline"))?;

        let sink = pipeline
            .by_name("asink")
            .context("Audio appsink missing")?
            .downcast::<gst_app::AppSink>()
            .map_err(|_| anyhow::anyhow!("asink is not AppSink"))?;

        sink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |appsink| {
                    let sample = appsink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
                    let map = buffer.map_readable().map_err(|_| gst::FlowError::Error)?;
                    let _ = audio_tx.try_send(map.as_slice().to_vec());
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );

        pipeline
            .set_state(gst::State::Playing)
            .context("Failed to set audio pipeline to PLAYING")?;

        Ok(Self { pipeline })
    }
}

impl Drop for AudioEncoder {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}
