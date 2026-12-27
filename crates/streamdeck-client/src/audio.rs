use crate::audio_buffer::{AudioBuffer, AudioPacket, CHANNELS, FrameDecoder};
use crate::net::TelemetryStats;
use anyhow::{Result, bail};
use sdl2::AudioSubsystem;
use sdl2::audio::{AudioCallback, AudioDevice, AudioSpecDesired};
use std::ffi::{c_int, c_void};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(target_os = "windows")]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryA(lp_lib_file_name: *const std::ffi::c_char) -> *mut c_void;
    fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const std::ffi::c_char) -> *mut c_void;
    fn FreeLibrary(h_lib_module: *mut c_void) -> c_int;
}

unsafe fn open_opus_library() -> Result<*mut c_void> {
    #[cfg(target_os = "windows")]
    {
        for name in [c"opus.dll", c"libopus-0.dll", c"opus-0.dll"] {
            let h = unsafe { LoadLibraryA(name.as_ptr()) };
            if !h.is_null() {
                return Ok(h);
            }
        }
        bail!("Could not load opus.dll / libopus-0.dll")
    }
    #[cfg(not(target_os = "windows"))]
    {
        for name in [c"libopus.so.0", c"libopus.so"] {
            let h = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW) };
            if !h.is_null() {
                return Ok(h);
            }
        }
        let err = unsafe {
            let p = libc::dlerror();
            if p.is_null() {
                "unknown dlopen error".to_string()
            } else {
                std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        };
        bail!("Could not dlopen libopus.so.0: {err}")
    }
}

unsafe fn load_opus_symbol(handle: *mut c_void, name: &std::ffi::CStr) -> *mut c_void {
    #[cfg(target_os = "windows")]
    {
        unsafe { GetProcAddress(handle, name.as_ptr()) }
    }
    #[cfg(not(target_os = "windows"))]
    {
        unsafe { libc::dlsym(handle, name.as_ptr()) }
    }
}

unsafe fn close_opus_library(handle: *mut c_void) {
    #[cfg(target_os = "windows")]
    unsafe {
        FreeLibrary(handle);
    }
    #[cfg(not(target_os = "windows"))]
    unsafe {
        libc::dlclose(handle);
    }
}

type OpusDecoderCreateFn = unsafe extern "C" fn(fs: i32, channels: c_int, error: *mut c_int) -> *mut c_void;
type OpusDecodeFn = unsafe extern "C" fn(
    st: *mut c_void,
    data: *const u8,
    len: i32,
    pcm: *mut i16,
    frame_size: c_int,
    decode_fec: c_int,
) -> c_int;
type OpusDecoderDestroyFn = unsafe extern "C" fn(st: *mut c_void);

const SAMPLE_RATE: i32 = 48_000;
/// The longest frame Opus has (120 ms).
const MAX_FRAME_SAMPLES: usize = 5760;

/// libopus, loaded at run time so that the Deck uses its own build.
struct OpusDecoder {
    lib: *mut c_void,
    state: *mut c_void,
    decode_fn: OpusDecodeFn,
    destroy_fn: OpusDecoderDestroyFn,
    pcm: Vec<i16>,
    frame_samples: c_int,
}

// The decoder has no ties to the thread that created it, and only the audio thread uses it.
unsafe impl Send for OpusDecoder {}

impl OpusDecoder {
    fn new() -> Result<Self> {
        let lib = unsafe { open_opus_library()? };
        let [create, decode, destroy] = [c"opus_decoder_create", c"opus_decode", c"opus_decoder_destroy"]
            .map(|name| unsafe { load_opus_symbol(lib, name) });
        if create.is_null() || decode.is_null() || destroy.is_null() {
            unsafe { close_opus_library(lib) };
            bail!("libopus missing required opus_decoder_* symbols");
        }
        let create_fn: OpusDecoderCreateFn = unsafe { std::mem::transmute(create) };
        let mut err: c_int = 0;
        let state = unsafe { create_fn(SAMPLE_RATE, CHANNELS as c_int, &mut err) };
        if state.is_null() || err != 0 {
            unsafe { close_opus_library(lib) };
            bail!("opus_decoder_create failed (err={err})");
        }
        Ok(Self {
            lib,
            state,
            decode_fn: unsafe { std::mem::transmute::<*mut c_void, OpusDecodeFn>(decode) },
            destroy_fn: unsafe { std::mem::transmute::<*mut c_void, OpusDecoderDestroyFn>(destroy) },
            pcm: vec![0; MAX_FRAME_SAMPLES * CHANNELS],
            frame_samples: 480,
        })
    }
}

impl FrameDecoder for OpusDecoder {
    fn decode(&mut self, packet: Option<&[u8]>, out: &mut Vec<i16>) {
        let (data, len, room) = match packet {
            Some(p) => (p.as_ptr(), p.len() as i32, MAX_FRAME_SAMPLES as c_int),
            None => (std::ptr::null(), 0, self.frame_samples),
        };
        let n = unsafe { (self.decode_fn)(self.state, data, len, self.pcm.as_mut_ptr(), room, 0) };
        if n > 0 {
            if packet.is_some() {
                self.frame_samples = n;
            }
            out.extend_from_slice(&self.pcm[..n as usize * CHANNELS]);
        }
    }
}

impl Drop for OpusDecoder {
    fn drop(&mut self) {
        unsafe {
            (self.destroy_fn)(self.state);
            close_opus_library(self.lib);
        }
    }
}

/// Runs on the sound card's thread, so that neither drawing nor the network can hold it up.
struct Player {
    buffer: AudioBuffer<OpusDecoder>,
    packets: Receiver<(Instant, AudioPacket)>,
    batch: Vec<(Instant, AudioPacket)>,
    epoch: Option<Instant>,
    stats: Arc<Mutex<TelemetryStats>>,
    reported_at: Instant,
    /// Counts callbacks, so that the UI can tell a device that stopped asking for sound. Lock-free for this thread.
    callbacks: Arc<AtomicU64>,
    muted: Arc<AtomicBool>,
}

impl AudioCallback for Player {
    type Channel = i16;

    fn callback(&mut self, out: &mut [i16]) {
        self.callbacks.fetch_add(1, Ordering::Relaxed);
        let mut epoch = self.epoch;
        self.batch.clear();
        while let Ok(item) = self.packets.try_recv() {
            if let Some(cur) = epoch {
                if item.0 < cur {
                    epoch = Some(item.0);
                }
            } else {
                epoch = Some(item.0);
            }
            self.batch.push(item);
        }
        let now = Instant::now();
        let e = *epoch.get_or_insert(now);
        self.epoch = Some(e);
        for (at, packet) in self.batch.drain(..) {
            self.buffer.push(
                packet,
                at.saturating_duration_since(e).as_secs_f64() * 1000.0,
            );
        }
        self.buffer
            .fill(out, now.saturating_duration_since(e).as_secs_f64() * 1000.0);
        if self.muted.load(Ordering::Relaxed) {
            out.fill(0);
        }
        if now.saturating_duration_since(self.reported_at) >= Duration::from_secs(1)
            && let Ok(mut stats) = self.stats.try_lock()
        {
            let report = self.buffer.report();
            stats.interval.audio_delay_ms = report.delay_ms as f32;
            stats.interval.audio_concealed_ms += report.concealed_ms as f32;
            self.reported_at = now;
        }
    }
}

/// The packets the network hands to the sound card.
pub type AudioPackets = Receiver<(Instant, AudioPacket)>;

/// Why the sound could not start, with the packets handed back so that a later attempt can take them.
pub struct OpenFailed {
    pub error: anyhow::Error,
    pub packets: AudioPackets,
}

/// Stands in for packets that are already taken; SDL calls the player's constructor at most once, so it never does.
fn no_packets() -> AudioPackets {
    std::sync::mpsc::sync_channel(0).1
}

/// Plays until dropped.
pub struct AudioOutput {
    device: AudioDevice<Player>,
    callbacks: Arc<AtomicU64>,
    muted: Arc<AtomicBool>,
}

impl AudioOutput {
    pub fn open_with_mute(
        audio: &AudioSubsystem,
        packets: AudioPackets,
        stats: Arc<Mutex<TelemetryStats>>,
        muted: Arc<AtomicBool>,
    ) -> Result<Self, OpenFailed> {
        let decoder = match OpusDecoder::new() {
            Ok(decoder) => decoder,
            Err(error) => return Err(OpenFailed { error, packets }),
        };
        let spec = AudioSpecDesired {
            freq: Some(SAMPLE_RATE),
            channels: Some(CHANNELS as u8),
            samples: Some(240), // 5 ms
        };
        let now = Instant::now();
        let callbacks = Arc::new(AtomicU64::new(0));
        let muted_cb = Arc::clone(&muted);
        // SDL builds the player only once the device is open, so the packets stay here when it does not open.
        let mut packets = Some(packets);
        let opened = audio.open_playback(None, &spec, |_| Player {
            buffer: AudioBuffer::new(decoder),
            packets: packets.take().unwrap_or_else(no_packets),
            batch: Vec::with_capacity(64),
            epoch: None,
            stats,
            reported_at: now,
            callbacks: Arc::clone(&callbacks),
            muted: Arc::clone(&muted_cb),
        });
        match opened {
            Ok(device) => {
                device.resume();
                log::info!("Audio: {} samples per callback", device.spec().samples);
                Ok(Self { device, callbacks, muted })
            }
            Err(e) => Err(OpenFailed {
                error: anyhow::anyhow!("SDL2 open_playback failed: {e}"),
                packets: packets.unwrap_or_else(no_packets),
            }),
        }
    }

    /// Reopens with the same mute flag handle (or caller passes `muted`).
    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    /// How often the sound card has asked for sound so far.
    pub fn callback_count(&self) -> u64 {
        self.callbacks.load(Ordering::Relaxed)
    }

    /// Closes the device and hands back the packets, for opening it again.
    pub fn into_packets(self) -> AudioPackets {
        self.device.close_and_get_callback().packets
    }
}
