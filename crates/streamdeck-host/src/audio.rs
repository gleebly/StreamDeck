use anyhow::{Context, Result};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub struct CapturedAudio {
    pub seq: u32,
    pub sent_us: u32,
    pub opus: Vec<u8>,
}

impl CapturedAudio {
    pub fn redundant<'a>(&self, previous: Option<&'a Self>) -> Option<&'a [u8]> {
        previous.filter(|prev| self.seq == prev.seq.wrapping_add(1)).map(|prev| prev.opus.as_slice())
    }
}

struct AudioBuffer {
    frames: VecDeque<CapturedAudio>,
    next_seq: u32,
    generation: u64,
}

/// One sequence and clock per session, shared across capture pipeline restarts.
#[derive(Clone)]
pub struct AudioQueue {
    buffer: Arc<(Mutex<AudioBuffer>, Condvar)>,
    epoch: Instant,
    generation: u64,
}

impl AudioQueue {
    pub fn new(epoch: Instant) -> Self {
        let buffer = AudioBuffer { frames: VecDeque::with_capacity(2), next_seq: 1, generation: 0 };
        Self { buffer: Arc::new((Mutex::new(buffer), Condvar::new())), epoch, generation: 0 }
    }

    fn capture(&self, opus: &[u8]) {
        let sent_us = self.epoch.elapsed().as_micros() as u32;
        let (lock, ready) = &*self.buffer;
        let mut buffer = lock.lock().unwrap();
        if self.generation != buffer.generation {
            return;
        }
        let seq = buffer.next_seq;
        buffer.next_seq = seq.wrapping_add(1);
        if buffer.frames.len() == 2 {
            buffer.frames.pop_front();
        }
        buffer.frames.push_back(CapturedAudio { seq, sent_us, opus: opus.to_vec() });
        ready.notify_one();
    }

    /// Silence any previous monitor immediately, even if its encoder is still shutting down.
    pub fn invalidate(&mut self) {
        let mut buffer = self.buffer.0.lock().unwrap();
        buffer.frames.clear();
        buffer.generation += 1;
        buffer.next_seq = buffer.next_seq.wrapping_add(1);
        self.generation = buffer.generation;
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Option<CapturedAudio> {
        let (lock, ready) = &*self.buffer;
        let (mut buffer, _) = ready.wait_timeout_while(lock.lock().unwrap(), timeout, |b| b.frames.is_empty()).unwrap();
        buffer.frames.pop_front()
    }
}

pub struct AudioEncoder {
    pipeline: gst::Pipeline,
    pipeline_failed: Arc<AtomicBool>,
    stop_bus: Arc<AtomicBool>,
    bus_thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(target_os = "linux")]
pub(crate) fn detect_default_monitor() -> Option<String> {
    crate::app_isolation::get_default_sink().map(|sink| format!("{sink}.monitor"))
}

/// Pulse's name for whichever sink is the default's monitor, resolved when the stream connects.
#[cfg(target_os = "linux")]
const DEFAULT_MONITOR: &str = "@DEFAULT_MONITOR@";

/// How often a capture pinned to one sink's monitor checks that this sink is still the default output.
#[cfg(target_os = "linux")]
const SINK_CHECK_INTERVAL: Duration = Duration::from_secs(2);

/// Pulse devices to try for desktop audio, in order: the detected default sink's monitor, then
/// `@DEFAULT_MONITOR@`. Only monitors: a `pulsesrc` without a device records the default *source*, which is the
/// host's microphone.
#[cfg(target_os = "linux")]
pub(crate) fn linux_monitor_candidates(detected: Option<String>) -> Vec<String> {
    let mut candidates: Vec<String> = detected
        .into_iter()
        .filter(|d| d != DEFAULT_MONITOR)
        .collect();
    candidates.push(DEFAULT_MONITOR.to_string());
    candidates
}

/// Whether the default output moved away from the sink whose monitor is captured. Not knowing (`pactl`
/// failed) is no reason to restart: a passing glitch would cut the sound for nothing.
#[cfg(target_os = "linux")]
fn monitor_changed(pinned: &str, latest: Option<&str>) -> bool {
    latest.is_some_and(|latest| latest != pinned)
}

impl AudioEncoder {
    /// Captures host desktop audio (PulseAudio/PipeWire on Linux, WASAPI2 loopback on Windows) and
    /// encodes 10ms low-delay 160kbps Opus frames with in-band FEC (halves Wi-Fi audio packet rate
    /// and doubles RFC-2198 lossless burst protection to 10–20ms!).
    pub fn start(test_tone: bool, audio_tx: AudioQueue) -> Result<Self> {
        #[cfg(target_os = "linux")]
        if !test_tone {
            let mut last_err = None;
            for monitor in linux_monitor_candidates(detect_default_monitor()) {
                log::info!("Capturing system audio from Pulse/PipeWire monitor: {monitor}");
                match Self::start_with_device(false, Some(&monitor), true, audio_tx.clone()) {
                    Ok(enc) => return Ok(enc),
                    Err(e) => {
                        log::warn!("Audio monitor '{monitor}' failed: {e:#}");
                        last_err = Some(e);
                    }
                }
            }
            let err = last_err.unwrap_or_else(|| anyhow::anyhow!("no audio monitor to try"));
            return Err(err.context(
                "No desktop audio monitor could be captured (the microphone is never used instead)",
            ));
        }
        Self::start_with_device(test_tone, None, true, audio_tx)
    }

    /// Captures strictly from `monitor` without following desktop default-sink changes.
    #[cfg(target_os = "linux")]
    pub fn start_pinned_monitor(monitor: &str, audio_tx: AudioQueue) -> Result<Self> {
        if !monitor.ends_with(".monitor") {
            anyhow::bail!("Refusing to capture non-monitor audio device '{monitor}'");
        }
        log::info!("Capturing isolated app audio from PipeWire monitor: {monitor}");
        Self::start_with_device(false, Some(monitor), false, audio_tx)
    }

    fn start_with_device(
        test_tone: bool,
        #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] device: Option<&str>,
        #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] watch_default_sink: bool,
        audio_tx: AudioQueue,
    ) -> Result<Self> {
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
        } else {
            // Without a device pulsesrc records the default source: the host's microphone.
            if device.is_none() {
                anyhow::bail!("Refusing to capture audio without a monitor device");
            }
            "pulsesrc name=asrc do-timestamp=true buffer-time=10000 latency-time=5000".to_string()
        };
        // A capture of one sink's monitor goes quiet when the desktop switches output (speakers to headset)
        // without any error, so the bus thread watches the default sink and asks for a restart when it moves.
        #[cfg(target_os = "linux")]
        let pinned_monitor = device
            .filter(|d| watch_default_sink && !test_tone && *d != DEFAULT_MONITOR)
            .map(str::to_owned);

        let pipeline_str = format!(
            "{src_desc} ! audioconvert ! audioresample ! \
             audio/x-raw,rate=48000,channels=2 ! \
             opusenc bitrate=160000 frame-size=10 audio-type=restricted-lowdelay complexity=5 ! \
             appsink name=asink sync=false async=false enable-last-sample=false emit-signals=false max-buffers=2 drop=true"
        );

        let element = gst::parse::launch(&pipeline_str)
            .with_context(|| format!("Failed to construct audio pipeline: {pipeline_str}"))?;
        let pipeline = element
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow::anyhow!("Parsed audio element is not a gst::Pipeline"))?;

        #[cfg(target_os = "linux")]
        if let Some(dev) = device
            && let Some(src) = pipeline.by_name("asrc")
        {
            src.set_property("device", dev);
        }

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
                    audio_tx.capture(map.as_slice());
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );

        if let Err(e) = pipeline.set_state(gst::State::Playing) {
            let _ = pipeline.set_state(gst::State::Null);
            return Err(e).context("Failed to set audio pipeline to PLAYING");
        }

        let pipeline_failed = Arc::new(AtomicBool::new(false));
        let stop_bus = Arc::new(AtomicBool::new(false));
        let mut bus_thread = None;
        if let Some(bus) = pipeline.bus() {
            if let Some(msg) = bus.timed_pop_filtered(
                gst::ClockTime::from_mseconds(5),
                &[gst::MessageType::Error, gst::MessageType::Eos],
            ) {
                match msg.view() {
                    gst::MessageView::Error(err) => {
                        let _ = pipeline.set_state(gst::State::Null);
                        anyhow::bail!(
                            "Audio pipeline failed to start: {} ({:?})",
                            err.error(),
                            err.debug()
                        );
                    }
                    gst::MessageView::Eos(_) => {
                        let _ = pipeline.set_state(gst::State::Null);
                        anyhow::bail!("Audio pipeline reached EOS on startup");
                    }
                    _ => {}
                }
            }
            let failed_bus = Arc::clone(&pipeline_failed);
            let stop_c = Arc::clone(&stop_bus);
            bus_thread = std::thread::Builder::new()
                .name("ds-aud-bus".into())
                .spawn(move || {
                    #[cfg(target_os = "linux")]
                    let mut last_sink_check = Instant::now();
                    while !stop_c.load(Ordering::Relaxed) {
                        #[cfg(target_os = "linux")]
                        if let Some(ref pinned) = pinned_monitor
                            && last_sink_check.elapsed() >= SINK_CHECK_INTERVAL
                        {
                            last_sink_check = Instant::now();
                            let latest = detect_default_monitor();
                            if monitor_changed(pinned, latest.as_deref()) {
                                log::info!(
                                    "Desktop audio output switched from {pinned} to {} — moving the capture",
                                    latest.as_deref().unwrap_or_default()
                                );
                                failed_bus.store(true, Ordering::Relaxed);
                                break;
                            }
                        }
                        let Some(msg) = bus.timed_pop(gst::ClockTime::from_mseconds(100)) else {
                            continue;
                        };
                        match msg.view() {
                            gst::MessageView::Error(err) => {
                                log::warn!(
                                    "Host audio pipeline error: {} ({:?}) — will self-heal",
                                    err.error(),
                                    err.debug()
                                );
                                failed_bus.store(true, Ordering::Relaxed);
                                break;
                            }
                            gst::MessageView::Eos(_) => {
                                log::warn!("Host audio pipeline EOS — will self-heal");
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
            pipeline,
            pipeline_failed,
            stop_bus,
            bus_thread,
        })
    }

    pub fn needs_restart(&self) -> bool {
        self.pipeline_failed.load(Ordering::Relaxed)
    }
}

impl Drop for AudioEncoder {
    fn drop(&mut self) {
        self.stop_bus.store(true, Ordering::Relaxed);
        let _ = self.pipeline.set_state(gst::State::Null);
        if let Some(handle) = self.bus_thread.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
#[test]
fn audio_queue_drops_oldest_and_only_repeats_adjacent_frames() {
    let mut queue = AudioQueue::new(Instant::now() - Duration::from_millis(100));
    queue.capture(&[1]);
    let first = queue.recv_timeout(Duration::ZERO).unwrap();
    for n in 2..=4 {
        queue.capture(&[n]);
    }
    let third = queue.recv_timeout(Duration::ZERO).unwrap();
    assert_eq!((third.seq, third.opus.as_slice()), (3, &[3][..]));
    assert!(third.sent_us >= 100_000);
    assert_eq!(third.redundant(Some(&first)), None);
    let fourth = queue.recv_timeout(Duration::ZERO).unwrap();
    assert_eq!(fourth.redundant(Some(&third)), Some(&[3][..]));
    let stale = queue.clone();
    queue.capture(&[5]);
    queue.invalidate();
    stale.capture(&[6]);
    assert!(queue.recv_timeout(Duration::ZERO).is_none());
    queue.buffer.0.lock().unwrap().next_seq = u32::MAX;
    queue.capture(&[7]);
    queue.capture(&[8]);
    let last = queue.recv_timeout(Duration::ZERO).unwrap();
    let wrapped = queue.recv_timeout(Duration::ZERO).unwrap();
    assert_eq!(wrapped.redundant(Some(&last)), Some(&[7][..]));
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::{DEFAULT_MONITOR, linux_monitor_candidates, monitor_changed};

    #[test]
    fn audio_candidates_are_only_monitors_never_the_microphone() {
        // The detected sink's monitor first, then Pulse's default monitor.
        assert_eq!(
            linux_monitor_candidates(Some("alsa_output.usb-headset.monitor".into())),
            vec![
                "alsa_output.usb-headset.monitor".to_string(),
                DEFAULT_MONITOR.to_string()
            ]
        );
        // pactl failed: still a monitor, never an empty list that would leave the default source (microphone).
        assert_eq!(
            linux_monitor_candidates(None),
            vec![DEFAULT_MONITOR.to_string()]
        );
        // No duplicate when the detected name already is the default monitor.
        assert_eq!(
            linux_monitor_candidates(Some(DEFAULT_MONITOR.into())),
            vec![DEFAULT_MONITOR.to_string()]
        );
        for detected in [
            None,
            Some("speakers.monitor".to_string()),
            Some(DEFAULT_MONITOR.to_string()),
        ] {
            let candidates = linux_monitor_candidates(detected);
            assert!(!candidates.is_empty());
            assert!(
                candidates
                    .iter()
                    .all(|c| c.ends_with(".monitor") || c == DEFAULT_MONITOR),
                "{candidates:?}"
            );
            assert!(candidates.iter().all(|c| c != "@DEFAULT_SOURCE@"));
        }
    }

    #[test]
    fn only_a_known_new_default_sink_moves_the_capture() {
        let pinned = "alsa_output.speakers.monitor";
        assert!(!monitor_changed(pinned, Some(pinned)), "unchanged sink");
        assert!(
            monitor_changed(pinned, Some("alsa_output.usb-headset.monitor")),
            "switched sink"
        );
        assert!(
            !monitor_changed(pinned, None),
            "a pactl failure must not restart the capture"
        );
    }
}
