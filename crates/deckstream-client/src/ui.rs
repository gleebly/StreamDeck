use crate::audio::AudioOutput;
use crate::audio_buffer::AudioPacket;
use crate::decoder::{DecodedFrame, FrameMailbox, FrameOutput};
use crate::gl_video::{GlVideo, Planes};
use crate::hud::{draw_hud_pill, draw_text, text_width};
use crate::net::{InputSender, TelemetryStats};
use crate::pacing::Playout;
use crate::pointer::Pointer;
use crate::settings::Settings;
use anyhow::{Result, anyhow};
use deckstream_proto::packet::{GamepadState, HeldInput, InputEvent, buttons};
use deckstream_proto::wifi::WifiLink;
use sdl2::controller::{Axis, Button, GameController};
use sdl2::event::{Event, WindowEvent};
use sdl2::keyboard::Scancode;
use sdl2::mouse::MouseButton;
use sdl2::pixels::{Color, PixelFormatEnum};
use sdl2::rect::Rect;
use sdl2::render::{Canvas, Texture, TextureCreator};
use sdl2::video::{Window, WindowContext};
use std::collections::{HashMap, VecDeque};
use std::ffi::CStr;
use std::sync::{Arc, Mutex, mpsc::Receiver};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiExitReason {
    UserQuit,
    ReconnectNeeded,
    ReturnToLauncher,
}

/// How long a shortcut that ends the stream must be held.
const LEAVE_HOLD: Duration = Duration::from_millis(800);
/// How long the signal must stay weak before mentioning it, once per session.
const WEAK_WIFI_FOR: Duration = Duration::from_secs(10);

const BITRATE_PRESETS_KBPS: &[u32] = &[
    5_000, 10_000, 15_000, 25_000, 40_000, 65_000, 85_000, 100_000, 120_000,
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum PacingMode {
    UltraLowLag,
    AdaptiveSmooth,
    Vsync,
}

impl PacingMode {
    fn next(self) -> Self {
        match self {
            Self::UltraLowLag => Self::AdaptiveSmooth,
            Self::AdaptiveSmooth => Self::Vsync,
            Self::Vsync => Self::UltraLowLag,
        }
    }

    fn from_tag(tag: &str) -> Option<Self> {
        [Self::UltraLowLag, Self::AdaptiveSmooth, Self::Vsync].into_iter().find(|m| m.hud_tag() == tag)
    }

    fn hud_tag(self) -> &'static str {
        match self {
            Self::UltraLowLag => "LOW-LAG",
            Self::AdaptiveSmooth => "SMOOTH",
            Self::Vsync => "VSYNC",
        }
    }

    fn toast_label(self) -> &'static str {
        match self {
            Self::UltraLowLag => "PACING: ULTRA LOW-LAG",
            Self::AdaptiveSmooth => "PACING: ADAPTIVE SMOOTH",
            Self::Vsync => "PACING: SMOOTH VSYNC",
        }
    }
}

/// Long-lived SDL2 window, accelerated canvas, and merged Steam Deck controllers shared across
/// Launcher <-> Streaming sessions so switching games never flickers or drops focus in Gaming Mode!
pub struct SdlApp {
    /// High-quality video path; `None` means SDL's own 8-bit textures.
    /// Declared before `canvas` so its GL objects are freed while the context still exists.
    pub gl_video: Option<GlVideo>,
    /// What to ask the decoder for; lowered for good if the renderer turns out not to cope.
    pub frame_output: FrameOutput,
    pub settings: Settings,
    pub sdl: sdl2::Sdl,
    pub canvas: Canvas<Window>,
    pub event_pump: sdl2::EventPump,
    pub controller_sys: sdl2::GameControllerSubsystem,
    pub controllers: HashMap<u32, GameController>,
}

impl SdlApp {
    pub fn init(width: u32, height: u32, fullscreen: bool) -> Result<Self> {
        #[cfg(target_os = "linux")]
        if std::env::var_os("SDL_RENDER_DRIVER").is_none() {
            sdl2::hint::set("SDL_RENDER_DRIVER", "opengl");
        }
        sdl2::hint::set("SDL_RENDER_VSYNC", "0");
        sdl2::hint::set("SDL_RENDER_SCALE_QUALITY", "best");
        sdl2::hint::set("SDL_RENDER_BATCHING", "1");
        sdl2::hint::set("SDL_VIDEO_X11_NET_WM_BYPASS_COMPOSITOR", "0");
        sdl2::hint::set("SDL_JOYSTICK_ALLOW_BACKGROUND_EVENTS", "1");
        sdl2::hint::set("SDL_GAMECONTROLLER_ALLOW_STEAM_VIRTUAL_GAMEPAD", "1");

        let sdl = sdl2::init().map_err(|e| anyhow!("SDL2 init failed: {e}"))?;
        let video = sdl.video().map_err(|e| anyhow!("SDL2 video failed: {e}"))?;
        let controller_sys = sdl
            .game_controller()
            .map_err(|e| anyhow!("SDL2 game_controller failed: {e}"))?;

        // CRITICAL FOR STEAM DECK OLED: Match host BT.709 colorimetry instead of SDL2's default SDTV BT.601!
        unsafe {
            sdl2::sys::SDL_SetYUVConversionMode(
                sdl2::sys::SDL_YUV_CONVERSION_MODE::SDL_YUV_CONVERSION_BT709,
            );
        }

        let open_canvas = || -> Result<Canvas<Window>> {
            let mut win_builder = video.window("DeckStream", width, height);
            win_builder.position_centered().resizable();
            if fullscreen {
                win_builder.fullscreen_desktop();
            }
            let window = win_builder.build().map_err(|e| anyhow!("Window create failed: {e}"))?;
            window.into_canvas().accelerated().build().map_err(|e| {
                anyhow!("Canvas create failed (SDL_VIDEODRIVER={:?}): {e}", std::env::var("SDL_VIDEODRIVER").ok())
            })
        };
        // On X11 (Gaming Mode) SDL prefers GLX, which cannot show the decoder's surfaces without copying.
        const FORCE_EGL: &str = "SDL_VIDEO_X11_FORCE_EGL";
        sdl2::hint::set(FORCE_EGL, "1");
        let canvas = match open_canvas() {
            Ok(canvas) => canvas,
            Err(e) => {
                log::warn!("{e:#}; retrying without EGL");
                sdl2::hint::set(FORCE_EGL, "0");
                open_canvas()?
            }
        };
        log::info!("SDL2 renderer active: {} on {}", canvas.info().name, video.current_video_driver());

        let gl_video = GlVideo::new(&canvas)
            .inspect_err(|e| log::warn!("Using basic 8-bit SDL video output: {e:#}"))
            .ok();

        let frame_output = match &gl_video {
            Some(gl) if gl.can_import() => FrameOutput::DmaBuf,
            Some(_) => FrameOutput::TenBit,
            None => FrameOutput::Nv12,
        };
        log::info!("Video frames reach the screen as {frame_output:?}");

        let mut controllers: HashMap<u32, GameController> = HashMap::new();
        let num_joys = controller_sys.num_joysticks().unwrap_or(0);
        for id in 0..num_joys {
            if controller_sys.is_game_controller(id)
                && let Ok(gc) = controller_sys.open(id)
            {
                let iid = gc.instance_id();
                log::info!(
                    "Opened GameController [instance={iid}]: {} (mapping={})",
                    gc.name(),
                    gc.mapping()
                );
                controllers.insert(iid, gc);
            }
        }

        let event_pump = sdl
            .event_pump()
            .map_err(|e| anyhow!("SDL2 event_pump failed: {e}"))?;

        Ok(Self {
            sdl,
            canvas,
            event_pump,
            controller_sys,
            controllers,
            frame_output,
            gl_video,
            settings: Settings::load(),
        })
    }

    pub fn handle_controller_hotplug(&mut self, ev: &Event) {
        match *ev {
            Event::ControllerDeviceAdded { which, .. } => {
                if let Ok(gc) = self.controller_sys.open(which) {
                    let iid = gc.instance_id();
                    if let std::collections::hash_map::Entry::Vacant(e) = self.controllers.entry(iid) {
                        log::info!("Hot-plugged GameController [instance={iid}]: {}", gc.name());
                        e.insert(gc);
                    }
                }
            }
            Event::ControllerDeviceRemoved { which, .. }
                if self.controllers.remove(&which).is_some() =>
            {
                log::info!("Removed GameController [instance={which}]");
            }
            _ => {}
        }
    }

    pub fn stop_all_rumble(&mut self) {
        for gc in self.controllers.values_mut() {
            let _ = gc.set_rumble(0, 0, 0);
        }
    }

    /// Renders a sleek midnight OLED splash card (used while connecting or launching a game).
    pub fn show_status_splash(&mut self, headline: &str, detail: &str, accent: Color) {
        let (w, h) = self.canvas.output_size().unwrap_or((1280, 800));
        self.canvas.set_draw_color(Color::RGB(9, 13, 22));
        self.canvas.clear();

        let card_w = (w.saturating_sub(120)).min(760);
        let card_h = 156u32;
        let cx = ((w.saturating_sub(card_w)) / 2) as i32;
        let cy = ((h.saturating_sub(card_h)) / 2) as i32;

        self.canvas.set_blend_mode(sdl2::render::BlendMode::Blend);
        self.canvas.set_draw_color(Color::RGBA(16, 23, 38, 240));
        let _ = self.canvas.fill_rect(Rect::new(cx, cy, card_w, card_h));
        self.canvas.set_draw_color(accent);
        let _ = self.canvas.fill_rect(Rect::new(cx, cy, card_w, 4));
        self.canvas.set_draw_color(Color::RGBA(255, 255, 255, 36));
        let _ = self.canvas.draw_rect(Rect::new(cx, cy, card_w, card_h));

        let title_w = text_width(headline, 3);
        draw_text(
            &mut self.canvas,
            cx + ((card_w as i32 - title_w) / 2).max(20),
            cy + 40,
            3,
            headline,
            Color::RGB(238, 244, 252),
        );

        let det_w = text_width(detail, 2);
        draw_text(
            &mut self.canvas,
            cx + ((card_w as i32 - det_w) / 2).max(20),
            cy + 96,
            2,
            detail,
            accent,
        );

        self.canvas.present();
        self.event_pump.pump_events();
    }
}

/// Far longer than the router's scans of other channels (0.2 s), which need no explaining.
const STALL_NOTICE_AFTER: Duration = Duration::from_millis(1500);

/// What to tell the player when the picture has stood still for `still_for`, so that a long freeze is not a
/// mystery to press buttons at. A frozen game still sends its picture; so do a loading screen and a menu.
fn stall_notice(still_for: Duration, st: &TelemetryStats) -> Option<String> {
    if still_for < STALL_NOTICE_AFTER {
        return None;
    }
    let why = if st.silent_ms >= 1000 {
        "NOTHING ARRIVES FROM THE PC".to_string()
    } else if st.rtt_ms >= 300.0 {
        format!("THE WI-FI DELAYS IT BY {:.1} S", st.rtt_ms / 1000.0)
    } else if st.loss_pct >= 10.0 {
        format!("THE WI-FI LOSES {:.0}% OF IT", st.loss_pct)
    } else {
        "THE PC SENDS NO NEW PICTURE".to_string()
    };
    Some(format!("NO NEW PICTURE FOR {} S - {why}", still_for.as_secs()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HudChord {
    Idle,
    Pressed,
    Cancelled,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HudMode {
    Compact,
    Detailed,
    Off,
}

impl HudMode {
    fn next(self) -> Self {
        match self {
            Self::Compact => Self::Detailed,
            Self::Detailed => Self::Off,
            Self::Off => Self::Compact,
        }
    }

    fn from_label(label: &str) -> Option<Self> {
        [Self::Compact, Self::Detailed, Self::Off].into_iter().find(|m| m.label() == label)
    }

    fn label(self) -> &'static str {
        match self {
            Self::Compact => "HUD: COMPACT",
            Self::Detailed => "HUD: DETAILED",
            Self::Off => "HUD: OFF",
        }
    }
}

unsafe extern "C" {
    fn SDL_RenderSetVSync(renderer: *mut sdl2::sys::SDL_Renderer, vsync: libc::c_int) -> libc::c_int;
    fn SDL_SetTextureScaleMode(texture: *mut sdl2::sys::SDL_Texture, scale_mode: libc::c_int) -> libc::c_int;
}

const SDL_SCALE_MODE_BEST: libc::c_int = 2;

#[derive(Clone, Copy, PartialEq, Eq)]
enum UploadMode {
    Nv12,
    Iyuv,
}

struct VideoTexture<'a> {
    tex: Texture<'a>,
    width: u32,
    height: u32,
    mode: UploadMode,
    u_scratch: Vec<u8>,
    v_scratch: Vec<u8>,
}

fn sdl_error_string() -> String {
    unsafe {
        let p = sdl2::sys::SDL_GetError();
        if p.is_null() {
            "unknown SDL error".to_string()
        } else {
            CStr::from_ptr(p).to_string_lossy().into_owned()
        }
    }
}

impl<'a> VideoTexture<'a> {
    fn create(creator: &'a TextureCreator<WindowContext>, width: u32, height: u32) -> Result<Self> {
        let w = width.max(2) & !1;
        let h = height.max(2) & !1;
        match creator.create_texture_streaming(PixelFormatEnum::NV12, w, h) {
            Ok(tex) => {
                unsafe {
                    let _ = SDL_SetTextureScaleMode(tex.raw(), SDL_SCALE_MODE_BEST);
                }
                log::info!("Created hardware NV12 streaming texture ({w}x{h}, scale=best)");
                Ok(Self {
                    tex,
                    width: w,
                    height: h,
                    mode: UploadMode::Nv12,
                    u_scratch: Vec::new(),
                    v_scratch: Vec::new(),
                })
            }
            Err(e) => {
                log::warn!("NV12 texture unsupported ({e}); falling back to IYUV planar texture ({w}x{h})");
                let tex = creator
                    .create_texture_streaming(PixelFormatEnum::IYUV, w, h)
                    .map_err(|e2| anyhow!("Both NV12 and IYUV textures failed: {e2}"))?;
                unsafe {
                    let _ = SDL_SetTextureScaleMode(tex.raw(), SDL_SCALE_MODE_BEST);
                }
                Ok(Self {
                    tex,
                    width: w,
                    height: h,
                    mode: UploadMode::Iyuv,
                    u_scratch: vec![128; (w as usize / 2) * (h as usize / 2)],
                    v_scratch: vec![128; (w as usize / 2) * (h as usize / 2)],
                })
            }
        }
    }

    /// Uploads a frame, falling back to IYUV if NV12 upload ever errors. 10-bit frames lose their low bits here.
    fn upload(&mut self, creator: &'a TextureCreator<WindowContext>, frame: &DecodedFrame) -> Result<()> {
        frame
            .with_planes(|p| {
                if p.ten_bit {
                    if !p.y_stride.is_multiple_of(2) || !p.uv_stride.is_multiple_of(2) {
                        anyhow::bail!("Odd 10-bit strides {}/{}", p.y_stride, p.uv_stride);
                    }
                    let high = |plane: &[u8]| {
                        plane
                            .iter()
                            .skip(1)
                            .step_by(2)
                            .copied()
                            .collect::<Vec<u8>>()
                    };
                    let (y, uv) = (high(p.y), high(p.uv));
                    let (y_stride, uv_stride) = (p.y_stride / 2, p.uv_stride / 2);
                    self.upload_nv12(creator, &Planes { ten_bit: false, y: &y, y_stride, uv: &uv, uv_stride, ..*p })
                } else {
                    self.upload_nv12(creator, p)
                }
            })
            .ok_or_else(|| anyhow!("failed to map decoded video planes"))?
    }

    fn upload_nv12(&mut self, creator: &'a TextureCreator<WindowContext>, p: &Planes) -> Result<()> {
        let fw = p.width.max(2) & !1;
        let fh = p.height.max(2) & !1;
        let (w, h) = (fw as usize, fh as usize);
        if p.y_stride < w
            || p.uv_stride < w
            || p.y.len() < p.y_stride * (h - 1) + w
            || p.uv.len() < p.uv_stride * (h / 2 - 1) + w
        {
            anyhow::bail!(
                "Invalid NV12 plane bounds {}x{} (strides {}/{}, lens {}/{})",
                w,
                h,
                p.y_stride,
                p.uv_stride,
                p.y.len(),
                p.uv.len()
            );
        }
        if fw != self.width || fh != self.height {
            self.recreate(creator, self.mode, fw, fh)?;
        }

        if self.mode == UploadMode::Nv12 {
            let rc = unsafe {
                sdl2::sys::SDL_UpdateNVTexture(
                    self.tex.raw(),
                    std::ptr::null(),
                    p.y.as_ptr(),
                    p.y_stride as libc::c_int,
                    p.uv.as_ptr(),
                    p.uv_stride as libc::c_int,
                )
            };
            if rc == 0 {
                return Ok(());
            }
            log::error!(
                "SDL_UpdateNVTexture failed (rc={rc}: {}) — switching automatically to IYUV fallback!",
                sdl_error_string()
            );
            self.recreate(creator, UploadMode::Iyuv, fw, fh)?;
        }

        // IYUV planar upload: de-interleave NV12 UV -> U & V planes
        let cw = (fw / 2) as usize;
        let ch = (fh / 2) as usize;
        self.u_scratch.resize(cw * ch, 128);
        self.v_scratch.resize(cw * ch, 128);
        for row in 0..ch {
            let src_off = row * p.uv_stride;
            let dst_off = row * cw;
            if let Some(src) = p.uv.get(src_off..src_off + cw * 2) {
                for (x, uv) in src.as_chunks::<2>().0.iter().enumerate() {
                    self.u_scratch[dst_off + x] = uv[0];
                    self.v_scratch[dst_off + x] = uv[1];
                }
            }
        }
        let rc = unsafe {
            sdl2::sys::SDL_UpdateYUVTexture(
                self.tex.raw(),
                std::ptr::null(),
                p.y.as_ptr(),
                p.y_stride as libc::c_int,
                self.u_scratch.as_ptr(),
                cw as libc::c_int,
                self.v_scratch.as_ptr(),
                cw as libc::c_int,
            )
        };
        if rc != 0 {
            log::error!("SDL_UpdateYUVTexture failed (rc={rc}: {})", sdl_error_string());
        }
        Ok(())
    }

    fn recreate(
        &mut self,
        creator: &'a TextureCreator<WindowContext>,
        mode: UploadMode,
        width: u32,
        height: u32,
    ) -> Result<()> {
        let format = match mode {
            UploadMode::Nv12 => PixelFormatEnum::NV12,
            UploadMode::Iyuv => PixelFormatEnum::IYUV,
        };
        let tex = creator
            .create_texture_streaming(format, width, height)
            .map_err(|e| anyhow!("{format:?} texture {width}x{height} failed: {e}"))?;
        unsafe {
            let _ = SDL_SetTextureScaleMode(tex.raw(), SDL_SCALE_MODE_BEST);
        }
        self.tex = tex;
        self.mode = mode;
        self.width = width;
        self.height = height;
        Ok(())
    }
}

/// Where decoded frames go: the OpenGL renderer, or SDL's textures if that is unavailable or ever fails.
struct VideoOutput<'a> {
    creator: &'a TextureCreator<WindowContext>,
    fallback: Option<VideoTexture<'a>>,
    /// Surfaces the GPU may still be reading; the decoder reuses them once they are dropped.
    in_use: [Option<DecodedFrame>; 2],
}

impl<'a> VideoOutput<'a> {
    /// Returns false if the decoder has to be reopened to produce frames this output can take.
    fn show(&mut self, app: &mut SdlApp, frame: DecodedFrame) -> Result<bool> {
        #[cfg(target_os = "linux")]
        if frame.is_dmabuf() {
            let imported = match (&mut app.gl_video, frame.dma_picture()) {
                (Some(gl), Some(p)) => gl.import(&app.canvas, &p),
                _ => Err(anyhow!("unexpected surface layout")),
            };
            if let Err(e) = imported {
                log::error!("Zero-copy video failed ({e:#}); reconnecting without it");
                app.frame_output = if app.gl_video.is_some() {
                    FrameOutput::TenBit
                } else {
                    FrameOutput::Nv12
                };
                return Ok(false);
            }
            self.in_use = [Some(frame), self.in_use[0].take()];
            return Ok(true);
        }
        if let Some(gl) = &mut app.gl_video {
            match frame.with_planes(|p| gl.upload(&app.canvas, p)) {
                Some(Ok(())) => return Ok(true),
                None => {
                    log::warn!("Failed to map video frame planes; skipping frame");
                    return Ok(true);
                }
                Some(Err(e)) => {
                    log::error!("OpenGL video failed ({e:#}); switching to SDL video output");
                    app.gl_video = None;
                    app.frame_output = FrameOutput::Nv12;
                }
            }
        }
        if self.fallback.is_none() {
            self.fallback = Some(VideoTexture::create(self.creator, frame.width, frame.height)?);
        }
        self.fallback.as_mut().map_or(Ok(()), |t| t.upload(self.creator, &frame))?;
        Ok(true)
    }

    /// Where the picture is drawn in the window, in window coordinates (those of mouse events): x, y, width, height.
    fn picture_rect(&self, app: &SdlApp) -> Option<(i32, i32, u32, u32)> {
        let (w, h) = match &app.gl_video {
            Some(gl) => gl.size()?,
            None => self.fallback.as_ref().map(|t| (t.width, t.height))?,
        };
        let (win_w, win_h) = app.canvas.window().size();
        let r = fit_aspect(w, h, win_w, win_h);
        Some((r.x(), r.y(), r.width(), r.height()))
    }

    /// Returns true if zero-copy OpenGL output failed and a reconnect is needed to reopen the decoder.
    fn draw(&mut self, app: &mut SdlApp) -> bool {
        let Ok((win_w, win_h)) = app.canvas.output_size() else {
            return false;
        };
        if let Some(gl) = &mut app.gl_video {
            let Some((w, h)) = gl.size() else {
                return false;
            };
            if let Err(e) = gl.draw(&app.canvas, fit_aspect(w, h, win_w, win_h)) {
                log::error!("OpenGL video failed ({e:#}); switching to SDL video output");
                let was_dmabuf = app.frame_output == FrameOutput::DmaBuf;
                app.gl_video = None;
                app.frame_output = FrameOutput::Nv12;
                return was_dmabuf;
            }
        } else if let Some(t) = &self.fallback
            && let Err(e) = app.canvas.copy(&t.tex, None, Some(fit_aspect(t.width, t.height, win_w, win_h)))
        {
            log::error!("canvas.copy failed: {e}");
        }
        false
    }
}

fn read_controller_state(gc: &GameController) -> GamepadState {
    let mut mask = 0u32;
    let checks: &[(Button, u32)] = &[
        (Button::A, buttons::A),
        (Button::B, buttons::B),
        (Button::X, buttons::X),
        (Button::Y, buttons::Y),
        (Button::LeftShoulder, buttons::LB),
        (Button::RightShoulder, buttons::RB),
        (Button::Back, buttons::BACK),
        (Button::Start, buttons::START),
        (Button::Guide, buttons::GUIDE),
        (Button::LeftStick, buttons::LSTICK),
        (Button::RightStick, buttons::RSTICK),
        (Button::DPadUp, buttons::DPAD_UP),
        (Button::DPadDown, buttons::DPAD_DOWN),
        (Button::DPadLeft, buttons::DPAD_LEFT),
        (Button::DPadRight, buttons::DPAD_RIGHT),
    ];
    for &(btn, bit) in checks {
        if gc.button(btn) {
            mask |= bit;
        }
    }

    let lt = ((gc.axis(Axis::TriggerLeft).max(0) as i32 * 255) / 32767) as u8;
    let rt = ((gc.axis(Axis::TriggerRight).max(0) as i32 * 255) / 32767) as u8;

    GamepadState {
        buttons: mask,
        lx: gc.axis(Axis::LeftX),
        ly: gc.axis(Axis::LeftY),
        rx: gc.axis(Axis::RightX),
        ry: gc.axis(Axis::RightY),
        lt,
        rt,
    }
}

/// Merges ALL open SDL2 GameControllers (fixes Steam Deck Gaming Mode exposing BOTH raw hidraw +
/// Steam Virtual Gamepad so every button and every shortcut chord works 100% reliably!).
pub fn read_merged_controllers(controllers: &HashMap<u32, GameController>) -> Option<GamepadState> {
    if controllers.is_empty() {
        return None;
    }
    let mut merged = GamepadState::default();
    for gc in controllers.values() {
        let s = read_controller_state(gc);
        merged.buttons |= s.buttons;
        if s.lx.saturating_abs() > merged.lx.saturating_abs() {
            merged.lx = s.lx;
        }
        if s.ly.saturating_abs() > merged.ly.saturating_abs() {
            merged.ly = s.ly;
        }
        if s.rx.saturating_abs() > merged.rx.saturating_abs() {
            merged.rx = s.rx;
        }
        if s.ry.saturating_abs() > merged.ry.saturating_abs() {
            merged.ry = s.ry;
        }
        merged.lt = merged.lt.max(s.lt);
        merged.rt = merged.rt.max(s.rt);
    }
    Some(merged)
}

fn scancode_to_linux_key(sc: Scancode) -> Option<u16> {
    Some(match sc {
        Scancode::Escape => 1,
        Scancode::Num1 => 2,
        Scancode::Num2 => 3,
        Scancode::Num3 => 4,
        Scancode::Num4 => 5,
        Scancode::Num5 => 6,
        Scancode::Num6 => 7,
        Scancode::Num7 => 8,
        Scancode::Num8 => 9,
        Scancode::Num9 => 10,
        Scancode::Num0 => 11,
        Scancode::Minus => 12,
        Scancode::Equals => 13,
        Scancode::Backspace => 14,
        Scancode::Tab => 15,
        Scancode::Q => 16,
        Scancode::W => 17,
        Scancode::E => 18,
        Scancode::R => 19,
        Scancode::T => 20,
        Scancode::Y => 21,
        Scancode::U => 22,
        Scancode::I => 23,
        Scancode::O => 24,
        Scancode::P => 25,
        Scancode::LeftBracket => 26,
        Scancode::RightBracket => 27,
        Scancode::Return => 28,
        Scancode::LCtrl => 29,
        Scancode::A => 30,
        Scancode::S => 31,
        Scancode::D => 32,
        Scancode::F => 33,
        Scancode::G => 34,
        Scancode::H => 35,
        Scancode::J => 36,
        Scancode::K => 37,
        Scancode::L => 38,
        Scancode::Semicolon => 39,
        Scancode::Apostrophe => 40,
        Scancode::Grave => 41,
        Scancode::LShift => 42,
        Scancode::Backslash => 43,
        Scancode::Z => 44,
        Scancode::X => 45,
        Scancode::C => 46,
        Scancode::V => 47,
        Scancode::B => 48,
        Scancode::N => 49,
        Scancode::M => 50,
        Scancode::Comma => 51,
        Scancode::Period => 52,
        Scancode::Slash => 53,
        Scancode::RShift => 54,
        Scancode::LAlt => 56,
        Scancode::Space => 57,
        Scancode::CapsLock => 58,
        Scancode::F1 => 59,
        Scancode::F2 => 60,
        Scancode::F3 => 61,
        Scancode::F4 => 62,
        Scancode::F5 => 63,
        Scancode::F6 => 64,
        Scancode::F7 => 65,
        Scancode::F8 => 66,
        Scancode::F9 => 67,
        Scancode::F10 => 68,
        Scancode::NumLockClear => 69,
        Scancode::ScrollLock => 70,
        Scancode::Kp7 => 71,
        Scancode::Kp8 => 72,
        Scancode::Kp9 => 73,
        Scancode::KpMinus => 74,
        Scancode::Kp4 => 75,
        Scancode::Kp5 => 76,
        Scancode::Kp6 => 77,
        Scancode::KpPlus => 78,
        Scancode::Kp1 => 79,
        Scancode::Kp2 => 80,
        Scancode::Kp3 => 81,
        Scancode::Kp0 => 82,
        Scancode::KpPeriod => 83,
        Scancode::F11 => 87,
        Scancode::F12 => 88,
        Scancode::KpEnter => 96,
        Scancode::RCtrl => 97,
        Scancode::KpDivide => 98,
        Scancode::PrintScreen => 99,
        Scancode::RAlt => 100,
        Scancode::Home => 102,
        Scancode::Up => 103,
        Scancode::PageUp => 104,
        Scancode::Left => 105,
        Scancode::Right => 106,
        Scancode::End => 107,
        Scancode::Down => 108,
        Scancode::PageDown => 109,
        Scancode::Insert => 110,
        Scancode::Delete => 111,
        Scancode::Pause => 119,
        Scancode::LGui => 125,
        Scancode::RGui => 126,
        Scancode::Application => 127,
        Scancode::KpMultiply => 55,
        _ => return None,
    })
}

fn nearest_bitrate_preset_idx(max_bitrate_kbps: u32) -> usize {
    BITRATE_PRESETS_KBPS
        .iter()
        .enumerate()
        .min_by_key(|(_, p)| p.abs_diff(max_bitrate_kbps))
        .map(|(i, _)| i)
        .unwrap_or(3)
}

#[allow(clippy::too_many_arguments)]
pub fn run_ui_session(
    app: &mut SdlApp,
    target_fps: u16,
    initial_max_bitrate_kbps: u32,
    initial_show_hud: bool,
    enable_audio: bool,
    has_launcher: bool,
    mailbox: Arc<FrameMailbox>,
    audio_rx: Receiver<(Instant, AudioPacket)>,
    rumble_rx: Receiver<(u16, u16, u16)>,
    mut input_sender: InputSender,
    stats: Arc<Mutex<TelemetryStats>>,
) -> Result<UiExitReason> {
    #[cfg(target_os = "linux")]
    unsafe {
        libc::prctl(libc::PR_SET_TIMERSLACK, 1, 0, 0, 0);
    }
    let mut pacing_mode =
        app.settings.pacing.as_deref().and_then(PacingMode::from_tag).unwrap_or(PacingMode::AdaptiveSmooth);
    unsafe {
        let _ = SDL_RenderSetVSync(app.canvas.raw(), i32::from(pacing_mode == PacingMode::Vsync));
    }

    let _audio = if enable_audio {
        let opened = app.sdl.audio().map_err(anyhow::Error::msg).and_then(|a| AudioOutput::open(&a, audio_rx, stats.clone()));
        opened.inspect_err(|e| log::warn!("No sound ({e}); continuing with video only")).ok()
    } else {
        None
    };

    let texture_creator = app.canvas.texture_creator();
    let mut video_out = VideoOutput { creator: &texture_creator, fallback: None, in_use: [None, None] };

    let mut held = HeldInput::default();
    let mut held_sent = Instant::now();
    let mut pointer = Pointer::default();
    let mut told_where_the_pointer_goes = false;
    let mut last_mouse_sent = Instant::now();
    // The PC draws its pointer into the picture. A second one on the Deck, somewhere else, only confuses.
    let cursor_was_showing = app.sdl.mouse().is_cursor_showing();
    app.sdl.mouse().show_cursor(false);
    let mut last_gp = GamepadState::default();
    let mut last_gp_sent = Instant::now();
    let mut had_controller = !app.controllers.is_empty();
    let mut suppressed_until_release: u32 = 0;
    let mut last_present: Option<Instant> = None;
    let mut has_video = false;
    let mut last_new_frame_at = Instant::now();
    let mut force_redraw = true;

    // Live Steam Deck chord state, 3-mode HUD, 3-mode Frame Pacing & toast notifications
    let default_hud = if initial_show_hud {
        HudMode::Compact
    } else {
        HudMode::Off
    };
    let mut hud_mode = if !initial_show_hud {
        HudMode::Off
    } else {
        app.settings
            .hud
            .as_deref()
            .and_then(HudMode::from_label)
            .unwrap_or(default_hud)
    };
    let mut playout = Playout::new(Instant::now(), target_fps);
    let mut held_frames: VecDeque<(Instant, DecodedFrame)> = VecDeque::new();
    let mut hud_chord = HudChord::Idle;
    let mut bitrate_chord_armed = true;
    let mut keyframe_chord_armed = true;
    let mut leaving: Option<(UiExitReason, Instant)> = None;
    let mut weak_wifi_since: Option<Instant> = None;
    let mut warned_about_wifi = false;
    let mut vsync_chord_armed = true;
    let mut help_chord_armed = true;
    let mut preset_idx: usize = nearest_bitrate_preset_idx(initial_max_bitrate_kbps);
    let mut toast: Option<(String, Instant, Duration)> = None;
    let mut last_timing_log = Instant::now();
    let mut events: Vec<Event> = Vec::with_capacity(16);

    let result: Result<UiExitReason> = (|| loop {
        let is_wifi_rtt = {
            let st = stats.lock().unwrap();
            if !st.connected {
                return Ok(UiExitReason::ReconnectNeeded);
            }
            match st.wifi.filter(WifiLink::is_weak) {
                Some(wifi) => {
                    let since = *weak_wifi_since.get_or_insert_with(Instant::now);
                    if !warned_about_wifi && has_video && since.elapsed() > WEAK_WIFI_FOR {
                        warned_about_wifi = true;
                        let band = wifi.band().to_ascii_uppercase();
                        toast = Some((
                            format!("WEAK {band} WI-FI ({} DBM): EXPECT HITCHES", wifi.signal_dbm),
                            Instant::now(),
                            Duration::from_secs(5),
                        ));
                        force_redraw = true;
                    }
                }
                None => weak_wifi_since = None,
            }
            if let (Some(e), FrameOutput::DmaBuf) = (&st.decoder_error, app.frame_output) {
                log::error!("Decoder failed with zero-copy output ({e}); reconnecting without it");
                app.frame_output = FrameOutput::TenBit;
                input_sender.send_disconnect();
                return Ok(UiExitReason::ReconnectNeeded);
            }
            st.rtt_ms >= 2.0
        };

        // Forward real-time hardware Force Feedback (FF_RUMBLE) to Steam Deck HD haptics!
        while let Ok((low, high, dur_ms)) = rumble_rx.try_recv() {
            for gc in app.controllers.values_mut() {
                let _ = gc.set_rumble(low, high, dur_ms as u32);
            }
        }

        events.extend(app.event_pump.poll_iter());
        for event in events.drain(..) {
            match event {
                Event::Quit { .. } => {
                    app.stop_all_rumble();
                    input_sender.send_disconnect();
                    return Ok(UiExitReason::UserQuit);
                }
                Event::ControllerDeviceAdded { .. } | Event::ControllerDeviceRemoved { .. } => {
                    app.handle_controller_hotplug(&event);
                }
                Event::KeyDown {
                    scancode: Some(sc),
                    keymod,
                    repeat: false,
                    ..
                } => {
                    if sc == Scancode::F3 {
                        hud_mode = hud_mode.next();
                        app.settings.hud = Some(hud_mode.label().to_string());
                        app.settings.save();
                        toast = Some((hud_mode.label().to_string(), Instant::now(), Duration::from_secs(2)));
                        force_redraw = true;
                        continue;
                    }
                    let ctrl_shift = keymod
                        .intersects(sdl2::keyboard::Mod::LCTRLMOD | sdl2::keyboard::Mod::RCTRLMOD)
                        && keymod.intersects(
                            sdl2::keyboard::Mod::LSHIFTMOD | sdl2::keyboard::Mod::RSHIFTMOD,
                        );
                    if sc == Scancode::Q && ctrl_shift {
                        input_sender.send_disconnect();
                        return Ok(UiExitReason::UserQuit);
                    }
                    if has_launcher && sc == Scancode::L && ctrl_shift {
                        input_sender.send_disconnect();
                        return Ok(UiExitReason::ReturnToLauncher);
                    }
                    if let Some(code) = scancode_to_linux_key(sc) {
                        held.set_key(code, true);
                        input_sender.send_input(
                            InputEvent::Key {
                                linux_keycode: code,
                                pressed: true,
                            },
                            true,
                        );
                    }
                }
                Event::KeyUp {
                    scancode: Some(sc), ..
                } => {
                    if sc == Scancode::F3 {
                        continue;
                    }
                    if let Some(code) = scancode_to_linux_key(sc) {
                        held.set_key(code, false);
                        input_sender.send_input(
                            InputEvent::Key {
                                linux_keycode: code,
                                pressed: false,
                            },
                            true,
                        );
                    }
                }
                // The Steam menu opened, say: whatever is let go from here on, we are not told.
                Event::Window { win_event: WindowEvent::FocusLost, .. } => {
                    held = HeldInput::default();
                    input_sender.send_input(InputEvent::Held(held), true);
                    held_sent = Instant::now();
                }
                Event::Window {
                    win_event:
                        WindowEvent::Resized(..) | WindowEvent::SizeChanged(..) | WindowEvent::Exposed,
                    ..
                } => {
                    force_redraw = true;
                }
                // Steam turns a touch into the pointer jumping to the finger, then a click: the position carries it.
                Event::MouseMotion { x, y, xrel, yrel, .. } => {
                    pointer.moved(xrel, yrel);
                    pointer.place(x, y, video_out.picture_rect(app));
                }
                Event::MouseButtonDown { mouse_btn, x, y, .. } => {
                    match mouse_btn {
                        MouseButton::Left => held.mouse_buttons |= 1,
                        MouseButton::Right => held.mouse_buttons |= 2,
                        MouseButton::Middle => held.mouse_buttons |= 4,
                        _ => {}
                    }
                    pointer.place(x, y, video_out.picture_rect(app));
                    input_sender.send_input(pointer.message(0, held.mouse_buttons), true);
                    last_mouse_sent = Instant::now();
                }
                Event::MouseButtonUp { mouse_btn, x, y, .. } => {
                    match mouse_btn {
                        MouseButton::Left => held.mouse_buttons &= !1,
                        MouseButton::Right => held.mouse_buttons &= !2,
                        MouseButton::Middle => held.mouse_buttons &= !4,
                        _ => {}
                    }
                    pointer.place(x, y, video_out.picture_rect(app));
                    input_sender.send_input(pointer.message(0, held.mouse_buttons), true);
                    last_mouse_sent = Instant::now();
                }
                Event::MouseWheel { y, mouse_x, mouse_y, .. } => {
                    pointer.place(mouse_x, mouse_y, video_out.picture_rect(app));
                    input_sender.send_input(pointer.message(y.clamp(-127, 127) as i8, held.mouse_buttons), false);
                    last_mouse_sent = Instant::now();
                }
                _ => {}
            }
        }

        // Flush coalesced mouse motion (250Hz on Wi-Fi, 500Hz on Wired — avoids 1000Hz Wi-Fi uplink floods!)
        let mouse_min_gap = if is_wifi_rtt {
            Duration::from_millis(4)
        } else {
            Duration::from_millis(2)
        };
        if pointer.has_news() && last_mouse_sent.elapsed() >= mouse_min_gap {
            input_sender.send_input(pointer.message(0, held.mouse_buttons), false);
            last_mouse_sent = Instant::now();
        }
        if !told_where_the_pointer_goes && let Some(at) = pointer.at() {
            told_where_the_pointer_goes = true;
            let window = app.canvas.window().size();
            log::info!(
                "The pointer goes to the PC by position: first at {at:?} of 65535, picture {:?} in the {}x{} window",
                video_out.picture_rect(app),
                window.0,
                window.1
            );
        }

        if held_sent.elapsed() >= Duration::from_millis(100) {
            input_sender.send_input(InputEvent::Held(held), false);
            held_sent = Instant::now();
        }

        // Poll ALL merged Steam Deck controllers + intercept DeckStream chords cleanly (no leaking to game!)
        if let Some(mut gp) = read_merged_controllers(&app.controllers) {
            let lb_rb = buttons::LB | buttons::RB;
            let holding_lb_rb = (gp.buttons & lb_rb) == lb_rb;
            let mut suppress_mask = 0u32;

            // 1. Leaving the stream takes a short hold: games use LB + RB too, and an accidental tap ends the game's
            // picture. Quit: Menu + View. Launcher: A. Reconnect: X.
            let held = |mask: u32| holding_lb_rb && (gp.buttons & mask) == mask;
            let wanted = if held(buttons::START | buttons::BACK) {
                Some((UiExitReason::UserQuit, "QUIT"))
            } else if has_launcher && held(buttons::A) {
                Some((UiExitReason::ReturnToLauncher, "GO TO THE LAUNCHER"))
            } else if held(buttons::X) {
                Some((UiExitReason::ReconnectNeeded, "RECONNECT"))
            } else {
                None
            };
            match (wanted, leaving) {
                (Some((reason, label)), Some((pending, since))) if reason == pending => {
                    if since.elapsed() >= LEAVE_HOLD {
                        log::info!("Shortcut held: {label}");
                        input_sender.send_disconnect();
                        return Ok(reason);
                    }
                }
                (Some((reason, label)), _) => {
                    leaving = Some((reason, Instant::now()));
                    toast = Some((format!("KEEP HOLDING TO {label}"), Instant::now(), LEAVE_HOLD));
                    force_redraw = true;
                }
                (None, Some(_)) => {
                    leaving = None;
                    toast = None;
                    force_redraw = true;
                }
                (None, None) => {}
            }
            if let Some((reason, _)) = leaving {
                suppress_mask |= match reason {
                    UiExitReason::UserQuit => buttons::START | buttons::BACK,
                    UiExitReason::ReturnToLauncher => buttons::A,
                    UiExitReason::ReconnectNeeded => buttons::X,
                };
            }

            // 3. Cycle HUD (Compact -> Detailed -> Off): LB + RB + View (Back). Acts on release, because View may also be
            // the first half of the quit chord.
            let view_held = (gp.buttons & buttons::BACK) != 0;
            if holding_lb_rb && view_held {
                suppress_mask |= buttons::BACK;
                hud_chord = match hud_chord {
                    _ if (gp.buttons & buttons::START) != 0 => HudChord::Cancelled,
                    HudChord::Idle => HudChord::Pressed,
                    other => other,
                };
            } else if !view_held {
                if std::mem::replace(&mut hud_chord, HudChord::Idle) == HudChord::Pressed {
                    hud_mode = hud_mode.next();
                    app.settings.hud = Some(hud_mode.label().to_string());
                    app.settings.save();
                    toast = Some((hud_mode.label().to_string(), Instant::now(), Duration::from_secs(2)));
                    force_redraw = true;
                    log::info!("Shortcut triggered: HUD -> {}", hud_mode.label());
                }
            } else {
                // Shoulder buttons let go first: keep View from the game until it is released too.
                suppress_mask |= if hud_chord == HudChord::Idle { 0 } else { buttons::BACK };
            }

            // 4. Live Max Bitrate Cap: LB + RB + D-Pad Up / Down
            let br_up = holding_lb_rb && (gp.buttons & buttons::DPAD_UP) != 0;
            let br_dn = holding_lb_rb && (gp.buttons & buttons::DPAD_DOWN) != 0;
            if br_up || br_dn {
                suppress_mask |= buttons::DPAD_UP | buttons::DPAD_DOWN;
                if bitrate_chord_armed {
                    if br_up && preset_idx + 1 < BITRATE_PRESETS_KBPS.len() {
                        preset_idx += 1;
                    } else if br_dn && preset_idx > 0 {
                        preset_idx -= 1;
                    }
                    let cap = BITRATE_PRESETS_KBPS[preset_idx];
                    input_sender.send_bitrate_cap(cap);
                    app.settings.max_bitrate_kbps = Some(cap);
                    app.settings.save();
                    toast = Some((
                        format!("MAX BITRATE: {} MBPS", cap / 1000),
                        Instant::now(),
                        Duration::from_secs(2),
                    ));
                    force_redraw = true;
                    bitrate_chord_armed = false;
                    log::info!("Shortcut triggered: MAX BITRATE -> {} kbps", cap);
                }
            } else {
                bitrate_chord_armed = true;
            }

            // 5. Instant Clean Keyframe Refresh: LB + RB + Y
            if holding_lb_rb && (gp.buttons & buttons::Y) != 0 {
                suppress_mask |= buttons::Y;
                if keyframe_chord_armed {
                    input_sender.send_keyframe_req();
                    toast = Some(("REFRESHED KEYFRAME".to_string(), Instant::now(), Duration::from_secs(2)));
                    force_redraw = true;
                    keyframe_chord_armed = false;
                    log::info!("Shortcut triggered: KEYFRAME REFRESH");
                }
            } else {
                keyframe_chord_armed = true;
            }

            // 7. Live Frame Pacing Toggle (Ultra Low-Lag -> Adaptive Smooth -> VSync): LB + RB + B
            if holding_lb_rb && (gp.buttons & buttons::B) != 0 {
                suppress_mask |= buttons::B;
                if vsync_chord_armed {
                    pacing_mode = pacing_mode.next();
                    if pacing_mode != PacingMode::AdaptiveSmooth {
                        for (due, _) in &mut held_frames {
                            *due = Instant::now();
                        }
                    }
                    app.settings.pacing = Some(pacing_mode.hud_tag().to_string());
                    app.settings.save();
                    unsafe {
                        let _ = SDL_RenderSetVSync(
                            app.canvas.raw(),
                            i32::from(pacing_mode == PacingMode::Vsync),
                        );
                    }
                    toast = Some((
                        pacing_mode.toast_label().to_string(),
                        Instant::now(),
                        Duration::from_secs(2),
                    ));
                    force_redraw = true;
                    vsync_chord_armed = false;
                    log::info!("Shortcut triggered: PACING -> {}", pacing_mode.hud_tag());
                }
            } else {
                vsync_chord_armed = true;
            }

            // 8. Quick On-Screen Shortcuts Guide: LB + RB + Menu (Start)
            if holding_lb_rb && (gp.buttons & buttons::START) != 0 && (gp.buttons & buttons::BACK) == 0 {
                suppress_mask |= buttons::START;
                if help_chord_armed {
                    let guide = if has_launcher {
                        "LB+RB + VIEW:HUD | UP/DN:MBPS | B:PACING | Y:FIX | HOLD A:GAMES | HOLD X:RECONN | HOLD VIEW+MENU:QUIT"
                    } else {
                        "LB+RB + VIEW:HUD | UP/DN:MBPS | B:PACING | Y:FIX | HOLD X:RECONN | HOLD VIEW+MENU:QUIT"
                    };
                    toast = Some((guide.to_string(), Instant::now(), Duration::from_secs(4)));
                    force_redraw = true;
                    help_chord_armed = false;
                }
            } else {
                help_chord_armed = true;
            }

            // Remember any button consumed by a shortcut chord until it is physically released,
            // so releasing LB/RB first never leaks chord buttons into the game (here or on post-present flush).
            let raw_buttons = gp.buttons;
            suppressed_until_release |= suppress_mask;
            suppressed_until_release &= raw_buttons;
            gp.buttons &= !suppressed_until_release;
            had_controller = true;

            let buttons_changed = gp.buttons != last_gp.buttons;
            // Ignore tiny 1-LSB stick ADC jitter and coalesce analog-only updates to 125Hz on Wi-Fi
            // (250Hz on Wired) so half-duplex Wi-Fi uplink packets don't preempt video downlink TXOPs!
            // Button presses/releases are ALWAYS sent instantaneously (0ms delay)!
            let analog_moved = gp.lx.abs_diff(last_gp.lx) > 96
                || gp.ly.abs_diff(last_gp.ly) > 96
                || gp.rx.abs_diff(last_gp.rx) > 96
                || gp.ry.abs_diff(last_gp.ry) > 96
                || gp.lt.abs_diff(last_gp.lt) > 1
                || gp.rt.abs_diff(last_gp.rt) > 1;
            let analog_min_gap = if is_wifi_rtt {
                Duration::from_millis(8)
            } else {
                Duration::from_millis(4)
            };
            if buttons_changed
                || (analog_moved && last_gp_sent.elapsed() >= analog_min_gap)
                || last_gp_sent.elapsed() >= Duration::from_millis(35)
            {
                input_sender.send_input(InputEvent::Gamepad(gp), buttons_changed);
                last_gp = gp;
                last_gp_sent = Instant::now();
            }
        } else if had_controller {
            // Controller disconnected: send a neutral state once so sticks/buttons cannot stay stuck,
            // without spamming neutral gamepad packets forever for keyboard/mouse users!
            had_controller = false;
            suppressed_until_release = 0;
            last_gp = GamepadState::default();
            input_sender.send_input(InputEvent::Gamepad(last_gp), true);
            last_gp_sent = Instant::now();
        }

        // Wakes for a new frame, for a held one coming due, or after 2 ms (3 ms on Wi-Fi) to poll the controls again.
        let next_due = held_frames.front().map(|(due, _)| due.saturating_duration_since(Instant::now()));
        let poll_gap = if is_wifi_rtt { Duration::from_millis(3) } else { Duration::from_millis(2) };
        let wait = next_due.unwrap_or(Duration::MAX).min(poll_gap);
        if let Some(frame) = mailbox.take_timeout(wait) {
            let now = Instant::now();
            let due = frame.meta.map_or(now, |m| playout.due(m.send_time_us, now));
            held_frames.push_back((if pacing_mode == PacingMode::AdaptiveSmooth { due } else { now }, frame));
        }
        let mut upload_time = None;
        let mut newest_due = None;
        // The decoder has few surfaces to spare, so never sit on more than two.
        while held_frames.len() > 2 || held_frames.front().is_some_and(|(due, _)| *due <= Instant::now()) {
            newest_due = held_frames.pop_front();
        }
        if let Some((_, frame)) = newest_due {
            has_video = true;
            last_new_frame_at = Instant::now();
            let started = Instant::now();
            if !video_out.show(app, frame)? {
                input_sender.send_disconnect();
                return Ok(UiExitReason::ReconnectNeeded);
            }
            upload_time = Some(started.elapsed());
            force_redraw = true;
        }

        // Always redraw when a fresh frame arrived, when a shortcut/HUD changed, or at 30Hz while idle/waiting
        let periodic_redraw = last_present.is_none_or(|t| t.elapsed() >= Duration::from_millis(33));
        let stalled = last_new_frame_at.elapsed() >= STALL_NOTICE_AFTER;
        if force_redraw || (periodic_redraw && (!has_video || toast.is_some() || stalled)) {
            force_redraw = false;
            let present_started = Instant::now();
            last_present = Some(present_started);

            if has_video {
                app.canvas.set_draw_color(Color::RGB(0, 0, 0));
                app.canvas.clear();
                if video_out.draw(app) {
                    input_sender.send_disconnect();
                    return Ok(UiExitReason::ReconnectNeeded);
                }

                let hud_stats = (hud_mode != HudMode::Off).then(|| stats.lock().unwrap().clone());
                if let Some(st) = &hud_stats {
                    let accent = if st.loss_pct > 2.5 || st.rtt_ms > 70.0 {
                        Color::RGB(255, 105, 97)
                    } else if st.loss_pct > 0.5 || st.rtt_ms > 25.0 {
                        Color::RGB(255, 195, 75)
                    } else {
                        Color::RGB(72, 232, 152)
                    };
                    let game = st.game_fps.map_or(String::new(), |fps| format!("GAME {fps}FPS | "));
                    let compact_line = format!(
                        "{game}{} {:.0}FPS | {:.1}MBPS | {:.1}MS | LOSS {:.1}% | {}",
                        st.codec, st.fps, st.bitrate_mbps, st.rtt_ms, st.loss_pct, st.path_label
                    );
                    draw_hud_pill(&mut app.canvas, 12, 12, 1, &compact_line, accent);

                    if hud_mode == HudMode::Detailed {
                        let cap_mbps = BITRATE_PRESETS_KBPS[preset_idx] / 1000;
                        let mode_lbl = pacing_mode.hud_tag();
                        let est_ms = st.rtt_ms * 0.5 + st.decode_ms + st.render_ms;
                        let detail_line = format!(
                            "EST ~{:.1}MS | DEC {:.1}MS | DRAW {:.1}MS | JIT {:.1}MS | FEC {} NACK {} | CAP {}M | {}",
                            est_ms,
                            st.decode_ms,
                            st.render_ms,
                            st.jitter_ms,
                            st.fec_recovered_total,
                            st.nack_sent_total,
                            cap_mbps,
                            mode_lbl
                        );
                        draw_hud_pill(&mut app.canvas, 12, 36, 1, &detail_line, Color::RGB(130, 190, 255));
                        if let Some(w) = st.wifi {
                            let line = format!(
                                "WI-FI {} {} DBM | RX {:.0}M TX {:.0}M",
                                w.band().to_ascii_uppercase(), w.signal_dbm, w.rx_mbps, w.tx_mbps
                            );
                            let color = if w.is_weak() { Color::RGB(255, 105, 97) } else { Color::RGB(130, 190, 255) };
                            draw_hud_pill(&mut app.canvas, 12, 60, 1, &line, color);
                        }
                    }
                }
                let notice = match &hud_stats {
                    Some(st) => stall_notice(last_new_frame_at.elapsed(), st),
                    None if stalled => stall_notice(last_new_frame_at.elapsed(), &stats.lock().unwrap()),
                    None => None,
                };
                if let Some(notice) = notice {
                    let (_, h) = app.canvas.output_size().unwrap_or((1280, 800));
                    draw_hud_pill(&mut app.canvas, 12, h as i32 - 44, 2, &notice, Color::RGB(255, 195, 75));
                }
            } else {
                app.canvas.set_draw_color(Color::RGB(10, 14, 20));
                app.canvas.clear();
                let st = stats.lock().unwrap().clone();
                let status = if let Some(ref err) = st.decoder_error {
                    format!("DECODER ERROR: {}", err.chars().take(48).collect::<String>())
                } else {
                    format!(
                        "DECKSTREAM [{}] | WAITING FOR {} | RX {} DEC {} | RTT {:.1}MS",
                        st.path_label, st.codec, st.frames_received, st.decoded_frames, st.rtt_ms
                    )
                };
                let accent = if st.decoder_error.is_some() {
                    Color::RGB(255, 95, 90)
                } else {
                    Color::RGB(90, 190, 255)
                };
                draw_hud_pill(&mut app.canvas, 20, 20, 2, &status, accent);
            }

            if let Some((ref msg, ts, dur)) = toast {
                if ts.elapsed() < dur {
                    let ty = if hud_mode == HudMode::Detailed { 86 } else { 42 };
                    let tscale = if msg.len() > 36 { 1 } else { 2 };
                    draw_hud_pill(&mut app.canvas, 12, ty, tscale, msg, Color::RGB(90, 195, 255));
                } else {
                    toast = None;
                }
            }

            app.canvas.present();
            if let Some(upload) = upload_time {
                let ms = (upload + present_started.elapsed()).as_secs_f32() * 1000.0;
                let mut st = stats.lock().unwrap();
                st.render_ms = if st.render_ms == 0.0 { ms } else { 0.9 * st.render_ms + 0.1 * ms };
                if last_timing_log.elapsed() >= Duration::from_secs(5) {
                    last_timing_log = Instant::now();
                    log::debug!("decode {:.2} ms, upload+draw {:.2} ms, {:.1} fps", st.decode_ms, st.render_ms, st.fps);
                }
            }

            // Post-present immediate controller flush: captures button presses that landed during GPU upload/present!
            app.event_pump.pump_events();
            if let Some(mut gp) = read_merged_controllers(&app.controllers) {
                let lb_rb = buttons::LB | buttons::RB;
                suppressed_until_release &= gp.buttons;
                gp.buttons &= !suppressed_until_release;
                if (gp.buttons & lb_rb) != lb_rb && gp.buttons != last_gp.buttons {
                    input_sender.send_input(InputEvent::Gamepad(gp), true);
                    last_gp = gp;
                    last_gp_sent = Instant::now();
                }
            }
        }
    })();

    // Release GL textures referencing imported DMABufs BEFORE dropping `video_out.in_use` surfaces!
    if let Some(gl) = &mut app.gl_video {
        gl.clear_source(&app.canvas);
    }
    drop(video_out);
    app.stop_all_rumble();
    app.sdl.mouse().show_cursor(cursor_was_showing);
    result
}

fn fit_aspect(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Rect {
    let src_ratio = src_w as f32 / src_h.max(1) as f32;
    let dst_ratio = dst_w as f32 / dst_h.max(1) as f32;
    if src_ratio > dst_ratio {
        let h = (dst_w as f32 / src_ratio).round() as u32;
        let y = (dst_h.saturating_sub(h)) / 2;
        Rect::new(0, y as i32, dst_w, h)
    } else {
        let w = (dst_h as f32 * src_ratio).round() as u32;
        let x = (dst_w.saturating_sub(w)) / 2;
        Rect::new(x as i32, 0, w, dst_h)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_freeze_says_where_the_picture_is_stuck() {
        let secs = Duration::from_secs;
        let st = |silent_ms, loss_pct, rtt_ms| TelemetryStats { silent_ms, loss_pct, rtt_ms, ..Default::default() };
        assert_eq!(stall_notice(Duration::from_millis(300), &st(250, 0.0, 5.0)), None, "a router scan");
        assert_eq!(stall_notice(secs(3), &st(2600, 0.0, 5.0)).unwrap(), "NO NEW PICTURE FOR 3 S - NOTHING ARRIVES FROM THE PC");
        // This morning's 80 s: a trickle that arrived seconds late, most of it lost.
        assert_eq!(stall_notice(secs(12), &st(40, 4.6, 5574.7)).unwrap(), "NO NEW PICTURE FOR 12 S - THE WI-FI DELAYS IT BY 5.6 S");
        assert_eq!(stall_notice(secs(2), &st(40, 82.3, 120.0)).unwrap(), "NO NEW PICTURE FOR 2 S - THE WI-FI LOSES 82% OF IT");
        assert_eq!(stall_notice(secs(2), &st(10, 0.0, 6.0)).unwrap(), "NO NEW PICTURE FOR 2 S - THE PC SENDS NO NEW PICTURE");
    }
}
