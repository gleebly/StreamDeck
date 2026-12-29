use crate::audio::{AudioOutput, AudioPackets, OpenFailed};
use crate::decoder::{DecodedFrame, FrameMailbox, FrameOutput};
use crate::gl_video::{GlVideo, Planes, Sharpness};
use crate::hud::{draw_hud_pill_fitted, fit_pill_text, hud_pill_size};
use crate::font::{FontCache, measure_text, truncate_text};
use crate::net::{InputSender, TelemetryStats};
use crate::pacing::Playout;
use crate::pointer::{MouseMode, Pointer, TOUCH_MOUSE_ID, mouse_button_bit, normalize_wheel_y, should_place_wheel};
use crate::settings::Settings;
use crate::theme::{self, UiMode, UiScale};
use crate::updater::{ClientUpdateState, ClientUpdater};
use anyhow::{Result, anyhow};
use streamdeck_proto::packet::{GamepadState, HeldInput, InputEvent, buttons};
use streamdeck_proto::wifi::WifiLink;
use sdl2::controller::{Axis, Button, GameController};
use sdl2::event::{Event, WindowEvent};
use sdl2::keyboard::Scancode;
use sdl2::mouse::MouseWheelDirection;
use sdl2::pixels::{Color, PixelFormatEnum};
use sdl2::rect::Rect;
use sdl2::render::{Canvas, Texture, TextureCreator};
use sdl2::video::{Window, WindowContext};
use std::collections::{HashMap, VecDeque};
use std::ffi::CStr;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiExitReason {
    UserQuit,
    ReconnectNeeded,
    ReconnectRequested,
    HostDisconnected,
    ReturnToLauncher,
}

/// How long a shortcut that ends the stream must be held.
const LEAVE_HOLD: Duration = Duration::from_millis(800);
/// How long the signal must stay weak before mentioning it, once per session.
const WEAK_WIFI_FOR: Duration = Duration::from_secs(10);
/// Least time between keyframe requests after the decoder dropped frames that had queued up.
pub const DECODER_RESYNC_GAP: Duration = Duration::from_millis(250);

const BITRATE_PRESETS_KBPS: &[u32] = &[
    5_000, 10_000, 15_000, 25_000, 40_000, 65_000, 85_000, 100_000, 120_000,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PacingMode {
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

    pub(crate) fn from_tag(tag: &str) -> Option<Self> {
        [Self::UltraLowLag, Self::AdaptiveSmooth, Self::Vsync].into_iter().find(|m| m.hud_tag() == tag)
    }

    /// What client.conf keeps for this mode.
    pub(crate) fn hud_tag(self) -> &'static str {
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
    pub updater: ClientUpdater,
    audio_muted: Arc<AtomicBool>,
    pub sdl: sdl2::Sdl,
    pub canvas: Canvas<Window>,
    pub event_pump: sdl2::EventPump,
    pub controller_sys: sdl2::GameControllerSubsystem,
    pub controllers: HashMap<u32, GameController>,
}

impl SdlApp {
    pub fn init(width: u32, height: u32, fullscreen: bool) -> Result<Self> {
        #[cfg(target_os = "windows")]
        sdl2::hint::set("SDL_HINT_WINDOWS_DPI_AWARENESS", "permonitorv2");
        let defaulted_opengl = {
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            {
                if std::env::var_os("SDL_RENDER_DRIVER").is_none() {
                    sdl2::hint::set("SDL_RENDER_DRIVER", "opengl");
                    true
                } else {
                    false
                }
            }
            #[cfg(not(any(target_os = "linux", target_os = "windows")))]
            {
                false
            }
        };
        sdl2::hint::set("SDL_RENDER_VSYNC", "0");
        sdl2::hint::set("SDL_RENDER_SCALE_QUALITY", "best");
        sdl2::hint::set("SDL_RENDER_BATCHING", "1");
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
            let mut win_builder = video.window("StreamDeck", width, height);
            win_builder.position_centered().resizable().allow_highdpi();
            if fullscreen {
                win_builder.fullscreen_desktop();
            }
            let window = win_builder.build().map_err(|e| anyhow!("Window create failed: {e}"))?;
            window.into_canvas().accelerated().build().map_err(|e| {
                anyhow!("Canvas create failed (SDL_VIDEODRIVER={:?}): {e}", std::env::var("SDL_VIDEODRIVER").ok())
            })
        };
        // On X11 (Gaming Mode) SDL prefers GLX, which cannot show the decoder's surfaces without copying.
        #[cfg(target_os = "linux")]
        let canvas = {
            const FORCE_EGL: &str = "SDL_VIDEO_X11_FORCE_EGL";
            sdl2::hint::set(FORCE_EGL, "1");
            match open_canvas() {
                Ok(canvas) => canvas,
                Err(e) => {
                    log::warn!("{e:#}; retrying without EGL");
                    sdl2::hint::set(FORCE_EGL, "0");
                    open_canvas()?
                }
            }
        };
        #[cfg(target_os = "windows")]
        let canvas = match open_canvas() {
            Ok(canvas) => canvas,
            Err(e) if defaulted_opengl => {
                log::warn!("{e:#}; retrying with default SDL renderer");
                sdl2::hint::set("SDL_RENDER_DRIVER", "");
                open_canvas()?
            }
            Err(e) => return Err(e),
        };
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        let canvas = {
            let _ = defaulted_opengl;
            open_canvas()?
        };
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        let _ = defaulted_opengl;
        let (lw, lh) = canvas.window().size();
        let (ow, oh) = canvas.output_size().unwrap_or((lw, lh));
        log::info!(
            "SDL2 renderer active: {} on {} (window {}x{}, drawable {}x{})",
            canvas.info().name,
            video.current_video_driver(),
            lw,
            lh,
            ow,
            oh
        );

        let settings = Settings::load();
        let mut gl_video = GlVideo::new(&canvas)
            .inspect_err(|e| log::warn!("Using basic 8-bit SDL video output: {e:#}"))
            .ok();

        if let Some(video) = &mut gl_video {
            video.set_sharpness(settings.sharpness.as_deref().and_then(Sharpness::from_tag).unwrap_or_default());
        }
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
            settings,
            updater: ClientUpdater::default(),
            audio_muted: Arc::default(),
        })
    }

    pub fn ui_scale(&self, width: u32, height: u32) -> UiScale {
        let mode = self.settings.ui_mode.as_deref().and_then(UiMode::from_str_tag).unwrap_or_default();
        UiScale::compute(width, height, mode)
    }

    pub fn fullscreen(&self) -> bool {
        self.canvas.window().fullscreen_state() != sdl2::video::FullscreenType::Off
    }

    pub fn set_fullscreen(&mut self, enabled: bool) -> Result<()> {
        use sdl2::video::FullscreenType;
        let mode = if enabled { FullscreenType::Desktop } else { FullscreenType::Off };
        self.canvas.window_mut().set_fullscreen(mode).map_err(|error| anyhow!(error))?;
        self.settings.fullscreen = Some(enabled);
        self.settings.save();
        Ok(())
    }

    pub fn set_sharpness(&mut self, sharpness: Sharpness) {
        self.settings.sharpness = Some(sharpness.tag().into());
        self.settings.save();
        if let Some(video) = &mut self.gl_video {
            video.set_sharpness(sharpness);
        }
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
        self.status_splash(headline, detail, None, accent);
    }

    pub fn show_status_splash_with_cue(&mut self, headline: &str, detail: &str, cue: &str, accent: Color) {
        self.status_splash(headline, detail, Some(cue), accent);
    }

    fn status_splash(&mut self, headline: &str, detail: &str, cue: Option<&str>, accent: Color) {
        let (w, h) = self.canvas.output_size().unwrap_or((1280, 800));
        let scale = self.ui_scale(w, h);
        let texture_creator = self.canvas.texture_creator();
        let mut fonts = FontCache::new(&texture_creator);
        self.canvas.set_draw_color(theme::BG_BASE);
        self.canvas.clear();
        draw_status_card(&mut self.canvas, &mut fonts, headline, detail, cue, accent, scale);
        self.canvas.present();
        self.event_pump.pump_events();
    }
}

/// Room between a status card's border and its text, each side.
const CARD_PAD_X: i32 = 28;
const CARD_H: u32 = 180;
const CARD_RADIUS: i32 = 20;
/// Sizes tried for a status card's lines, largest first.
const HEADLINE_PX: [u16; 4] = [30, 25, 21, 18];
const DETAIL_PX: [u16; 3] = [18, 16, 14];
const CUE_PX: u16 = 13;

/// Where a status card and its lines go: every line at the largest size that fits, cut with `…` past that.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SplashLayout {
    card: Rect,
    inner_x: i32,
    inner_w: i32,
    headline_px: u16,
    /// Left edge, top edge and drawn width of the headline.
    headline: (i32, i32, i32),
    detail_px: u16,
    detail: (i32, i32, i32),
    /// Top edge of the optional cue line along the bottom.
    cue_y: i32,
}

/// Left edge and drawn width of `text` centered in `inner_w` pixels from `inner_x`, cut as the font cache cuts it.
fn centered_text(inner_x: i32, inner_w: i32, text: &str, px: u16, bold: bool) -> (i32, i32) {
    let w = measure_text(&truncate_text(text, px, bold, inner_w), px, bold).0;
    (inner_x + (inner_w - w).max(0) / 2, w)
}

#[cfg(test)]
fn splash_card_layout(win_w: u32, win_h: u32, headline: &str, detail: &str) -> SplashLayout {
    scaled_splash_card_layout(win_w, win_h, headline, detail, UiScale::ONE)
}

fn scaled_splash_card_layout(win_w: u32, win_h: u32, headline: &str, detail: &str, scale: UiScale) -> SplashLayout {
    let card_w = win_w
        .saturating_sub(scale.u32_px(80) + 2 * scale.safe_margin_x as u32)
        .clamp(scale.u32_px(280), scale.u32_px(860))
        .min(win_w.saturating_sub(scale.u32_px(20) + 2 * scale.safe_margin_x as u32).max(1));
    let card_h = scale.u32_px(CARD_H).min(win_h.saturating_sub(2 * scale.safe_margin_y as u32).max(1));
    let x = i32::try_from(win_w.saturating_sub(card_w) / 2).unwrap_or(0);
    let y = i32::try_from(win_h.saturating_sub(card_h) / 2).unwrap_or(0);
    let card = Rect::new(x, y, card_w, card_h);
    let inner_x = x + scale.px(CARD_PAD_X);
    let inner_w = (i32::try_from(card_w).unwrap_or(i32::MAX) - 2 * scale.px(CARD_PAD_X)).max(0);
    let pick = |text: &str, sizes: &[u16], bold: bool| {
        let smallest = scale.font_px(sizes.last().copied().unwrap_or(14));
        sizes.iter().map(|&base| scale.font_px(base))
            .find(|&px| measure_text(text, px, bold).0 <= inner_w).unwrap_or(smallest)
    };
    let headline_px = pick(headline, &HEADLINE_PX, true);
    let detail_px = pick(detail, &DETAIL_PX, false);
    // Each line is centered on its own row: the headline's 58 px down, the detail's 104 px, the cue's 146 px.
    let row = |text: &str, px: u16, bold: bool, mid: i32| {
        let (lx, lw) = centered_text(inner_x, inner_w, text, px, bold);
        (lx, y + scale.px(mid) - measure_text("Ag", px, bold).1 / 2, lw)
    };
    SplashLayout {
        card,
        inner_x,
        inner_w,
        headline_px,
        headline: row(headline, headline_px, true, 58),
        detail_px,
        detail: row(detail, detail_px, false, 104),
        cue_y: y + scale.px(146) - measure_text("Ag", scale.font_px(CUE_PX), false).1 / 2,
    }
}

/// A centered rounded dark-glass card with a soft shadow, an accent glow along its top, a headline, a detail line in
/// the accent color and, if given, a muted cue along the bottom. Nothing it says ever runs past its border.
fn draw_status_card(
    canvas: &mut Canvas<Window>,
    fonts: &mut FontCache<'_>,
    headline: &str,
    detail: &str,
    cue: Option<&str>,
    accent: Color,
    mut scale: UiScale,
) {
    let (w, h) = canvas.output_size().unwrap_or((1280, 800));
    scale.scale = scale.scale.min((h as f32 - 2.0 * scale.safe_margin_y as f32).max(1.0) / CARD_H as f32);
    let l = scaled_splash_card_layout(w, h, headline, detail, scale);
    let radius = scale.px(CARD_RADIUS);
    let cue_px = scale.font_px(CUE_PX);

    canvas.set_blend_mode(sdl2::render::BlendMode::Blend);
    theme::draw_shadow(canvas, l.card, radius, 200);
    theme::fill_rounded_rect(canvas, l.card, radius, Color::RGBA(18, 25, 39, 246));
    // A glow of the accent just under the top edge, fading down.
    let glow = Rect::new(l.card.x() + radius, l.card.y() + 1, l.card.width().saturating_sub(2 * radius as u32).max(1), scale.u32_px(40));
    theme::fill_vertical_gradient(canvas, glow, theme::with_alpha(accent, 40), theme::with_alpha(accent, 0));
    theme::fill_rounded_rect(
        canvas,
        Rect::new(l.card.x() + l.card.width() as i32 / 2 - scale.px(28), l.card.y() + scale.px(14), scale.u32_px(56), scale.u32_px(4)),
        scale.px(2),
        accent,
    );
    theme::draw_rounded_rect(canvas, l.card, radius, theme::BORDER_SUBTLE);

    let (hx, hy, _) = l.headline;
    fonts.draw_text_truncated(canvas, hx, hy, headline, l.headline_px, true, l.inner_w, theme::TEXT_PRIMARY);
    let (dx, dy, _) = l.detail;
    fonts.draw_text_truncated(canvas, dx, dy, detail, l.detail_px, false, l.inner_w, accent);
    if let Some(cue) = cue {
        let (cx, _) = centered_text(l.inner_x, l.inner_w, cue, cue_px, false);
        fonts.draw_text_truncated(canvas, cx, l.cue_y, cue, cue_px, false, l.inner_w, theme::TEXT_MUTED);
    }
}

/// What the Shortcuts Overlay lists, per section: keys, what they do, and whether only a launcher session has it.
const GAMEPAD_SHORTCUTS: &[(&str, &str, bool)] = &[
    ("LB+RB + View", "Cycle HUD", false),
    ("LB+RB + Up/Down", "Bitrate cap", false),
    ("LB+RB + B", "Frame pacing", false),
    ("LB+RB + Y", "Refresh keyframe", false),
    ("LB+RB + L3", "Mute audio", false),
    ("LB+RB + R3", "Mouse abs/rel", false),
    ("Hold LB+RB + A", "Launcher", true),
    ("Hold LB+RB + X", "Reconnect", false),
    ("Hold LB+RB + View+Menu", "Quit", false),
];
const KEYBOARD_SHORTCUTS: &[(&str, &str, bool)] = &[
    ("F3", "Cycle HUD", false),
    ("F11", "Fullscreen", false),
    ("Ctrl+Shift+A", "Mute audio", false),
    ("Ctrl+Shift+Up/Down", "Bitrate cap", false),
    ("Ctrl+Shift+P / K / R", "Pacing / Keyframe / Reconnect", false),
    ("Ctrl+Shift+M", "Mouse abs/rel (FPS)", false),
    ("Ctrl+Shift+L", "Launcher", true),
    ("Ctrl+Shift+Q", "Quit", false),
];
const HELP_TITLE: &str = "StreamDeck Shortcuts";
const HELP_CLOSE_HINT: &str = "F1 or LB+RB+Menu to close";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HelpInk {
    Title,
    Hint,
    Section,
    /// A key chip: drawn as text on a rounded key cap.
    Keys,
    Action,
}

/// One line of the Shortcuts Overlay: left edge, top edge, pixel size, text and how it is drawn.
type HelpItem = (i32, i32, u16, &'static str, HelpInk);

/// The font face a Shortcuts Overlay line is set in.
fn help_bold(ink: HelpInk) -> bool {
    matches!(ink, HelpInk::Title | HelpInk::Section | HelpInk::Keys)
}

/// Width and height of a Shortcuts Overlay line as drawn (a key chip includes its cap).
fn help_item_size(px: u16, text: &str, ink: HelpInk, scale: UiScale) -> (i32, i32) {
    let (w, h) = measure_text(text, px, help_bold(ink));
    if ink == HelpInk::Keys { (w + 2 * scale.px(KEY_CAP_PAD), h) } else { (w, h) }
}

/// Room each side of the text inside a key chip.
const KEY_CAP_PAD: i32 = 8;
const HELP_RADIUS: i32 = 20;

#[derive(Debug)]
struct HelpOverlayLayout {
    card: Rect,
    items: Vec<HelpItem>,
}

/// Lays the Shortcuts Overlay out at the largest text size that fits the window with a 10 px margin.
#[cfg(test)]
fn help_overlay_layout(win_w: u32, win_h: u32, has_launcher: bool) -> HelpOverlayLayout {
    scaled_help_overlay_layout(win_w, win_h, has_launcher, UiScale::ONE)
}

fn scaled_help_overlay_layout(win_w: u32, win_h: u32, has_launcher: bool, scale: UiScale) -> HelpOverlayLayout {
    let w = i32::try_from(win_w).unwrap_or(i32::MAX);
    let h = i32::try_from(win_h).unwrap_or(i32::MAX);
    let sections: [(&'static str, Vec<(&'static str, &'static str)>); 2] = [
        ("GAMEPAD", GAMEPAD_SHORTCUTS.iter().filter(|r| has_launcher || !r.2).map(|r| (r.0, r.1)).collect()),
        ("KEYBOARD / MOUSE", KEYBOARD_SHORTCUTS.iter().filter(|r| has_launcher || !r.2).map(|r| (r.0, r.1)).collect()),
    ];
    let mut layout = HelpOverlayLayout { card: Rect::new(0, 0, 1, 1), items: Vec::new() };
    for (title_px, px, small_px) in [(24u16, 17u16, 13u16), (20, 15, 12), (17, 13, 11), (15, 11, 10)] {
        let (title_px, px, small_px) = (scale.font_px(title_px), scale.font_px(px), scale.font_px(small_px));
        let pad = i32::from(px) + scale.px(8);
        let line_h = measure_text("Ag", px, false).1;
        let row_h = line_h + i32::from(px) / 2;
        let col_gap = i32::from(px);
        let title_h = measure_text("Ag", title_px, true).1;
        let small_h = measure_text("Ag", small_px, true).1;
        let rows = sections.iter().flat_map(|(_, rows)| rows.iter());
        let key_w = rows.clone().map(|(k, _)| help_item_size(px, k, HelpInk::Keys, scale).0).max().unwrap_or(0);
        let action_w = rows.map(|(_, a)| help_item_size(px, a, HelpInk::Action, scale).0).max().unwrap_or(0);
        let hint_w = help_item_size(small_px, HELP_CLOSE_HINT, HelpInk::Hint, scale).0;
        let title_w = help_item_size(title_px, HELP_TITLE, HelpInk::Title, scale).0 + scale.px(24) + hint_w;
        let content_w = (key_w + col_gap + action_w).max(title_w);
        let card_w = content_w + 2 * pad;

        let mut items = Vec::new();
        // Laid out from y = 0, then moved to the center once the height is known.
        let mut y = pad;
        items.push((pad, y, title_px, HELP_TITLE, HelpInk::Title));
        items.push((pad + content_w - hint_w, y + (title_h - small_h) / 2, small_px, HELP_CLOSE_HINT, HelpInk::Hint));
        y += title_h + i32::from(px);
        for (i, (name, rows)) in sections.iter().enumerate() {
            if i > 0 {
                y += i32::from(px) / 2;
            }
            items.push((pad, y, small_px, *name, HelpInk::Section));
            y += small_h + scale.px(6);
            for (keys, action) in rows {
                items.push((pad, y, px, *keys, HelpInk::Keys));
                items.push((pad + key_w + col_gap, y, px, *action, HelpInk::Action));
                y += row_h;
            }
        }
        let card_h = y - row_h + line_h + pad;
        layout = HelpOverlayLayout { card: Rect::new(0, 0, card_w.max(1) as u32, card_h.max(1) as u32), items };
        if card_w <= w - 2 * (scale.safe_margin_x + scale.px(10))
            && card_h <= h - 2 * (scale.safe_margin_y + scale.px(10)) {
            break;
        }
    }
    let x = ((w - layout.card.width() as i32) / 2).max(0);
    let y = ((h - layout.card.height() as i32) / 2).max(0);
    layout.card.set_x(x);
    layout.card.set_y(y);
    for item in &mut layout.items {
        item.0 += x;
        item.1 += y;
    }
    layout
}

fn draw_help_overlay(canvas: &mut Canvas<Window>, fonts: &mut FontCache<'_>, has_launcher: bool, scale: UiScale) {
    let (w, h) = canvas.output_size().unwrap_or((1280, 800));
    let layout = scaled_help_overlay_layout(w, h, has_launcher, scale);
    canvas.set_blend_mode(sdl2::render::BlendMode::Blend);
    // Dim the picture so the card reads clearly over any game.
    canvas.set_draw_color(Color::RGBA(0, 0, 0, 150));
    let _ = canvas.fill_rect(Rect::new(0, 0, w, h));
    theme::draw_shadow(canvas, layout.card, scale.px(HELP_RADIUS), 200);
    theme::draw_glass_panel(canvas, layout.card, scale.px(HELP_RADIUS));
    for (x, y, px, text, ink) in layout.items {
        let bold = help_bold(ink);
        let color = match ink {
            HelpInk::Title => theme::TEXT_PRIMARY,
            HelpInk::Hint => theme::TEXT_MUTED,
            HelpInk::Section => theme::ACCENT_SKY,
            HelpInk::Keys => Color::RGB(255, 214, 120),
            HelpInk::Action => theme::TEXT_SECONDARY,
        };
        if ink == HelpInk::Keys {
            let (cw, ch) = help_item_size(px, text, ink, scale);
            let chip = Rect::new(x, y - scale.px(2), cw.max(1) as u32, (ch + scale.px(4)).max(1) as u32);
            theme::fill_rounded_rect(canvas, chip, scale.px(6), Color::RGBA(255, 255, 255, 20));
            theme::draw_rounded_rect(canvas, chip, scale.px(6), theme::BORDER_CONTROL);
            fonts.draw_text(canvas, x + scale.px(KEY_CAP_PAD), y, text, px, bold, color);
        } else {
            fonts.draw_text(canvas, x, y, text, px, bold, color);
        }
    }
}

fn telemetry_health(stats: &TelemetryStats) -> (&'static str, Color) {
    if stats.loss_pct > 2.5 || stats.rtt_ms > 70.0 {
        ("POOR", theme::ACCENT_CORAL)
    } else if stats.loss_pct > 0.5 || stats.rtt_ms > 25.0 {
        ("FAIR", theme::ACCENT_AMBER)
    } else if stats.loss_pct > 0.1 || stats.rtt_ms > 12.0 {
        ("GOOD", theme::ACCENT_SKY)
    } else {
        ("EXCELLENT", theme::ACCENT_EMERALD)
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_telemetry(
    canvas: &mut Canvas<Window>, fonts: &mut FontCache<'_>, x: i32, y: i32, max_width: i32,
    stats: &TelemetryStats, compact: &str, detail: Option<&str>, scale: UiScale,
) -> i32 {
    let (health, accent) = telemetry_health(stats);
    let font = scale.font_px(14);
    let pad = scale.px(12);
    let badge_width = measure_text(health, font, true).0 + scale.px(25);
    let inner = measure_text(compact, font, false).0 + badge_width + pad;
    let detail_width = detail.map_or(0, |line| measure_text(line, font, false).0);
    let width = (inner.max(detail_width) + 2 * pad).min(max_width);
    if width <= 2 * pad {
        return 0;
    }
    let line_h = scale.px(28);
    let height = line_h + detail.map_or(0, |_| scale.px(21));
    let rect = Rect::new(x, y, width as u32, height as u32);
    canvas.set_blend_mode(sdl2::render::BlendMode::Blend);
    theme::fill_rounded_rect(canvas, rect, scale.px(14), theme::with_alpha(theme::BG_BASE, 234));
    theme::draw_rounded_rect(canvas, rect, scale.px(14), theme::BORDER_CONTROL);

    let badge = Rect::new(x + scale.px(5), y + scale.px(4), (badge_width - scale.px(4)).min(width - scale.px(10)) as u32, scale.u32_px(20));
    theme::fill_rounded_rect(canvas, badge, scale.px(10), theme::mix(theme::BG_BASE, accent, 0.13));
    theme::fill_circle(canvas, badge.x() + scale.px(9), badge.center().y(), scale.px(3), accent);
    let (_, bold_h) = measure_text(health, font, true);
    fonts.draw_text_truncated(canvas, badge.x() + scale.px(16), badge.center().y() - bold_h / 2,
        health, font, true, badge.width() as i32 - scale.px(18), accent);

    let (_, text_h) = measure_text("Ag", font, false);
    let text_x = badge.right() + pad;
    fonts.draw_text_truncated(canvas, text_x, y + (line_h - text_h) / 2, compact, font, false,
        rect.right() - pad - text_x, theme::TEXT_PRIMARY);
    if let Some(line) = detail {
        fonts.draw_text_truncated(canvas, x + pad, y + line_h, line, font, false, width - 2 * pad, theme::TEXT_SECONDARY);
    }
    height
}

#[allow(clippy::too_many_arguments)]
fn draw_leave_progress(
    canvas: &mut Canvas<Window>, fonts: &mut FontCache<'_>, center_x: i32, bottom_y: i32, max_width: i32,
    label: &str, progress: f32, accent: Color, scale: UiScale,
) {
    let font = scale.font_px(16);
    let width = (measure_text(label, font, true).0 + scale.px(32)).min(max_width);
    if width <= scale.px(16) {
        return;
    }
    let height = scale.px(44);
    let panel = Rect::new(center_x - width / 2, bottom_y - height, width as u32, height as u32);
    let radius = scale.px(15);
    theme::fill_rounded_rect(canvas, panel, radius, theme::with_alpha(theme::BG_BASE, 242));
    theme::draw_rounded_rect(canvas, panel, radius, theme::BORDER_CONTROL);
    let text_room = Rect::new(panel.x() + scale.px(8), panel.y(), (width - scale.px(16)) as u32, scale.u32_px(32));
    fonts.draw_text_centered(canvas, text_room, label, font, true, theme::TEXT_PRIMARY);
    let bar_width = width - scale.px(20);
    if bar_width > 0 {
        let bar = Rect::new(panel.x() + scale.px(10), panel.bottom() - scale.px(10), bar_width as u32, scale.u32_px(4));
        theme::fill_rounded_rect(canvas, bar, scale.px(2), theme::BG_ELEVATED);
        let filled = (progress.clamp(0.0, 1.0) * bar_width as f32).round() as u32;
        if filled > 0 {
            theme::fill_rounded_rect(canvas, Rect::new(bar.x(), bar.y(), filled, bar.height()), scale.px(2), accent);
        }
    }
}

/// What the hold-to-leave progress pill says, and its color, while a shortcut that ends the stream is held.
fn leave_hold_label(reason: UiExitReason) -> (&'static str, Color) {
    match reason {
        UiExitReason::UserQuit => ("KEEP HOLDING TO QUIT", Color::RGB(255, 105, 97)),
        UiExitReason::ReturnToLauncher => ("KEEP HOLDING FOR LAUNCHER", Color::RGB(90, 195, 255)),
        UiExitReason::HostDisconnected | UiExitReason::ReconnectNeeded => unreachable!("not a shortcut"),
        UiExitReason::ReconnectRequested => ("KEEP HOLDING TO RECONNECT", Color::RGB(255, 195, 75)),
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HudMode {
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

    pub(crate) fn from_label(label: &str) -> Option<Self> {
        [Self::Compact, Self::Detailed, Self::Off].into_iter().find(|m| m.label() == label)
    }

    /// What client.conf keeps for this mode.
    pub(crate) fn label(self) -> &'static str {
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

fn set_vsync(canvas: &Canvas<Window>, mode: PacingMode) {
    let interval = i32::from(mode == PacingMode::Vsync);
    if unsafe { SDL_RenderSetVSync(canvas.raw(), interval) } != 0 {
        log::warn!("SDL could not set renderer VSync to {interval}: {}", sdl2::get_error());
        if canvas.info().name.starts_with("opengl")
            && let Err(e) = canvas.window().subsystem().gl_set_swap_interval(interval)
        {
            log::warn!("Could not set OpenGL swap interval to {interval}: {e}");
        }
    }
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
    fn upload(&mut self, creator: &'a TextureCreator<WindowContext>, p: &Planes) -> Result<()> {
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

#[derive(Default)]
struct PlaneMapFailures(u8);

impl PlaneMapFailures {
    fn record(&mut self, mapped: bool) -> bool {
        self.0 = if mapped { 0 } else { self.0.saturating_add(1) };
        self.0 >= 5
    }
}

/// Where decoded frames go: the OpenGL renderer, or SDL's textures if that is unavailable or ever fails.
struct VideoOutput<'a> {
    creator: &'a TextureCreator<WindowContext>,
    fallback: Option<VideoTexture<'a>>,
    map_failures: PlaneMapFailures,
    #[cfg(target_os = "linux")]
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
            self.map_failures.record(true);
            return Ok(true);
        }
        let result = frame.with_planes(|planes| self.upload(app, planes, frame.width, frame.height));
        if self.map_failures.record(result.is_some()) {
            log::error!("Five consecutive video plane mapping failures, reopening decoder");
            app.frame_output = next_frame_output_on_decoder_error(app.frame_output);
            return Ok(false);
        }
        result.unwrap_or(Ok(true))
    }

    fn upload(&mut self, app: &mut SdlApp, planes: &Planes, width: u32, height: u32) -> Result<bool> {
        if let Some(gl) = &mut app.gl_video {
            match gl.upload(&app.canvas, planes) {
                Ok(()) => return Ok(true),
                Err(e) => {
                    // SDL's textures would convert every 10-bit picture on the CPU: have the decoder make NV12.
                    let reconnect = app.frame_output != FrameOutput::Nv12;
                    log::error!("OpenGL video failed ({e:#}); switching to SDL video output");
                    app.gl_video = None;
                    app.frame_output = FrameOutput::Nv12;
                    if reconnect {
                        return Ok(false);
                    }
                }
            }
        }
        if self.fallback.is_none() {
            self.fallback = Some(VideoTexture::create(self.creator, width, height)?);
        }
        self.fallback.as_mut().map_or(Ok(()), |t| t.upload(self.creator, planes))?;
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

    /// Returns true if OpenGL output failed while the decoder makes frames only it takes well (DMABuf or P010), so a
    /// reconnect is needed to reopen the decoder for NV12.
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
                let reconnect = app.frame_output != FrameOutput::Nv12;
                app.gl_video = None;
                app.frame_output = FrameOutput::Nv12;
                return reconnect;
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

struct PendingBitrateCap {
    req_id: u32,
    requested_kbps: u32,
    attempts: u8,
    last_sent: Instant,
}

#[derive(Debug, PartialEq, Eq)]
enum BitrateCapUpdate {
    Retry { req_id: u32, requested_kbps: u32 },
    Toast(String),
}

fn update_pending_bitrate(
    pending: &mut Option<PendingBitrateCap>,
    ack: Option<crate::net::BitrateCapAck>,
    now: Instant,
    preset_idx: &mut usize,
    settings: &mut Settings,
) -> Option<BitrateCapUpdate> {
    let request = pending.as_mut()?;
    if let Some((req_id, applied_kbps, _, _)) = ack
        && req_id == request.req_id
    {
        let suffix = if applied_kbps == request.requested_kbps { "" } else { " (HOST LIMIT)" };
        *pending = None;
        *preset_idx = nearest_bitrate_preset_idx(applied_kbps);
        settings.max_bitrate_kbps = Some(applied_kbps);
        settings.save();
        return Some(BitrateCapUpdate::Toast(format!("MAX BITRATE: {} MBPS{suffix}", applied_kbps / 1000)));
    }
    if now.duration_since(request.last_sent) < Duration::from_millis(250) {
        return None;
    }
    if request.attempts < 4 {
        request.attempts += 1;
        request.last_sent = now;
        return Some(BitrateCapUpdate::Retry {
            req_id: request.req_id,
            requested_kbps: request.requested_kbps,
        });
    }
    *pending = None;
    Some(BitrateCapUpdate::Toast("MAX BITRATE NOT CONFIRMED".into()))
}

/// Switches how the mouse reaches the PC, and says so. Relative mode holds the Deck's pointer in the window, but only
/// while the window has focus: the Steam menu needs it free.
fn switch_mouse_mode(app: &SdlApp, pointer: &mut Pointer, mode: MouseMode, has_focus: bool) -> (String, Instant, Duration) {
    log::info!("Shortcut triggered: MOUSE -> {mode:?}");
    match mode {
        MouseMode::Relative => {
            pointer.clear_position();
            if has_focus {
                app.sdl.mouse().set_relative_mouse_mode(true);
            }
            ("MOUSE: RELATIVE (FPS) - CTRL+SHIFT+M OR LB+RB+R3 TO EXIT".to_string(), Instant::now(), Duration::from_secs(3))
        }
        MouseMode::Absolute => {
            app.sdl.mouse().set_relative_mouse_mode(false);
            app.sdl.mouse().show_cursor(false);
            ("MOUSE: ABSOLUTE (DESKTOP/TOUCH)".to_string(), Instant::now(), Duration::from_secs(2))
        }
    }
}

fn mute_chord_pressed(raw: u32, suppressed: u32) -> bool {
    let chord = buttons::LB | buttons::RB | buttons::LSTICK;
    raw & chord == chord && suppressed & buttons::LSTICK == 0
}

fn toggle_mute(muted: &AtomicBool, audio: &Option<AudioState>) -> (String, Instant, Duration) {
    let next = !muted.fetch_xor(true, Ordering::Relaxed);
    if let Some(AudioState::Open(output)) = audio {
        output.set_muted(next);
    }
    let label = if next { "AUDIO MUTED" } else { "AUDIO UNMUTED" };
    (label.into(), Instant::now(), Duration::from_secs(2))
}

/// The newest rumble from the host, (low, high, duration ms), until the UI takes it. A newer one replaces it, so a
/// stop is never lost to a full queue.
pub type RumbleSlot = Arc<Mutex<Option<(u16, u16, u16)>>>;

#[allow(clippy::too_many_arguments)]
pub fn run_ui_session(
    app: &mut SdlApp,
    target_fps: u16,
    initial_max_bitrate_kbps: u32,
    initial_show_hud: bool,
    enable_audio: bool,
    has_launcher: bool,
    mailbox: Arc<FrameMailbox>,
    audio_rx: AudioPackets,
    rumble: RumbleSlot,
    mut input_sender: InputSender,
    stats: Arc<Mutex<TelemetryStats>>,
) -> Result<UiExitReason> {
    #[cfg(target_os = "linux")]
    unsafe {
        libc::prctl(libc::PR_SET_TIMERSLACK, 1, 0, 0, 0);
    }
    let mut pacing_mode =
        app.settings.pacing.as_deref().and_then(PacingMode::from_tag).unwrap_or(PacingMode::AdaptiveSmooth);
    set_vsync(&app.canvas, pacing_mode);

    let audio_muted = Arc::clone(&app.audio_muted);
    let mut audio = enable_audio.then(|| match open_audio(app, audio_rx, &stats, &audio_muted) {
        Ok(output) => AudioState::Open(output),
        Err(e) => {
            log::warn!("No sound ({:#}); continuing with video only, retrying", e.error);
            AudioState::Closed(e.packets)
        }
    });
    let mut audio_recovery = AudioRecovery::new(Instant::now());
    let mut last_path_label = String::new();

    let texture_creator = app.canvas.texture_creator();
    let mut video_out = VideoOutput {
        creator: &texture_creator,
        fallback: None,
        map_failures: PlaneMapFailures::default(),
        #[cfg(target_os = "linux")]
        in_use: [None, None],
    };
    // Text of the waiting card and the Shortcuts Overlay, rasterized once and reused every frame.
    let mut fonts = FontCache::new(&texture_creator);

    let mut held = HeldInput::default();
    let mut held_sent = Instant::now();
    let mut pointer = Pointer::default();
    let mut mouse_mode = MouseMode::Absolute;
    let mut mouse_mode_chord_armed = true;
    // The M of Ctrl+Shift+M went to the shortcut, so its release must not reach the PC either.
    let mut swallow_m_release = false;
    let mut has_focus = true;
    let mut told_where_the_pointer_goes = false;
    let mut last_mouse_sent = Instant::now();
    // The PC draws its pointer into the picture. A second one on the Deck, somewhere else, only confuses.
    let cursor_was_showing = app.sdl.mouse().is_cursor_showing();
    app.sdl.mouse().show_cursor(false);
    let mut last_gp = GamepadState::default();
    let mut last_gp_sent = Instant::now();
    let mut had_controller = !app.controllers.is_empty();
    let mut neutral_gp_retries: u8 = 0;
    let mut next_neutral_gp_at = Instant::now();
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
    let mut help_open = false;
    let mut preset_idx: usize = nearest_bitrate_preset_idx(initial_max_bitrate_kbps);
    let mut bitrate_req_id: u32 = 0;
    let mut pending_bitrate: Option<PendingBitrateCap> = None;
    let mut toast: Option<(String, Instant, Duration)> = None;
    let mut last_timing_log = Instant::now();
    let mut events: Vec<Event> = Vec::with_capacity(16);
    let mut last_resync: Option<Instant> = None;
    let mut stall_request = None;
    let mut last_update_state = ClientUpdateState::Idle;
    let mut last_update_poll = Instant::now();

    let result: Result<UiExitReason> = (|| loop {
        if has_launcher && last_update_poll.elapsed() >= Duration::from_millis(250) {
            last_update_poll = Instant::now();
            let state = app.updater.state();
            if state != last_update_state {
                let message = match &state {
                    ClientUpdateState::Available { version, .. } => Some(format!("UPDATE V{version} AVAILABLE IN LAUNCHER")),
                    ClientUpdateState::ReadyToRestart { version, .. } => Some(format!("V{version} INSTALLED · RESTART FROM LAUNCHER")),
                    _ => None,
                };
                if let Some(message) = message {
                    toast = Some((message, Instant::now(), Duration::from_secs(4)));
                    force_redraw = true;
                }
                last_update_state = state;
            }
        }
        let (connected, wifi, decoder_failed, action, bitrate_cap_ack, cur_rtt_ms, cur_path_label) = {
            let mut st = stats.lock().unwrap();
            if st.host_disconnected {
                return Ok(UiExitReason::HostDisconnected);
            }
            (
                st.connected,
                st.wifi,
                st.decoder_error.is_some(),
                decoder_action(&st, Instant::now(), &mut stall_request),
                st.bitrate_cap_ack.take(),
                st.rtt_ms,
                st.path_label.clone(),
            )
        };
        if !cur_path_label.is_empty() {
            if !last_path_label.is_empty() && cur_path_label != last_path_label {
                toast = Some((
                    format!("PATH SWITCHED -> {cur_path_label}"),
                    Instant::now(),
                    Duration::from_secs(3),
                ));
                force_redraw = true;
            }
            last_path_label = cur_path_label;
        }
        if !connected || (decoder_failed && check_decoder_recovery(&stats, &mut app.frame_output, &input_sender)) {
            return Ok(UiExitReason::ReconnectNeeded);
        }
        match action {
            DecoderAction::RequestKeyframe => {
                input_sender.send_keyframe_req();
                last_resync = stall_request;
            }
            DecoderAction::Reconnect => {
                log::warn!("Decoder stopped producing pictures, reopening stream");
                app.frame_output = next_frame_output_on_decoder_error(app.frame_output);
                input_sender.send_disconnect();
                return Ok(UiExitReason::ReconnectNeeded);
            }
            DecoderAction::Wait => {}
        }
        let is_wifi_rtt = wifi.is_some();
        match wifi.filter(WifiLink::is_weak) {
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
        let now = Instant::now();
        match update_pending_bitrate(&mut pending_bitrate, bitrate_cap_ack, now, &mut preset_idx, &mut app.settings) {
            Some(BitrateCapUpdate::Retry { req_id, requested_kbps }) => {
                input_sender.send_bitrate_cap_with_id(requested_kbps, req_id);
            }
            Some(BitrateCapUpdate::Toast(message)) => {
                toast = Some((message, now, Duration::from_secs(2)));
                force_redraw = true;
            }
            None => {}
        }

        // Forward real-time hardware Force Feedback (FF_RUMBLE) to Steam Deck HD haptics!
        // Without focus the Steam menu has the controller: drop the game's rumble rather than shake it.
        let latest_rumble = rumble.lock().unwrap().take();
        if let Some((low, high, dur_ms)) = latest_rumble
            && has_focus
        {
            for gc in app.controllers.values_mut() {
                let _ = gc.set_rumble(low, high, u32::from(dur_ms));
            }
        }

        // Frames after one the decoder dropped lack their references until the next keyframe.
        let resync_gap = Duration::from_millis((cur_rtt_ms * 2.5 + 180.0).clamp(250.0, 900.0) as u64);
        if stall_request.is_none() && mailbox.needs_keyframe() && last_resync.is_none_or(|t| t.elapsed() >= resync_gap) {
            input_sender.send_keyframe_req();
            last_resync = Some(Instant::now());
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
                Event::AudioDeviceAdded { iscapture: false, .. } | Event::AudioDeviceRemoved { iscapture: false, .. } => {
                    audio_recovery.device_changed(Instant::now());
                }
                Event::KeyDown {
                    scancode: Some(sc),
                    keymod,
                    repeat: false,
                    ..
                } => {
                    if sc == Scancode::F1 {
                        help_open = !help_open;
                        force_redraw = true;
                        continue;
                    }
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
                    if sc == Scancode::F11 || (sc == Scancode::F && ctrl_shift) {
                        let fullscreen = !app.fullscreen();
                        if app.set_fullscreen(fullscreen).is_ok() {
                            toast = Some((
                                if fullscreen { "FULLSCREEN ON" } else { "FULLSCREEN OFF" }.to_string(),
                                Instant::now(),
                                Duration::from_secs(2),
                            ));
                        }
                        force_redraw = true;
                        continue;
                    }
                    if sc == Scancode::A && ctrl_shift {
                        toast = Some(toggle_mute(&audio_muted, &audio));
                        force_redraw = true;
                        continue;
                    }
                    if (sc == Scancode::Up || sc == Scancode::Down) && ctrl_shift {
                        let current_idx = pending_bitrate
                            .as_ref()
                            .map_or(preset_idx, |p| nearest_bitrate_preset_idx(p.requested_kbps));
                        let requested_idx = if sc == Scancode::Up {
                            (current_idx + 1).min(BITRATE_PRESETS_KBPS.len() - 1)
                        } else {
                            current_idx.saturating_sub(1)
                        };
                        let cap = BITRATE_PRESETS_KBPS[requested_idx];
                        bitrate_req_id = bitrate_req_id.wrapping_add(1).max(1);
                        input_sender.send_bitrate_cap_with_id(cap, bitrate_req_id);
                        let now = Instant::now();
                        pending_bitrate = Some(PendingBitrateCap {
                            req_id: bitrate_req_id,
                            requested_kbps: cap,
                            attempts: 1,
                            last_sent: now,
                        });
                        toast = Some((
                            format!("MAX BITRATE: {} MBPS (APPLYING…)", cap / 1000),
                            now,
                            Duration::from_secs(2),
                        ));
                        force_redraw = true;
                        continue;
                    }
                    if sc == Scancode::P && ctrl_shift {
                        pacing_mode = pacing_mode.next();
                        let now = Instant::now();
                        playout = Playout::new(now, target_fps);
                        for (due, _) in &mut held_frames {
                            *due = (*due).min(now);
                        }
                        app.settings.pacing = Some(pacing_mode.hud_tag().to_string());
                        app.settings.save();
                        set_vsync(&app.canvas, pacing_mode);
                        toast = Some((pacing_mode.toast_label().to_string(), now, Duration::from_secs(2)));
                        force_redraw = true;
                        continue;
                    }
                    if sc == Scancode::K && ctrl_shift {
                        input_sender.send_keyframe_req();
                        toast = Some(("KEYFRAME REFRESHED".to_string(), Instant::now(), Duration::from_secs(2)));
                        force_redraw = true;
                        continue;
                    }
                    if sc == Scancode::R && ctrl_shift {
                        input_sender.send_disconnect();
                        return Ok(UiExitReason::ReconnectRequested);
                    }
                    if sc == Scancode::Q && ctrl_shift {
                        input_sender.send_disconnect();
                        return Ok(UiExitReason::UserQuit);
                    }
                    if has_launcher && sc == Scancode::L && ctrl_shift {
                        input_sender.send_disconnect();
                        return Ok(UiExitReason::ReturnToLauncher);
                    }
                    if sc == Scancode::M && ctrl_shift {
                        mouse_mode = mouse_mode.toggle();
                        toast = Some(switch_mouse_mode(app, &mut pointer, mouse_mode, has_focus));
                        force_redraw = true;
                        swallow_m_release = true;
                        continue;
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
                    if sc == Scancode::F1 || sc == Scancode::F3 || sc == Scancode::F11 {
                        continue;
                    }
                    if sc == Scancode::M && std::mem::take(&mut swallow_m_release) {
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
                // Nothing that was under way may carry on while the window is away: no hold toward leaving, no half
                // chord, no rumble, no stick or button the game still thinks is held, and the pointer let go.
                Event::Window { win_event: WindowEvent::FocusLost, .. } => {
                    has_focus = false;
                    held = HeldInput::default();
                    input_sender.send_input(InputEvent::Held(held), true);
                    held_sent = Instant::now();
                    pointer.reset();
                    leaving = None;
                    help_open = false;
                    hud_chord = HudChord::Idle;
                    app.stop_all_rumble();
                    app.sdl.mouse().set_relative_mouse_mode(false);
                    if last_gp != GamepadState::default() {
                        last_gp = GamepadState::default();
                        suppressed_until_release = 0;
                        input_sender.send_input(InputEvent::Gamepad(last_gp), true);
                        last_gp_sent = Instant::now();
                        neutral_gp_retries = 2;
                        next_neutral_gp_at = last_gp_sent + Duration::from_millis(50);
                    }
                    force_redraw = true;
                }
                Event::Window { win_event: WindowEvent::FocusGained, .. } => {
                    has_focus = true;
                    app.sdl.mouse().set_relative_mouse_mode(mouse_mode == MouseMode::Relative);
                    app.sdl.mouse().show_cursor(false);
                    force_redraw = true;
                }
                Event::Window {
                    win_event:
                        WindowEvent::Resized(..) | WindowEvent::SizeChanged(..) | WindowEvent::Exposed,
                    ..
                } => {
                    force_redraw = true;
                }
                // Steam turns a touch into the pointer jumping to the finger, then a click: the position carries it.
                Event::MouseMotion { which, x, y, xrel, yrel, .. } => {
                    let is_touch = which == TOUCH_MOUSE_ID;
                    pointer.on_motion(mouse_mode, is_touch, (x, y), (xrel, yrel), video_out.picture_rect(app));
                }
                Event::MouseButtonDown { mouse_btn, x, y, .. } => {
                    let Some(bit) = mouse_button_bit(mouse_btn) else { continue };
                    held.mouse_buttons |= bit;
                    if mouse_mode == MouseMode::Absolute {
                        pointer.place(x, y, video_out.picture_rect(app));
                    }
                    input_sender.send_input(pointer.message(0, held.mouse_buttons), true);
                    last_mouse_sent = Instant::now();
                }
                Event::MouseButtonUp { mouse_btn, x, y, .. } => {
                    let Some(bit) = mouse_button_bit(mouse_btn) else { continue };
                    held.mouse_buttons &= !bit;
                    if mouse_mode == MouseMode::Absolute {
                        pointer.place(x, y, video_out.picture_rect(app));
                    }
                    input_sender.send_input(pointer.message(0, held.mouse_buttons), true);
                    last_mouse_sent = Instant::now();
                }
                Event::MouseWheel { y, direction, mouse_x, mouse_y, .. } => {
                    let wheel_y = normalize_wheel_y(y, direction == MouseWheelDirection::Flipped);
                    if wheel_y == 0 {
                        continue;
                    }
                    if should_place_wheel(mouse_mode, mouse_x, mouse_y, pointer.at().is_some()) {
                        pointer.place(mouse_x, mouse_y, video_out.picture_rect(app));
                    }
                    input_sender.send_input(pointer.message(wheel_y, held.mouse_buttons), true);
                    last_mouse_sent = Instant::now();
                }
                _ => {}
            }
        }

        // A device that went away, came back or stopped asking for sound: open the sound output again.
        if let Some(state) = &audio {
            let callbacks = match state {
                AudioState::Open(output) => Some(output.callback_count()),
                AudioState::Closed(_) => None,
            };
            if audio_recovery.should_reopen(Instant::now(), callbacks)
                && let Some(state) = audio.take()
            {
                let packets = match state {
                    AudioState::Open(output) => {
                        log::warn!("Sound output stalled or its device changed; reopening it");
                        output.into_packets()
                    }
                    AudioState::Closed(packets) => packets,
                };
                audio = Some(match open_audio(app, packets, &stats, &audio_muted) {
                    Ok(output) => {
                        log::info!("Sound output reopened");
                        audio_recovery.opened(Instant::now(), output.callback_count());
                        AudioState::Open(output)
                    }
                    Err(e) => {
                        log::debug!("Sound output still unavailable ({:#})", e.error);
                        audio_recovery.open_failed(Instant::now());
                        AudioState::Closed(e.packets)
                    }
                });
            }
        }

        // Flush coalesced mouse motion (500Hz on Wi-Fi, 1000Hz on Wired) and analog updates (250Hz on Wi-Fi,
        // 500Hz on Wired): halves stick/mouse input lag on Wi-Fi & Tailscale while staying lightweight on airtime.
        // Button presses/releases are ALWAYS sent instantaneously (0ms delay)!
        let mouse_min_gap = if is_wifi_rtt {
            Duration::from_millis(2)
        } else {
            Duration::from_millis(1)
        };
        let analog_min_gap = if is_wifi_rtt {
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

        // Poll ALL merged Steam Deck controllers + intercept StreamDeck chords cleanly (no leaking to game!)
        // Not while the window is away: the Steam menu is using the controller then.
        let has_controller = !app.controllers.is_empty();
        if has_focus && let Some(mut gp) = read_merged_controllers(&app.controllers) {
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
                Some((UiExitReason::ReconnectRequested, "RECONNECT"))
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
                // The hold shows as its own progress pill, so whatever toast is up stays up.
                (Some((reason, _)), _) => {
                    leaving = Some((reason, Instant::now()));
                    force_redraw = true;
                }
                (None, Some(_)) => {
                    leaving = None;
                    force_redraw = true;
                }
                (None, None) => {}
            }
            if let Some((reason, _)) = leaving {
                suppress_mask |= match reason {
                    UiExitReason::UserQuit => buttons::START | buttons::BACK,
                    UiExitReason::ReturnToLauncher => buttons::A,
                    UiExitReason::ReconnectRequested => buttons::X,
                    UiExitReason::HostDisconnected | UiExitReason::ReconnectNeeded => unreachable!("not a shortcut"),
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
                    let current_idx = pending_bitrate.as_ref()
                        .map_or(preset_idx, |p| nearest_bitrate_preset_idx(p.requested_kbps));
                    let requested_idx = if br_up {
                        (current_idx + 1).min(BITRATE_PRESETS_KBPS.len() - 1)
                    } else {
                        current_idx.saturating_sub(1)
                    };
                    let cap = BITRATE_PRESETS_KBPS[requested_idx];
                    bitrate_req_id = bitrate_req_id.wrapping_add(1).max(1);
                    input_sender.send_bitrate_cap_with_id(cap, bitrate_req_id);
                    let now = Instant::now();
                    pending_bitrate = Some(PendingBitrateCap {
                        req_id: bitrate_req_id,
                        requested_kbps: cap,
                        attempts: 1,
                        last_sent: now,
                    });
                    toast = Some((
                        format!("MAX BITRATE: {} MBPS (APPLYING…)", cap / 1000),
                        now,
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
                    // What the last mode learned about lateness (under VSync, its waits) does not carry over.
                    let now = Instant::now();
                    playout = Playout::new(now, target_fps);
                    for (due, _) in &mut held_frames {
                        *due = (*due).min(now);
                    }
                    app.settings.pacing = Some(pacing_mode.hud_tag().to_string());
                    app.settings.save();
                    set_vsync(&app.canvas, pacing_mode);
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

            // 8. Shortcuts Overlay, opened and closed: LB + RB + Menu (Start), or F1
            if holding_lb_rb && (gp.buttons & buttons::START) != 0 && (gp.buttons & buttons::BACK) == 0 {
                suppress_mask |= buttons::START;
                if help_chord_armed {
                    help_open = !help_open;
                    force_redraw = true;
                    help_chord_armed = false;
                }
            } else {
                help_chord_armed = true;
            }

            if mute_chord_pressed(gp.buttons, suppressed_until_release) {
                suppress_mask |= buttons::LSTICK;
                toast = Some(toggle_mute(&audio_muted, &audio));
                force_redraw = true;
            }

            // 9. Mouse Mode (Absolute <-> Relative for mouse-look games): LB + RB + R3
            if holding_lb_rb && (gp.buttons & buttons::RSTICK) != 0 {
                suppress_mask |= buttons::RSTICK;
                if mouse_mode_chord_armed {
                    mouse_mode = mouse_mode.toggle();
                    toast = Some(switch_mouse_mode(app, &mut pointer, mouse_mode, has_focus));
                    force_redraw = true;
                    mouse_mode_chord_armed = false;
                }
            } else {
                mouse_mode_chord_armed = true;
            }

            // Remember any button consumed by a shortcut chord until it is physically released,
            // so releasing LB/RB first never leaks chord buttons into the game (here or on post-present flush).
            let raw_buttons = gp.buttons;
            suppressed_until_release |= suppress_mask;
            suppressed_until_release &= raw_buttons;
            gp.buttons &= !suppressed_until_release;

            let buttons_changed = gp.buttons != last_gp.buttons;
            if buttons_changed
                || (analog_moved(&gp, &last_gp) && last_gp_sent.elapsed() >= analog_min_gap)
                || last_gp_sent.elapsed() >= Duration::from_millis(35)
            {
                input_sender.send_input(InputEvent::Gamepad(gp), buttons_changed);
                neutral_gp_retries = 0;
                last_gp = gp;
                last_gp_sent = Instant::now();
            }
        } else if !has_controller && had_controller {
            suppressed_until_release = 0;
            last_gp = GamepadState::default();
            input_sender.send_input(InputEvent::Gamepad(last_gp), true);
            last_gp_sent = Instant::now();
            neutral_gp_retries = 2;
            next_neutral_gp_at = last_gp_sent + Duration::from_millis(50);
        }
        had_controller = has_controller;
        if neutral_gp_retries > 0 && Instant::now() >= next_neutral_gp_at {
            input_sender.send_input(InputEvent::Gamepad(GamepadState::default()), true);
            neutral_gp_retries -= 1;
            next_neutral_gp_at = Instant::now() + Duration::from_millis(70);
        }

        // Wakes for a new frame, for a held one coming due, or after 1 ms to poll the controls again: a longer gap
        // delays every press and beats against the mouse's send rate.
        let next_due = held_frames.front().map(|(due, _)| due.saturating_duration_since(Instant::now()));
        let wait = next_due.unwrap_or(Duration::MAX).min(Duration::from_millis(1));
        if let Some(frame) = mailbox.take_timeout(wait) {
            let now = Instant::now();
            let due = if pacing_mode == PacingMode::AdaptiveSmooth {
                frame.meta.map_or(now, |m| playout.due(m.send_time_us, now))
            } else {
                now
            };
            held_frames.push_back((due, frame));
        }
        let mut upload_time = None;
        let mut newest_due = None;
        // The decoder has few surfaces to spare, so never sit on more than two: discard excess stale frames
        // rather than displaying an older frame ahead of newer ones.
        while held_frames.len() > 2 {
            held_frames.pop_front();
        }
        while held_frames.front().is_some_and(|(due, _)| *due <= Instant::now()) {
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
        let animating = toast.is_some() || leaving.is_some() || help_open;
        if force_redraw || (periodic_redraw && (!has_video || animating || stalled)) {
            force_redraw = false;
            let present_started = Instant::now();
            last_present = Some(present_started);
            let (out_w, out_h) = app.canvas.output_size().unwrap_or((1280, 800));
            let scale = app.ui_scale(out_w, out_h);
            let (out_w, out_h) = (out_w as i32, out_h as i32);
            let x_inset = scale.safe_margin_x + scale.px(12);
            let y_inset = scale.safe_margin_y + scale.px(12);
            let pill_max_w = out_w.saturating_sub(2 * x_inset);
            let mut hud_bottom_y = y_inset;
            let mut bottom_y = out_h.saturating_sub(scale.safe_margin_y + scale.px(18));

            if has_video {
                app.canvas.set_draw_color(Color::RGB(0, 0, 0));
                app.canvas.clear();
                if video_out.draw(app) {
                    input_sender.send_disconnect();
                    return Ok(UiExitReason::ReconnectNeeded);
                }

                let hud_stats = (hud_mode != HudMode::Off).then(|| stats.lock().unwrap().clone());
                if let Some(st) = &hud_stats {
                    let game = st.game_fps.map_or(String::new(), |fps| format!(" · Game {fps} FPS"));
                    let rel = if mouse_mode == MouseMode::Relative { " · Rel mouse" } else { "" };
                    let muted = if audio_muted.load(Ordering::Relaxed) { " · Muted" } else { "" };
                    let compact_line = format!(
                        "{} {:.0} FPS · {:.1} Mbps · {:.1} ms · Loss {:.1}% · {}{game}{rel}{muted}",
                        st.codec, st.fps, st.bitrate_mbps, st.rtt_ms, st.loss_pct, st.path_label
                    );
                    let detail_line = (hud_mode == HudMode::Detailed).then(|| {
                        let cap_mbps = BITRATE_PRESETS_KBPS[preset_idx] / 1000;
                        let est_ms = st.rtt_ms * 0.5 + st.decode_ms + st.render_ms + st.present_ms;
                        let wifi = st.wifi.map_or(String::new(), |link| {
                            format!(" · Wi-Fi {} {} dBm ↓{:.0} ↑{:.0} Mbps",
                                link.band(), link.signal_dbm, link.rx_mbps, link.tx_mbps)
                        });
                        format!(
                            "Est. {est_ms:.1} ms · Decode {:.1} · Draw {:.1} · Present {:.1} · Jitter {:.1} · FEC {} · NACK {} · Cap {cap_mbps} Mbps · {}{wifi}",
                            st.decode_ms, st.render_ms, st.present_ms, st.jitter_ms,
                            st.fec_recovered_total, st.nack_sent_total, pacing_mode.hud_tag()
                        )
                    });
                    hud_bottom_y += draw_telemetry(&mut app.canvas, &mut fonts, x_inset, y_inset,
                        pill_max_w, st, &compact_line, detail_line.as_deref(), scale) + scale.px(6);
                }
                let notice = match &hud_stats {
                    Some(st) => stall_notice(last_new_frame_at.elapsed(), st),
                    None if stalled => stall_notice(last_new_frame_at.elapsed(), &stats.lock().unwrap()),
                    None => None,
                };
                if hud_mode == HudMode::Off && mouse_mode == MouseMode::Relative {
                    let pill = "REL MOUSE · Ctrl+Shift+M";
                    let (scale, fitted) = fit_pill_text(pill, 1, pill_max_w);
                    let (pw, _) = hud_pill_size(&fitted, scale);
                    let x = out_w.saturating_sub(pw + x_inset).max(x_inset);
                    draw_hud_pill_fitted(&mut app.canvas, x, y_inset, scale, pill_max_w, &fitted, Color::RGB(255, 195, 75));
                }
                if let Some(notice) = notice {
                    let (scale, fitted) = fit_pill_text(&notice, 2, pill_max_w);
                    let y = bottom_y.saturating_sub(hud_pill_size(&fitted, scale).1);
                    let (_, ph) = draw_hud_pill_fitted(&mut app.canvas, x_inset, y, scale, pill_max_w, &fitted, Color::RGB(255, 195, 75));
                    if ph > 0 {
                        bottom_y = y - 8;
                    }
                }
            } else {
                app.canvas.set_draw_color(Color::RGB(10, 14, 20));
                app.canvas.clear();
                let st = stats.lock().unwrap().clone();
                let (headline, detail, accent) = match &st.decoder_error {
                    Some(err) => ("Decoder error", err.clone(), theme::ACCENT_CORAL),
                    None => (
                        "Waiting for video",
                        format!(
                            "{} · {} · received {} · decoded {} · RTT {:.1} ms",
                            st.path_label, st.codec, st.frames_received, st.decoded_frames, st.rtt_ms
                        ),
                        theme::ACCENT_SKY,
                    ),
                };
                // Esc goes to the game here, so the cue names only what really leaves.
                let cue = if has_launcher {
                    "Hold LB+RB+View+Menu or Ctrl+Shift+Q to quit · Hold LB+RB+A for the launcher"
                } else {
                    "Hold LB+RB+View+Menu or Ctrl+Shift+Q to quit"
                };
                draw_status_card(&mut app.canvas, &mut fonts, headline, &detail, Some(cue), accent, scale);
            }

            if let Some((ref msg, ts, dur)) = toast {
                if ts.elapsed() < dur {
                    let tscale = if msg.chars().count() > 36 { 1 } else { 2 };
                    draw_hud_pill_fitted(&mut app.canvas, x_inset, hud_bottom_y, tscale, pill_max_w, msg, Color::RGB(90, 195, 255));
                } else {
                    toast = None;
                }
            }

            if help_open {
                draw_help_overlay(&mut app.canvas, &mut fonts, has_launcher, scale);
            }

            if let Some((reason, since)) = leaving {
                let (label, accent) = leave_hold_label(reason);
                let progress = since.elapsed().as_secs_f32() / LEAVE_HOLD.as_secs_f32();
                draw_leave_progress(&mut app.canvas, &mut fonts, out_w / 2, bottom_y, pill_max_w, label, progress, accent, scale);
            }

            let drawn = present_started.elapsed();
            // Flush late input on both sides of the potentially blocking VSync wait.
            let mut flush_input = |app: &mut SdlApp| {
                if pointer.has_news() && last_mouse_sent.elapsed() >= mouse_min_gap {
                    input_sender.send_input(pointer.message(0, held.mouse_buttons), false);
                    last_mouse_sent = Instant::now();
                }
                app.event_pump.pump_events();
                if has_focus && let Some(mut gp) = read_merged_controllers(&app.controllers) {
                    let lb_rb = buttons::LB | buttons::RB;
                    suppressed_until_release &= gp.buttons;
                    gp.buttons &= !suppressed_until_release;
                    let buttons_changed = gp.buttons != last_gp.buttons;
                    let analog_due = analog_moved(&gp, &last_gp) && last_gp_sent.elapsed() >= analog_min_gap;
                    if (gp.buttons & lb_rb) != lb_rb && (buttons_changed || analog_due) {
                        input_sender.send_input(InputEvent::Gamepad(gp), buttons_changed);
                        neutral_gp_retries = 0;
                        last_gp = gp;
                        last_gp_sent = Instant::now();
                    }
                }
            };
            flush_input(app);
            let swap_started = Instant::now();
            app.canvas.present();
            let present_ms = swap_started.elapsed().as_secs_f32() * 1000.0;
            flush_input(app);
            if let Some(upload) = upload_time {
                let ms = (upload + drawn).as_secs_f32() * 1000.0;
                let mut st = stats.lock().unwrap();
                st.present_ms = if st.present_ms == 0.0 { present_ms } else { 0.9 * st.present_ms + 0.1 * present_ms };
                st.render_ms = if st.render_ms == 0.0 { ms } else { 0.9 * st.render_ms + 0.1 * ms };
                if last_timing_log.elapsed() >= Duration::from_secs(5) {
                    last_timing_log = Instant::now();
                    log::debug!("decode {:.2} ms, upload+draw {:.2} ms, {:.1} fps", st.decode_ms, st.render_ms, st.fps);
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
    app.sdl.mouse().set_relative_mouse_mode(false);
    app.sdl.mouse().show_cursor(cursor_was_showing);
    result
}

/// Whether a stick or trigger moved by more than ADC jitter.
fn analog_moved(gp: &GamepadState, last: &GamepadState) -> bool {
    gp.lx.abs_diff(last.lx) > 32
        || gp.ly.abs_diff(last.ly) > 32
        || gp.rx.abs_diff(last.rx) > 32
        || gp.ry.abs_diff(last.ry) > 32
        || gp.lt.abs_diff(last.lt) > 1
        || gp.rt.abs_diff(last.rt) > 1
}

#[derive(Debug, PartialEq, Eq)]
enum DecoderAction {
    Wait,
    RequestKeyframe,
    Reconnect,
}

/// Only complete frames passed to the decoder count. A quiet network has its own watchdog.
fn decoder_action(st: &TelemetryStats, now: Instant, requested_at: &mut Option<Instant>) -> DecoderAction {
    let stalled = st.awaiting_decode_since.zip(st.last_encoded_at).is_some_and(|(first, last)| {
        last.saturating_duration_since(first) > Duration::from_millis(2500)
    });
    if !st.decoder_eos && !stalled {
        *requested_at = None;
        return DecoderAction::Wait;
    }
    match *requested_at {
        None => {
            *requested_at = Some(now);
            DecoderAction::RequestKeyframe
        }
        Some(sent) if st.decoder_eos || now.saturating_duration_since(sent) >= Duration::from_millis(500) => {
            DecoderAction::Reconnect
        }
        Some(_) => DecoderAction::Wait,
    }
}

/// What to ask the decoder for after it failed: one step simpler each time, and NV12 again once nothing simpler is
/// left. The session always reconnects, so a failed decoder never leaves the last picture frozen on screen.
fn next_frame_output_on_decoder_error(current: FrameOutput) -> FrameOutput {
    match current {
        FrameOutput::DmaBuf => FrameOutput::TenBit,
        FrameOutput::TenBit | FrameOutput::Nv12 => FrameOutput::Nv12,
    }
}

fn check_decoder_recovery(
    stats: &Arc<Mutex<TelemetryStats>>,
    frame_output: &mut FrameOutput,
    input_sender: &InputSender,
) -> bool {
    let decoder_error = stats.lock().unwrap().decoder_error.take();
    let Some(error) = decoder_error else { return false };
    let next = next_frame_output_on_decoder_error(*frame_output);
    log::error!("Decoder failed with {frame_output:?} output ({error}); reconnecting with {next:?}");
    *frame_output = next;
    input_sender.send_disconnect();
    true
}

/// The session's sound output. Closed, it keeps the packets for the next attempt.
enum AudioState {
    Open(AudioOutput),
    Closed(AudioPackets),
}

/// Opens the sound output, starting with what is newest: packets that queued while it was closed are stale.
fn open_audio(
    app: &SdlApp,
    packets: AudioPackets,
    stats: &Arc<Mutex<TelemetryStats>>,
    muted: &Arc<AtomicBool>,
) -> Result<AudioOutput, OpenFailed> {
    while packets.try_recv().is_ok() {}
    match app.sdl.audio() {
        Ok(subsystem) => AudioOutput::open_with_mute(&subsystem, packets, Arc::clone(stats), Arc::clone(muted)),
        Err(e) => Err(OpenFailed { error: anyhow!("SDL2 audio subsystem failed: {e}"), packets }),
    }
}

/// Rapid add/remove events (Bluetooth, PipeWire) settle for this long before one reopen.
const AUDIO_DEBOUNCE: Duration = Duration::from_millis(250);
/// A device that has not asked for sound for this long is gone, though SDL may not say so (sleep/wake, PipeWire restart).
const AUDIO_STALL: Duration = Duration::from_millis(1500);
/// How often to try again while there is no sound output.
const AUDIO_RETRY: Duration = Duration::from_millis(1500);
/// SDL announces every device present when its sound subsystem starts, so device changes this soon after an attempt
/// are its own doing, not the user's.
const AUDIO_SETTLE: Duration = Duration::from_secs(1);

/// Decides when to (re)open the sound output. Pure: the caller tells it the time and what happened.
struct AudioRecovery {
    /// The device's callback count as last seen, and when it last moved.
    callbacks: u64,
    moved_at: Instant,
    /// The last open or attempt to open.
    attempted_at: Instant,
    /// When a device change has settled and the output should reopen.
    reopen_at: Option<Instant>,
}

impl AudioRecovery {
    fn new(now: Instant) -> Self {
        Self { callbacks: 0, moved_at: now, attempted_at: now, reopen_at: None }
    }

    /// A device appeared or went away. Every further change within the debounce delays the reopen again.
    fn device_changed(&mut self, now: Instant) {
        if now.saturating_duration_since(self.attempted_at) >= AUDIO_SETTLE {
            self.reopen_at = Some(now + AUDIO_DEBOUNCE);
        }
    }

    /// Whether to reopen now. `callbacks` is the open device's callback count, `None` while there is none.
    fn should_reopen(&mut self, now: Instant, callbacks: Option<u64>) -> bool {
        if self.reopen_at.is_some_and(|at| now >= at) {
            return true;
        }
        match callbacks {
            None => now.saturating_duration_since(self.attempted_at) >= AUDIO_RETRY,
            Some(count) => {
                if count != self.callbacks {
                    self.callbacks = count;
                    self.moved_at = now;
                }
                now.saturating_duration_since(self.moved_at) >= AUDIO_STALL
            }
        }
    }

    fn opened(&mut self, now: Instant, callbacks: u64) {
        *self = Self { callbacks, ..Self::new(now) };
    }

    fn open_failed(&mut self, now: Instant) {
        self.attempted_at = now;
        self.reopen_at = None;
    }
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
    fn decoder_stall_requests_once_then_recovers_unless_output_resumes() {
        let now = Instant::now();
        let later = now + Duration::from_millis(2501);
        let mut st = TelemetryStats::default();
        let mut request = None;
        st.record_encoded(now - Duration::from_secs(3));
        st.record_encoded(now);
        assert_eq!(decoder_action(&st, later, &mut request), DecoderAction::Wait);
        st.record_encoded(now + Duration::from_millis(1300));
        st.record_encoded(later);
        assert_eq!(decoder_action(&st, later, &mut request), DecoderAction::RequestKeyframe);
        assert_eq!(decoder_action(&st, later, &mut request), DecoderAction::Wait);
        let deadline = later + Duration::from_millis(500);
        assert_eq!(decoder_action(&st, deadline, &mut request), DecoderAction::Reconnect);
        st.awaiting_decode_since = None;
        assert_eq!(decoder_action(&st, deadline, &mut request), DecoderAction::Wait);
        assert!(request.is_none());
        st.decoder_eos = true;
        assert_eq!(decoder_action(&st, deadline, &mut request), DecoderAction::RequestKeyframe);
        assert_eq!(decoder_action(&st, deadline, &mut request), DecoderAction::Reconnect);
    }

    #[test]
    fn plane_mapping_reconnects_only_on_five_consecutive_failures() {
        let mut failures = PlaneMapFailures::default();
        for _ in 0..4 {
            assert!(!failures.record(false));
        }
        assert!(!failures.record(true));
        for _ in 0..4 {
            assert!(!failures.record(false));
        }
        assert!(failures.record(false));
    }

    #[test]
    fn mute_chord_toggles_once_per_left_stick_press() {
        let muted = AtomicBool::new(false);
        let chord = buttons::LB | buttons::RB | buttons::LSTICK;
        assert!(!mute_chord_pressed(buttons::LB | buttons::LSTICK, 0));
        assert!(!mute_chord_pressed(buttons::LB | buttons::RB | buttons::RSTICK, 0));
        assert!(mute_chord_pressed(chord, 0));
        toggle_mute(&muted, &None);
        assert!(muted.load(Ordering::Relaxed));
        assert!(!mute_chord_pressed(chord, buttons::LSTICK));
        assert!(mute_chord_pressed(chord, 0));
        toggle_mute(&muted, &None);
        assert!(!muted.load(Ordering::Relaxed));
        assert!(GAMEPAD_SHORTCUTS.iter().any(|entry| entry.0 == "LB+RB + L3"));
    }

    #[test]
    fn decoder_failure_sends_disconnect_and_falls_back_even_with_wifi_redundancy() {
        use std::net::UdpSocket;
        use streamdeck_proto::packet::{PacketType, parse_header};

        let host = UdpSocket::bind("[::1]:0").unwrap();
        host.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
        let peer = crate::net::shared_peer(host.local_addr().unwrap());
        let socket = Arc::new(UdpSocket::bind("[::1]:0").unwrap());
        let stats = Arc::new(Mutex::new(TelemetryStats {
            rtt_ms: 20.0,
            decoder_error: Some("decode failed".into()),
            ..Default::default()
        }));
        let input = InputSender::new(socket, peer, 42, "test-psk", &[1; 16], &[2; 16], Arc::clone(&stats));
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let mut output = FrameOutput::DmaBuf;
            let start = Instant::now();
            let recovered = check_decoder_recovery(&stats, &mut output, &input);
            tx.send((recovered, output, start.elapsed())).unwrap();
        });
        let (recovered, output, elapsed) = rx.recv_timeout(Duration::from_millis(100)).unwrap();
        worker.join().unwrap();
        assert!(recovered);
        assert_eq!(output, FrameOutput::TenBit);
        assert!(elapsed < Duration::from_millis(100));
        for _ in 0..2 {
            let mut buf = [0; 64];
            let (len, _) = host.recv_from(&mut buf).unwrap();
            let (ptype, session_id, _) = parse_header(&buf[..len]).unwrap();
            assert_eq!((ptype, session_id), (PacketType::Disconnect, 42));
        }
    }

    fn pending_bitrate_at(now: Instant) -> Option<PendingBitrateCap> {
        Some(PendingBitrateCap { req_id: 7, requested_kbps: 65_000, attempts: 1, last_sent: now })
    }

    #[test]
    fn bitrate_request_retries_after_a_dropped_packet_and_saves_on_ack() {
        let start = Instant::now();
        let mut pending = pending_bitrate_at(start);
        let mut settings = Settings::default();
        let mut preset = nearest_bitrate_preset_idx(40_000);
        let mut tick = |ms, ack| {
            update_pending_bitrate(&mut pending, ack, start + Duration::from_millis(ms), &mut preset, &mut settings)
        };
        assert_eq!(tick(249, Some((6, 40_000, 5_000, 120_000))), None);
        assert_eq!(tick(250, None), Some(BitrateCapUpdate::Retry { req_id: 7, requested_kbps: 65_000 }));
        assert_eq!(tick(499, None), None);
        assert_eq!(
            tick(499, Some((7, 65_000, 5_000, 120_000))),
            Some(BitrateCapUpdate::Toast("MAX BITRATE: 65 MBPS".into()))
        );
        assert!(pending.is_none());
        assert_eq!(settings.max_bitrate_kbps, Some(65_000));
        assert_eq!(BITRATE_PRESETS_KBPS[preset], 65_000);
    }

    #[test]
    fn bitrate_ack_saves_the_host_limit_and_shows_it_in_the_toast() {
        let now = Instant::now();
        let mut pending = pending_bitrate_at(now);
        let mut settings = Settings::default();
        let mut preset = nearest_bitrate_preset_idx(85_000);
        assert_eq!(
            update_pending_bitrate(&mut pending, Some((7, 39_000, 5_000, 39_000)), now, &mut preset, &mut settings),
            Some(BitrateCapUpdate::Toast("MAX BITRATE: 39 MBPS (HOST LIMIT)".into()))
        );
        assert!(pending.is_none());
        assert_eq!(settings.max_bitrate_kbps, Some(39_000));
        assert_eq!(BITRATE_PRESETS_KBPS[preset], 40_000);
    }

    #[test]
    fn unconfirmed_bitrate_request_expires_after_four_attempts_without_saving() {
        let now = Instant::now();
        let mut pending = pending_bitrate_at(now);
        let mut settings = Settings::default();
        settings.max_bitrate_kbps = Some(40_000);
        let mut preset = nearest_bitrate_preset_idx(40_000);
        for ms in [250, 500, 750] {
            let tick = now + Duration::from_millis(ms);
            assert_eq!(
                update_pending_bitrate(&mut pending, None, tick, &mut preset, &mut settings),
                Some(BitrateCapUpdate::Retry { req_id: 7, requested_kbps: 65_000 })
            );
        }
        assert_eq!(
            update_pending_bitrate(&mut pending, None, now + Duration::from_secs(1), &mut preset, &mut settings),
            Some(BitrateCapUpdate::Toast("MAX BITRATE NOT CONFIRMED".into()))
        );
        assert!(pending.is_none());
        assert_eq!(settings.max_bitrate_kbps, Some(40_000));
        assert_eq!(BITRATE_PRESETS_KBPS[preset], 40_000);
    }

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

    /// Every line a status card draws lies within the card, clear of its sides, and the card within the window.
    fn assert_splash_fits(win: (u32, u32), headline: &str, detail: &str) {
        let l = splash_card_layout(win.0, win.1, headline, detail);
        let card = l.card;
        let (left, right) = (card.x(), card.x() + card.width() as i32);
        let (top, bottom) = (card.y(), card.y() + card.height() as i32);
        assert!(left >= 0 && right <= win.0 as i32 && top >= 0 && bottom <= win.1 as i32, "card {card:?} in {win:?}");
        if win.1 < CARD_H {
            return; // A window shorter than the card: it fills the height, lines may be clipped.
        }
        let cue = "Hold LB+RB+View+Menu or Ctrl+Shift+Q to quit · Hold LB+RB+A for the launcher";
        let (cue_x, cue_w) = centered_text(l.inner_x, l.inner_w, cue, CUE_PX, false);
        let line_h = |px: u16, bold: bool| measure_text("Ag", px, bold).1;
        for (text, px, bold, (x, y, w)) in [
            (headline, l.headline_px, true, l.headline),
            (detail, l.detail_px, false, l.detail),
            (cue, CUE_PX, false, (cue_x, l.cue_y, cue_w)),
        ] {
            // The width is what the font cache actually draws.
            assert_eq!(w, measure_text(&truncate_text(text, px, bold, l.inner_w), px, bold).0, "{text:?}");
            assert!(x >= left + CARD_PAD_X && x + w <= right - CARD_PAD_X, "{text:?} at {px} overflows {card:?} in {win:?}");
            assert!(y > top + 18 && y + line_h(px, bold) <= bottom - 8, "{text:?} at {px} leaves {card:?} vertically");
        }
        assert!(l.headline.1 + line_h(l.headline_px, true) <= l.detail.1, "headline and detail overlap in {win:?}");
        assert!(l.detail.1 + line_h(l.detail_px, false) <= l.cue_y, "detail and cue overlap in {win:?}");
    }

    #[test]
    fn splash_card_keeps_long_lines_inside_the_card() {
        let other_build = ("Your PC runs another StreamDeck build", "Update this device so both match · Esc or LB+RB+View+Menu to quit · Press Y / View for Switch or Pair PC");
        let long_game = "Launching The Elder Scrolls V: Skyrim Special Edition \u{2014} Anniversary Upgrade Pack";
        for win in [(640, 480), (800, 600), (1280, 800), (1920, 1080), (3840, 2160), (320, 240), (100, 400), (640, 120)] {
            assert_splash_fits(win, other_build.0, other_build.1);
            assert_splash_fits(win, long_game, "Please wait for the game to start on your PC");
            assert_splash_fits(win, "StreamDeck", "Connecting to your PC…");
            assert_splash_fits(win, "", "");
        }
    }

    #[test]
    fn splash_card_picks_the_largest_size_that_fits() {
        let (headline, detail) = ("Your PC runs another StreamDeck build", "Update this device so both match · Esc or LB+RB+View+Menu to quit");
        let deck = splash_card_layout(1280, 800, headline, detail);
        assert_eq!(deck.card.width(), 860);
        assert_eq!(deck.headline_px, HEADLINE_PX[0]);
        // Each line is drawn at the largest size whose width fits, and whole when it fits at all.
        for l in [&deck, &splash_card_layout(640, 480, headline, detail)] {
            let fits = |text: &str, px: u16, bold: bool| measure_text(text, px, bold).0 <= l.inner_w;
            let larger_detail = DETAIL_PX.iter().take_while(|&&px| px > l.detail_px);
            assert!(larger_detail.clone().all(|&px| !fits(detail, px, false)), "a larger detail size fits");
            if fits(detail, l.detail_px, false) {
                assert_eq!(l.detail.2, measure_text(detail, l.detail_px, false).0);
            }
            assert!(HEADLINE_PX.iter().take_while(|&&px| px > l.headline_px).all(|&px| !fits(headline, px, true)));
        }
        let small = splash_card_layout(640, 480, headline, detail);
        assert!(small.inner_w < deck.inner_w && small.detail.2 <= small.inner_w, "the narrow card fits its lines");
        // Short lines stay at full size and centered.
        let short = splash_card_layout(1280, 800, "StreamDeck", "Connecting to your PC…");
        assert_eq!((short.headline_px, short.detail_px), (HEADLINE_PX[0], DETAIL_PX[0]));
        let card_mid = short.card.x() + short.card.width() as i32 / 2;
        assert!((short.headline.0 + short.headline.2 / 2 - card_mid).abs() <= 1);
    }

    #[test]
    fn shortcuts_overlay_fits_supported_windows() {
        for has_launcher in [true, false] {
            for (w, h) in [(640, 480), (800, 600), (1280, 800), (1920, 1080), (3840, 2160)] {
                let l = help_overlay_layout(w, h, has_launcher);
                let card = l.card;
                let (left, right) = (card.x(), card.x() + card.width() as i32);
                let (top, bottom) = (card.y(), card.y() + card.height() as i32);
                assert!(left >= 10 && right <= w as i32 - 10 && top >= 10 && bottom <= h as i32 - 10, "{card:?} in {w}x{h}");
                let size = |i: &HelpItem| help_item_size(i.2, i.3, i.4, UiScale::ONE);
                for item in &l.items {
                    let (x, y, _, text, _) = *item;
                    let (iw, ih) = size(item);
                    assert!(x >= left + 12 && x + iw <= right - 12, "{text:?} overflows {card:?}");
                    assert!(y >= top + 12 && y + ih <= bottom - 12, "{text:?} leaves {card:?} vertically");
                }
                // No two lines overlap.
                for (i, a) in l.items.iter().enumerate() {
                    for b in &l.items[i + 1..] {
                        let (aw, ah) = size(a);
                        let (bw, bh) = size(b);
                        let apart_x = a.0 + aw <= b.0 || b.0 + bw <= a.0;
                        let apart_y = a.1 + ah <= b.1 || b.1 + bh <= a.1;
                        assert!(apart_x || apart_y, "{:?} overlaps {:?} in {w}x{h}", a.3, b.3);
                    }
                }
                let has = |text: &str| l.items.iter().any(|i| i.3 == text);
                assert!(has(HELP_TITLE) && has(HELP_CLOSE_HINT) && has("Hold LB+RB + View+Menu") && has("LB+RB + R3"));
                assert!(has("Ctrl+Shift+M") && has("Mouse abs/rel (FPS)") && has("F3") && has("Ctrl+Shift+Q"));
                assert_eq!(has("Hold LB+RB + A"), has_launcher, "launcher row only with a launcher");
                assert_eq!(has("Ctrl+Shift+L"), has_launcher, "launcher key only with a launcher");
            }
        }
        // The Deck gets the large text.
        assert!(help_overlay_layout(1280, 800, true).items.iter().any(|i| i.3 == HELP_TITLE && i.2 == 24));
    }

    #[test]
    fn a_failed_decoder_reopens_one_output_simpler() {
        assert_eq!(next_frame_output_on_decoder_error(FrameOutput::DmaBuf), FrameOutput::TenBit);
        assert_eq!(next_frame_output_on_decoder_error(FrameOutput::TenBit), FrameOutput::Nv12);
        // Nothing simpler is left: the decoder is reopened as it was.
        assert_eq!(next_frame_output_on_decoder_error(FrameOutput::Nv12), FrameOutput::Nv12);
    }

    #[test]
    fn rapid_device_changes_reopen_the_sound_once() {
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        let mut r = AudioRecovery::new(t0);
        // Playing normally: callbacks keep coming every 5 ms.
        for (i, at) in (0..2000).step_by(5).enumerate() {
            assert!(!r.should_reopen(ms(at), Some(i as u64)), "reopened at {at} ms while playing");
        }
        // Bluetooth headphones: removed and added again within 100 ms.
        r.device_changed(ms(2000));
        r.device_changed(ms(2040));
        r.device_changed(ms(2100));
        assert!(!r.should_reopen(ms(2200), Some(500)), "before the events settled");
        assert!(!r.should_reopen(ms(2349), Some(501)));
        assert!(r.should_reopen(ms(2350), Some(502)), "250 ms after the last event");
        r.opened(ms(2360), 0);
        // Reopening restarts SDL's sound, which announces every device again: no second reopen.
        r.device_changed(ms(2365));
        for (i, at) in (2370..4000).step_by(5).enumerate() {
            assert!(!r.should_reopen(ms(at), Some(i as u64 + 1)), "reopened again at {at} ms");
        }
        // A real change later on counts again.
        r.device_changed(ms(4000));
        assert!(r.should_reopen(ms(4250), Some(400)));
    }

    #[test]
    fn a_device_that_stops_asking_for_sound_is_reopened() {
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        let mut r = AudioRecovery::new(t0);
        r.opened(t0, 7);
        assert!(!r.should_reopen(ms(100), Some(8)));
        // No callback since 100 ms (sleep/wake, a sink that vanished without an event).
        assert!(!r.should_reopen(ms(1000), Some(8)));
        assert!(!r.should_reopen(ms(1599), Some(8)));
        assert!(r.should_reopen(ms(1600), Some(8)), "1.5 s without a callback");
        // A device that never asked at all after opening counts too.
        r.opened(ms(2000), 0);
        assert!(!r.should_reopen(ms(3499), Some(0)));
        assert!(r.should_reopen(ms(3500), Some(0)));
    }

    #[test]
    fn closed_sound_is_retried_every_one_and_a_half_seconds() {
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        let mut r = AudioRecovery::new(t0);
        assert!(!r.should_reopen(t0, None));
        assert!(!r.should_reopen(ms(1499), None));
        assert!(r.should_reopen(ms(1500), None));
        r.open_failed(ms(1500));
        assert!(!r.should_reopen(ms(2999), None));
        assert!(r.should_reopen(ms(3000), None));
        r.open_failed(ms(3000));
        // A device showing up shortens the wait to the debounce.
        r.device_changed(ms(4100));
        assert!(!r.should_reopen(ms(4349), None));
        assert!(r.should_reopen(ms(4350), None));
    }

    #[test]
    fn each_leave_hold_has_its_own_label_and_color() {
        let quit = leave_hold_label(UiExitReason::UserQuit);
        let launcher = leave_hold_label(UiExitReason::ReturnToLauncher);
        let reconnect = leave_hold_label(UiExitReason::ReconnectRequested);
        assert_eq!((quit.0, launcher.0, reconnect.0), ("KEEP HOLDING TO QUIT", "KEEP HOLDING FOR LAUNCHER", "KEEP HOLDING TO RECONNECT"));
        assert!(quit.1 != launcher.1 && launcher.1 != reconnect.1 && quit.1 != reconnect.1);
    }
}
