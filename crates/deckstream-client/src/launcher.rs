use crate::decoder;
use crate::hud::{draw_hud_pill, draw_text, draw_text_truncated, fit_pill_text, hud_pill_size, text_width};
use crate::net::{self, DecodedCover, SettingsEvent};
use crate::pointer::normalize_wheel_y;
use crate::ui::{SdlApp, read_merged_controllers};
use anyhow::Result;
use deckstream_proto::packet::{LauncherApp, LauncherAppList, SettingsAction, VideoCodec, buttons};
use sdl2::event::{Event, WindowEvent};
use sdl2::keyboard::Scancode;
use sdl2::mouse::{MouseButton, MouseWheelDirection};
use sdl2::pixels::{Color, PixelFormatEnum};
use sdl2::rect::Rect;
use sdl2::render::{BlendMode, Canvas, Texture, TextureCreator};
use sdl2::video::{Window, WindowContext};
use std::collections::HashMap;
use std::net::{SocketAddr, UdpSocket};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamProfile {
    pub width: u16,
    pub height: u16,
    pub fps: u16,
    pub codec: VideoCodec,
    pub max_bitrate_kbps: u32,
}

impl StreamProfile {
    pub fn short_label(&self) -> String {
        format!("{}P@{}HZ {}", self.height, self.fps, self.codec.name())
    }
}

pub enum LauncherOutcome {
    Launch {
        app_id: u32,
        app_name: String,
        profile: StreamProfile,
    },
    Refresh,
    Quit,
}

const QUALITY_PRESETS: &[(u16, u16, u16, &str)] = &[
    (1920, 1080, 90, "1080P@90HZ BEST QUALITY"),
    (1280, 800, 90, "800P@90HZ LIGHTER DECODE"),
    (1280, 800, 60, "800P@60HZ REMOTE/BATTERY"),
    (1920, 1080, 60, "1080P@60HZ SAVE BATTERY"),
];

fn format_last_played(ts: u64, now_unix: u64) -> String {
    if ts == 0 {
        return "INSTALLED".to_string();
    }
    if ts >= now_unix {
        return "JUST NOW".to_string();
    }
    let diff = now_unix - ts;
    if diff < 3600 {
        let mins = (diff / 60).max(1);
        format!("{mins}M AGO")
    } else if diff < 86400 {
        format!("{}H AGO", diff / 3600)
    } else if diff < 172_800 {
        "YESTERDAY".to_string()
    } else if diff < 86400 * 14 {
        format!("{}D AGO", diff / 86400)
    } else if diff < 86400 * 60 {
        format!("{}W AGO", diff / (86400 * 7))
    } else {
        format!("{}MO AGO", diff / (86400 * 30))
    }
}

fn card_accent_color(app_id: u32) -> Color {
    if app_id == 0 {
        return Color::RGB(56, 189, 248);
    }
    let palette = [
        Color::RGB(56, 189, 248),  // sky
        Color::RGB(129, 140, 248), // indigo
        Color::RGB(52, 211, 153),  // emerald
        Color::RGB(251, 146, 60),  // orange
        Color::RGB(244, 114, 182), // pink
        Color::RGB(167, 139, 250), // violet
        Color::RGB(45, 212, 191),  // teal
        Color::RGB(250, 204, 21),  // amber
    ];
    palette[(app_id as usize) % palette.len()]
}

fn app_monogram(name: &str) -> String {
    let words: Vec<&str> = name
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    if words.len() >= 2 {
        let mut s = String::new();
        for w in words.iter().take(2) {
            if let Some(ch) = w.chars().next() {
                s.push(ch.to_ascii_uppercase());
            }
        }
        return s;
    }
    name.chars()
        .filter(|c| c.is_alphanumeric())
        .take(2)
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

fn upload_cover_texture<'a>(
    creator: &'a TextureCreator<WindowContext>,
    cover: &DecodedCover,
) -> Option<Texture<'a>> {
    let mut tex = creator
        .create_texture_static(PixelFormatEnum::RGB24, cover.width, cover.height)
        .ok()?;
    let pitch = (cover.width as usize) * 3;
    tex.update(None, &cover.rgb, pitch).ok()?;
    Some(tex)
}

fn draw_desktop_art(canvas: &mut Canvas<Window>, rect: Rect) {
    // Rich dark-teal vertical poster background
    canvas.set_draw_color(Color::RGB(15, 29, 48));
    let _ = canvas.fill_rect(rect);
    canvas.set_draw_color(Color::RGB(20, 44, 72));
    let _ = canvas.fill_rect(Rect::new(rect.x, rect.y, rect.w as u32, (rect.h / 2) as u32));

    // Stylized widescreen monitor illustration centered in upper 62% of card
    let mon_w = ((rect.w as f32) * 0.68) as i32;
    let mon_h = ((mon_w as f32) * 0.62) as i32;
    let mon_x = rect.x + (rect.w - mon_w) / 2;
    let mon_y = rect.y + (rect.h * 22) / 100;

    // Outer bezel
    canvas.set_draw_color(Color::RGB(56, 189, 248));
    let _ = canvas.fill_rect(Rect::new(mon_x - 3, mon_y - 3, (mon_w + 6) as u32, (mon_h + 6) as u32));
    // Inner glowing screen
    canvas.set_draw_color(Color::RGB(12, 24, 42));
    let _ = canvas.fill_rect(Rect::new(mon_x, mon_y, mon_w as u32, mon_h as u32));
    // Subtle desktop wallpaper window accent bars inside the monitor
    canvas.set_draw_color(Color::RGBA(56, 189, 248, 90));
    let _ = canvas.fill_rect(Rect::new(
        mon_x + 10,
        mon_y + 12,
        (mon_w / 2) as u32,
        (mon_h / 2) as u32,
    ));
    canvas.set_draw_color(Color::RGBA(72, 232, 152, 110));
    let _ = canvas.fill_rect(Rect::new(
        mon_x + mon_w / 3,
        mon_y + mon_h / 3,
        (mon_w / 2) as u32,
        (mon_h / 2 - 4).max(8) as u32,
    ));
    // Monitor neck & base
    let neck_w = (mon_w / 6).max(12);
    let neck_h = (mon_h / 5).max(10);
    canvas.set_draw_color(Color::RGB(100, 130, 165));
    let _ = canvas.fill_rect(Rect::new(
        rect.x + (rect.w - neck_w) / 2,
        mon_y + mon_h + 3,
        neck_w as u32,
        neck_h as u32,
    ));
    let base_w = (mon_w * 46) / 100;
    let _ = canvas.fill_rect(Rect::new(
        rect.x + (rect.w - base_w) / 2,
        mon_y + mon_h + neck_h + 2,
        base_w as u32,
        5,
    ));
}

fn draw_placeholder_art(canvas: &mut Canvas<Window>, rect: Rect, app: &LauncherApp) {
    let acc = card_accent_color(app.app_id);
    canvas.set_draw_color(Color::RGB(
        (acc.r / 6).saturating_add(12),
        (acc.g / 6).saturating_add(16),
        (acc.b / 6).saturating_add(24),
    ));
    let _ = canvas.fill_rect(rect);

    // Subtle top accent band
    canvas.set_draw_color(Color::RGBA(acc.r, acc.g, acc.b, 55));
    let _ = canvas.fill_rect(Rect::new(rect.x, rect.y, rect.w as u32, (rect.h / 3) as u32));

    let mono = app_monogram(&app.name);
    let mw = text_width(&mono, 5);
    draw_text(
        canvas,
        rect.x + (rect.w - mw) / 2,
        rect.y + (rect.h * 28) / 100,
        5,
        &mono,
        Color::RGBA(acc.r, acc.g, acc.b, 220),
    );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GridLayout {
    cols: usize,
    card_w: i32,
    card_h: i32,
    gap_x: i32,
    gap_y: i32,
    origin_x: i32,
    origin_y: i32,
    viewport_top: i32,
    viewport_bottom: i32,
}

fn compute_grid_layout(win_w: u32, win_h: u32) -> GridLayout {
    let w = win_w as i32;
    let h = win_h as i32;
    let header_h = 66;
    let footer_h = 56;
    let pad_x = 34;
    let gap_x = 20;
    let gap_y = 22;

    let cols: usize = if w >= 1650 {
        6
    } else if w >= 1100 {
        5
    } else if w >= 820 {
        4
    } else {
        3
    };

    let avail_w = (w - pad_x * 2 - gap_x * (cols as i32 - 1)).max(300);
    let card_w = (avail_w / cols as i32).clamp(150, 250);
    let card_h = ((card_w as f32) * 1.46).round() as i32; // classic Steam 2:3 vertical poster card
    let total_row_w = cols as i32 * card_w + (cols as i32 - 1) * gap_x;
    let origin_x = ((w - total_row_w) / 2).max(16);

    GridLayout {
        cols,
        card_w,
        card_h,
        gap_x,
        gap_y,
        origin_x,
        origin_y: header_h + 18,
        viewport_top: header_h,
        viewport_bottom: h - footer_h,
    }
}

/// Rows a page jump (PageUp/PageDown, LT/RT) moves the selection.
const PAGE_ROWS: i32 = 2;
/// A trigger counts as pressed past this travel (0..=255).
const TRIGGER_PRESSED: u8 = 160;
/// A press in the viewport becomes a scroll drag, not a tap, once the pointer travels this far vertically.
const DRAG_THRESHOLD_PX: i32 = 12;
/// Width of the strip at the window's right edge that grabs the scrollbar.
const SCROLLBAR_HIT_W: i32 = 24;
const DOUBLE_CLICK: Duration = Duration::from_millis(550);
const LIBRARY_NOTICE_TOAST: Duration = Duration::from_millis(4500);
const FRAME_DIRTY: Duration = Duration::from_millis(12);
const FRAME_IDLE: Duration = Duration::from_millis(25);

const BRAND_TEXT: &str = "DECKSTREAM";
const BRAND_X: i32 = 40;
const REFRESH_LABEL: &str = "REFRESH";
const PILL_Y: i32 = 22;
/// Height of a scale-1 `draw_hud_pill`: 7 px glyphs plus 6 px padding above and below.
const PILL_H: i32 = 19;
const PILL_GAP: i32 = 8;
const HEADER_MARGIN_R: i32 = 24;
/// Space kept clear between the brand, the host badge and the header pills.
const HEADER_CLEARANCE: i32 = 12;
/// A host badge narrower than this would be a few unreadable letters, so it is hidden instead.
const HOST_BADGE_MIN_W: i32 = 40;
/// Header pills are only 19 px tall; their hit area reaches this far above and below so touch targets are ~29 px.
const PILL_HIT_SLOP_Y: i32 = 5;

const FOOTER_TITLE_X: i32 = 28;
const FOOTER_MARGIN_R: i32 = 28;
const FOOTER_CLEARANCE: i32 = 24;
/// The footer drops to shorter hints rather than squeeze the selected game's title below this width.
const FOOTER_TITLE_MIN_W: i32 = 240;
const FOOTER_HINTS: [&str; 4] = [
    "[A] LAUNCH  [Y] QUALITY  [RB] CODEC  [X] REFRESH  [VIEW] BROWSER  [MENU] MONITORS-OFF STREAMING  [B] QUIT",
    "[A] PLAY [Y] QUALITY [RB] CODEC [X] REFRESH [VIEW] BROWSER [MENU] MONITORS OFF [B] QUIT",
    "[A] PLAY [X] REFRESH [VIEW] WEB [MENU] M-OFF [B] QUIT",
    "[A] PLAY [X] REFRESH [B] QUIT",
];

/// Maps a mouse position from SDL's logical window coordinates to the canvas output pixels the launcher lays itself
/// out in. On a scaled (HiDPI) display the two differ and an unmapped click lands on the wrong card.
fn window_to_canvas(x: i32, y: i32, win_size: (u32, u32), out_size: (u32, u32)) -> (i32, i32) {
    let (ww, wh) = win_size;
    let (ow, oh) = out_size;
    if ww == 0 || wh == 0 || win_size == out_size {
        return (x, y);
    }
    let sx = f64::from(ow) / f64::from(ww);
    let sy = f64::from(oh) / f64::from(wh);
    // `as` from f64 saturates, so even absurd coordinates cannot wrap.
    ((f64::from(x) * sx).round() as i32, (f64::from(y) * sy).round() as i32)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeaderAction {
    Quality,
    Codec,
    Refresh,
    Host(HostSetting),
}

/// The host settings the launcher can switch: the PC's browser client, and monitors-off streaming (the host's
/// `virtual` setting: with the PC's monitors switched off it streams a virtual output, and the monitor again once
/// it is back).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostSetting {
    Browser,
    MonitorsOff,
}

impl HostSetting {
    fn action(self, on: bool) -> SettingsAction {
        match self {
            Self::Browser => SettingsAction::Web(on),
            Self::MonitorsOff => SettingsAction::Virtual(on),
        }
    }

    fn of(action: SettingsAction) -> Option<(Self, bool)> {
        match action {
            SettingsAction::Get => None,
            SettingsAction::Web(on) => Some((Self::Browser, on)),
            SettingsAction::Virtual(on) => Some((Self::MonitorsOff, on)),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Browser => "BROWSER CLIENT",
            Self::MonitorsOff => "MONITORS-OFF STREAMING",
        }
    }

    /// The header pill's text; `short` for narrow windows. `?` until the host has said (or for a host too old to).
    fn label(self, state: Option<bool>, short: bool) -> &'static str {
        match (self, short, state) {
            (Self::Browser, false, Some(true)) => "BROWSER: ON",
            (Self::Browser, false, Some(false)) => "BROWSER: OFF",
            (Self::Browser, false, None) => "BROWSER: ?",
            (Self::Browser, true, Some(true)) => "WEB: ON",
            (Self::Browser, true, Some(false)) => "WEB: OFF",
            (Self::Browser, true, None) => "WEB: ?",
            (Self::MonitorsOff, false, Some(true)) => "MONITORS OFF: ON",
            (Self::MonitorsOff, false, Some(false)) => "MONITORS OFF: OFF",
            (Self::MonitorsOff, false, None) => "MONITORS OFF: ?",
            (Self::MonitorsOff, true, Some(true)) => "M-OFF: ON",
            (Self::MonitorsOff, true, Some(false)) => "M-OFF: OFF",
            (Self::MonitorsOff, true, None) => "M-OFF: ?",
        }
    }
}

/// What the launcher knows of the host's settings: `None` until a reply says.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct HostSettings {
    web: Option<bool>,
    virtual_display: Option<bool>,
    /// A change sent and not yet answered; further presses wait for it.
    pending: Option<HostSetting>,
}

/// A notice for the launcher's toast: text, and whether it is a warning.
type Notice = (String, bool);

impl HostSettings {
    fn get(&self, setting: HostSetting) -> Option<bool> {
        match setting {
            HostSetting::Browser => self.web,
            HostSetting::MonitorsOff => self.virtual_display,
        }
    }

    /// The request a press on `setting` makes, and what to say about it: the opposite of what the host has, a read
    /// while that is unknown, nothing while a change is under way.
    fn press(&mut self, setting: HostSetting) -> (Option<SettingsAction>, Notice) {
        if self.pending.is_some() {
            return (None, ("STILL WAITING FOR THE PC".into(), false));
        }
        let Some(on) = self.get(setting) else {
            return (Some(SettingsAction::Get), ("ASKING THE PC FOR ITS SETTINGS...".into(), false));
        };
        self.pending = Some(setting);
        let verb = if on { "OFF" } else { "ON" };
        (Some(setting.action(!on)), (format!("TURNING {} {verb}...", setting.name()), false))
    }

    /// Takes in what the settings link reports; returns a notice for the toast, if the event deserves one.
    fn apply(&mut self, event: &SettingsEvent) -> Option<Notice> {
        let on_off = |on: bool| if on { "ON" } else { "OFF" };
        match event {
            SettingsEvent::State { web, virtual_display } => {
                self.web = Some(*web);
                self.virtual_display = Some(*virtual_display);
                None
            }
            SettingsEvent::Applied(action) => {
                self.pending = None;
                let (setting, on) = HostSetting::of(*action)?;
                Some((format!("{} {}", setting.name(), on_off(on)), false))
            }
            SettingsEvent::Failed(action, reason) => {
                self.pending = None;
                let (setting, _) = HostSetting::of(*action)?;
                let reason = if reason.trim().is_empty() { "NO REASON GIVEN" } else { reason.trim() };
                Some((format!("{} NOT CHANGED: {}", setting.name(), reason.to_uppercase()), true))
            }
            SettingsEvent::NoAnswer(action) => {
                self.pending = None;
                let (setting, _) = HostSetting::of(*action)?;
                Some((format!("{} NOT CHANGED: NO ANSWER (OLDER DECKSTREAM ON THE PC?)", setting.name()), true))
            }
        }
    }
}

/// A press of one button with none of `others` held at any time during it, reported on release. The quit chord
/// (LB + RB + Menu + View) can be pressed in any order, and a plain press of View or Menu on its way would otherwise
/// switch a host setting.
#[derive(Debug, Default, Clone, Copy)]
struct CleanTap {
    down: bool,
    spoiled: bool,
}

impl CleanTap {
    fn update(&mut self, held: u32, button: u32, others: u32) -> bool {
        let mixed = held & others != 0;
        if held & button != 0 {
            self.spoiled = if self.down { self.spoiled || mixed } else { mixed };
            self.down = true;
            return false;
        }
        let tapped = self.down && !self.spoiled;
        *self = Self::default();
        tapped
    }
}

/// Where the header and footer chrome goes, chosen so no two pieces of text overlap at any window width.
#[derive(Debug, Clone, Copy, PartialEq)]
struct ChromeLayout {
    brand_scale: i32,
    brand_right: i32,
    host_badge_x: i32,
    /// `0` when there is no room for the badge.
    host_badge_max_w: i32,
    /// `None` when the window is too narrow for the connection pill.
    conn_rect: Option<Rect>,
    refresh_rect: Rect,
    codec_rect: Rect,
    quality_rect: Rect,
    monitors_rect: Rect,
    browser_rect: Rect,
    monitors_label: &'static str,
    browser_label: &'static str,
    hints_text: &'static str,
    hints_x: i32,
    footer_title_max_w: i32,
    footer_h: u32,
}

/// One candidate header arrangement of `compute_chrome_layout`.
struct HeaderPlan {
    brand_scale: i32,
    brand_right: i32,
    conn_rect: Option<Rect>,
    refresh_rect: Rect,
    codec_rect: Rect,
    quality_rect: Rect,
    monitors_rect: Rect,
    browser_rect: Rect,
    monitors_label: &'static str,
    browser_label: &'static str,
}

/// Width of a scale-1 `draw_hud_pill`, from the same geometry `hud::draw_hud_pill` draws with.
fn pill_width(text: &str) -> i32 {
    crate::hud::hud_pill_size(text, 1).0
}

fn pill_rect(x: i32, width: i32) -> Rect {
    Rect::new(x, PILL_Y, width.max(1) as u32, PILL_H as u32)
}

/// `host` is what the launcher knows of the host's browser client and monitors-off streaming (`None`: not yet).
fn compute_chrome_layout(
    win_w: u32,
    win_h: u32,
    layout: &GridLayout,
    quality_label: &str,
    codec_label: &str,
    conn_label: &str,
    host: HostSettings,
) -> ChromeLayout {
    let w = i32::try_from(win_w).unwrap_or(i32::MAX);
    let h = i32::try_from(win_h).unwrap_or(i32::MAX);
    let conn_w = pill_width(conn_label);
    let refresh_w = pill_width(REFRESH_LABEL);
    let codec_w = pill_width(codec_label);
    let quality_w = pill_width(quality_label);

    // Pills are packed from the right edge: connection, refresh, codec, quality, then the host's settings. Wide
    // windows get the large brand and every pill; narrower ones shrink the brand, then drop the connection pill (the
    // only one that is not a control), then shorten the host settings' labels before anything could overlap.
    let tiers = [(3, true, false), (2, true, false), (2, false, false), (2, false, true)];
    let mut header = None;
    for (brand_scale, show_conn, short) in tiers {
        let browser_label = HostSetting::Browser.label(host.web, short);
        let monitors_label = HostSetting::MonitorsOff.label(host.virtual_display, short);
        let mut right = w.saturating_sub(HEADER_MARGIN_R);
        let conn_rect = show_conn.then(|| {
            let x = right.saturating_sub(conn_w);
            right = x.saturating_sub(PILL_GAP);
            pill_rect(x, conn_w)
        });
        let mut next = |width: i32| {
            let x = right.saturating_sub(width);
            right = x.saturating_sub(PILL_GAP);
            pill_rect(x, width)
        };
        let refresh_rect = next(refresh_w);
        let codec_rect = next(codec_w);
        let quality_rect = next(quality_w);
        let monitors_rect = next(pill_width(monitors_label));
        let browser_rect = next(pill_width(browser_label));
        let brand_right = BRAND_X + text_width(BRAND_TEXT, brand_scale);
        let fits = browser_rect.x().saturating_sub(HEADER_CLEARANCE) >= brand_right;
        header = Some(HeaderPlan {
            brand_scale,
            brand_right,
            conn_rect,
            refresh_rect,
            codec_rect,
            quality_rect,
            monitors_rect,
            browser_rect,
            monitors_label,
            browser_label,
        });
        if fits {
            break;
        }
    }
    let HeaderPlan {
        brand_scale,
        brand_right,
        conn_rect,
        refresh_rect,
        codec_rect,
        quality_rect,
        monitors_rect,
        browser_rect,
        monitors_label,
        browser_label,
    } = header.unwrap_or(HeaderPlan {
        brand_scale: 2,
        brand_right: BRAND_X,
        conn_rect: None,
        refresh_rect: pill_rect(w, 1),
        codec_rect: pill_rect(w, 1),
        quality_rect: pill_rect(w, 1),
        monitors_rect: pill_rect(w, 1),
        browser_rect: pill_rect(w, 1),
        monitors_label: "",
        browser_label: "",
    });

    let host_badge_x = brand_right + 16;
    let badge_room = browser_rect
        .x()
        .saturating_sub(HEADER_CLEARANCE)
        .saturating_sub(host_badge_x);
    let host_badge_max_w = if badge_room < HOST_BADGE_MIN_W { 0 } else { badge_room };

    // Footer: the longest hint line that still leaves the selected title a readable width.
    let mut footer = None;
    for hints in FOOTER_HINTS {
        let hints_x = w
            .saturating_sub(text_width(hints, 1))
            .saturating_sub(FOOTER_MARGIN_R);
        let title_max_w = hints_x
            .saturating_sub(FOOTER_CLEARANCE)
            .saturating_sub(FOOTER_TITLE_X);
        footer = Some((hints, hints_x, title_max_w));
        if title_max_w >= FOOTER_TITLE_MIN_W {
            break;
        }
    }
    let (hints_text, hints_x, title_max_w) = footer.unwrap_or(("", w, 0));

    ChromeLayout {
        brand_scale,
        brand_right,
        host_badge_x,
        host_badge_max_w,
        conn_rect,
        refresh_rect,
        codec_rect,
        quality_rect,
        monitors_rect,
        browser_rect,
        monitors_label,
        browser_label,
        hints_text,
        hints_x,
        footer_title_max_w: title_max_w.max(0),
        footer_h: h.saturating_sub(layout.viewport_bottom).max(40) as u32,
    }
}

/// The header control under `(x, y)`. The codec pill is only a control when there is another codec to switch to.
fn header_action_at(chrome: &ChromeLayout, x: i32, y: i32, codec_clickable: bool) -> Option<HeaderAction> {
    let hit = |r: Rect| {
        Rect::new(
            r.x(),
            r.y() - PILL_HIT_SLOP_Y,
            r.width(),
            r.height() + (PILL_HIT_SLOP_Y * 2) as u32,
        )
        .contains_point((x, y))
    };
    if hit(chrome.quality_rect) {
        Some(HeaderAction::Quality)
    } else if codec_clickable && hit(chrome.codec_rect) {
        Some(HeaderAction::Codec)
    } else if hit(chrome.refresh_rect) {
        Some(HeaderAction::Refresh)
    } else if hit(chrome.browser_rect) {
        Some(HeaderAction::Host(HostSetting::Browser))
    } else if hit(chrome.monitors_rect) {
        Some(HeaderAction::Host(HostSetting::MonitorsOff))
    } else {
        None
    }
}

/// The card under `(x, y)` (canvas pixels) at the given scroll offset, if any.
fn card_at(x: i32, y: i32, layout: &GridLayout, scroll_y: f32, total_apps: usize) -> Option<usize> {
    if y < layout.viewport_top || y > layout.viewport_bottom {
        return None;
    }
    let pitch_x = layout.card_w + layout.gap_x;
    let pitch_y = layout.card_h + layout.gap_y;
    let rel_x = x.checked_sub(layout.origin_x)?;
    let rel_y = y
        .checked_add(scroll_y.round() as i32)?
        .checked_sub(layout.origin_y)?;
    if rel_x < 0 || rel_y < 0 {
        return None;
    }
    if rel_x.checked_rem(pitch_x)? > layout.card_w || rel_y.checked_rem(pitch_y)? > layout.card_h {
        return None;
    }
    let col = usize::try_from(rel_x.checked_div(pitch_x)?).ok()?;
    let row = usize::try_from(rel_y.checked_div(pitch_y)?).ok()?;
    if col >= layout.cols {
        return None;
    }
    let idx = row.checked_mul(layout.cols)?.checked_add(col)?;
    (idx < total_apps).then_some(idx)
}

fn max_scroll_for(total_apps: usize, layout: &GridLayout) -> f32 {
    let total_rows = total_apps.div_ceil(layout.cols.max(1)).max(1) as i32;
    let content_h = layout.origin_y + total_rows * (layout.card_h + layout.gap_y) + 16;
    (content_h - layout.viewport_bottom).max(0) as f32
}

/// The scroll offset that brings card `selected` fully into view, moving as little as possible from `current_scroll`.
fn scroll_to_show(selected: usize, layout: &GridLayout, current_scroll: f32, max_scroll: f32) -> f32 {
    let row = i32::try_from(selected / layout.cols.max(1)).unwrap_or(i32::MAX);
    let sel_top = layout
        .origin_y
        .saturating_add(row.saturating_mul(layout.card_h + layout.gap_y));
    let sel_bot = sel_top.saturating_add(layout.card_h);
    let visible_top = layout.viewport_top + 12;
    let visible_bot = layout.viewport_bottom - 16;
    let scroll = if (sel_top as f32 - current_scroll) < visible_top as f32 {
        // The first row goes all the way back to the top, padding included.
        if row == 0 { 0.0 } else { (sel_top - visible_top) as f32 }
    } else if (sel_bot as f32 - current_scroll) > visible_bot as f32 {
        (sel_bot - visible_bot) as f32
    } else {
        current_scroll
    };
    scroll.clamp(0.0, max_scroll.max(0.0))
}

/// The scrollbar track's top and height.
fn scrollbar_track(layout: &GridLayout) -> (i32, i32) {
    (
        layout.viewport_top + 12,
        (layout.viewport_bottom - layout.viewport_top - 24).max(40),
    )
}

fn scrollbar_thumb_h(layout: &GridLayout, max_scroll: f32) -> i32 {
    let (_, track_h) = scrollbar_track(layout);
    let track = track_h as f32;
    (track * (track / (track + max_scroll.max(0.0)))).clamp(28.0, track) as i32
}

/// The scroll offset that centres the scrollbar thumb on pointer row `y`, for clicking and dragging the scrollbar.
fn scrollbar_scroll_for_y(y: i32, layout: &GridLayout, thumb_h: i32, max_scroll: f32) -> f32 {
    if max_scroll <= 0.0 {
        return 0.0;
    }
    let (track_top, track_h) = scrollbar_track(layout);
    let travel = (track_h - thumb_h).max(1);
    let pos = y.saturating_sub(track_top).saturating_sub(thumb_h / 2);
    ((pos as f32 / travel as f32).clamp(0.0, 1.0)) * max_scroll
}

/// What a held left button (or finger) is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DragState {
    None,
    Scrollbar,
    /// Pressed in the card grid: a tap until it travels `DRAG_THRESHOLD_PX`, then a 1:1 scroll drag.
    Viewport {
        start_y: i32,
        last_y: i32,
        dragging: bool,
        pressed_card: Option<usize>,
    },
}

/// A toast for the host settings: warnings in amber and up longer.
fn settings_toast(text: String, warning: bool) -> (String, Instant, Duration, Color) {
    if warning {
        (text, Instant::now(), LIBRARY_NOTICE_TOAST, Color::RGB(251, 191, 36))
    } else {
        (text, Instant::now(), Duration::from_secs(2), Color::RGB(56, 189, 248))
    }
}

fn setting_accent(state: Option<bool>) -> Color {
    match state {
        Some(true) => Color::RGB(72, 232, 152),
        Some(false) => Color::RGB(148, 163, 184),
        None => Color::RGB(251, 191, 36),
    }
}

fn quality_label(profile: &StreamProfile) -> String {
    format!("{}P@{}HZ", profile.height, profile.fps)
}

/// Interactive Moonlight-style Steam Deck Game Launcher (Desktop + installed Steam games sorted by Last Played).
/// `library_notice`, when given, is shown as an amber notice on entry (e.g. the Steam library could not be loaded).
#[allow(clippy::too_many_arguments)]
pub fn run_launcher(
    app: &mut SdlApp,
    _socket: &UdpSocket,
    peer: SocketAddr,
    probe_rtt: Duration,
    psk: &str,
    catalog: &LauncherAppList,
    mut profile: StreamProfile,
    initial_selected_app_id: Option<u32>,
    library_notice: Option<&str>,
) -> Result<LauncherOutcome> {
    let path_label = net::classify_path(peer);
    let rtt_ms = probe_rtt.as_secs_f32() * 1000.0;
    let conn_text = format!("{} {:.1}MS", path_label, rtt_ms);
    let conn_accent = if rtt_ms < 8.0 {
        Color::RGB(72, 232, 152)
    } else if rtt_ms < 30.0 {
        Color::RGB(56, 189, 248)
    } else {
        Color::RGB(251, 191, 36)
    };

    // Start background cover-art loader (disk cache hits appear instantly; misses stream over UDP!)
    let cover_stop = Arc::new(AtomicBool::new(false));
    let cover_ids: Vec<u32> = catalog
        .apps
        .iter()
        .filter(|a| a.app_id != 0 && a.has_cover)
        .map(|a| a.app_id)
        .collect();
    let cover_rx = net::spawn_cover_fetcher(peer, psk.to_string(), cover_ids, Arc::clone(&cover_stop));
    // The host's settings, read at once on a thread of their own; `?` until the host answers (an older one never does).
    let settings_link = net::spawn_settings_link(peer, psk.to_string());
    let mut host = HostSettings::default();

    let texture_creator = app.canvas.texture_creator();
    let mut cover_textures: HashMap<u32, Texture<'_>> = HashMap::new();

    let total_apps = catalog.apps.len();
    let mut selected: usize = initial_selected_app_id
        .and_then(|aid| catalog.apps.iter().position(|a| a.app_id == aid))
        .unwrap_or(0);

    // Scroll the initially selected game card into view (e.g., when returning from a game further down the grid).
    let mut last_size = app.canvas.output_size().unwrap_or((1280, 800));
    let mut last_layout = compute_grid_layout(last_size.0, last_size.1);
    let init_scroll = if total_apps > 0 {
        scroll_to_show(selected, &last_layout, 0.0, max_scroll_for(total_apps, &last_layout))
    } else {
        0.0
    };
    let mut scroll_y: f32 = init_scroll;
    let mut target_scroll_y: f32 = init_scroll;

    let mut preset_idx = QUALITY_PRESETS
        .iter()
        .position(|&(w, h, f, _)| w == profile.width && h == profile.height && f == profile.fps)
        .unwrap_or(0);
    let mut quality_text = quality_label(&profile);

    // Build list of hardware-supported codecs on this device so LB/RB only cycles working codecs!
    let mut supported_codecs: Vec<VideoCodec> = Vec::new();
    for c in [VideoCodec::Hevc10, VideoCodec::Hevc, VideoCodec::Av1, VideoCodec::H264] {
        let picked = decoder::pick_supported_codec(c);
        if picked == c && !supported_codecs.contains(&c) {
            supported_codecs.push(c);
        }
    }
    if supported_codecs.is_empty() {
        supported_codecs.push(profile.codec);
    }
    let codec_clickable = supported_codecs.len() > 1;

    let toast_color = Color::RGB(56, 189, 248);
    let mut toast: Option<(String, Instant, Duration, Color)> = library_notice.map(|msg| {
        (
            msg.to_string(),
            Instant::now(),
            LIBRARY_NOTICE_TOAST,
            Color::RGB(251, 191, 36),
        )
    });
    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    // Wait for any held face buttons (e.g. LB+RB+A from returning from stream!) to release first
    let held_mask = buttons::A
        | buttons::B
        | buttons::X
        | buttons::Y
        | buttons::LB
        | buttons::RB
        | buttons::START
        | buttons::BACK;
    let mut wait_release =
        read_merged_controllers(&app.controllers).is_some_and(|g| (g.buttons & held_mask) != 0);

    // Smooth gamepad navigation repeat state
    let mut held_dir: Option<(i32, i32)> = None;
    let mut dir_pressed_at = Instant::now();
    let mut dir_last_step = Instant::now();
    let mut a_armed = !wait_release;
    let mut b_armed = !wait_release;
    let mut x_armed = !wait_release;
    let mut y_armed = !wait_release;
    let mut codec_armed = !wait_release;
    let mut view_tap = CleanTap::default();
    let mut menu_tap = CleanTap::default();
    let mut last_click: Option<(usize, Instant)> = None;
    let mut last_gp_buttons: u32 = 0;

    // Pointer state, all in canvas pixels.
    let mut drag = DragState::None;
    let mut last_pointer: Option<(i32, i32)> = None;
    let mut hovered_card: Option<usize> = None;
    let mut hovered_action: Option<HeaderAction> = None;
    let mut scrollbar_hot = false;

    let mut needs_redraw = true;

    let outcome = loop {
        // Upload any newly decoded cover art textures (non-blocking, up to 3 per frame for silky 60+ fps!)
        for _ in 0..3 {
            match cover_rx.try_recv() {
                Ok(cov) => {
                    if let Some(tex) = upload_cover_texture(&texture_creator, &cov) {
                        cover_textures.insert(cov.app_id, tex);
                        needs_redraw = true;
                    }
                }
                Err(_) => break,
            }
        }
        while let Ok(event) = settings_link.events.try_recv() {
            needs_redraw = true;
            if let Some((text, warning)) = host.apply(&event) {
                toast = Some(settings_toast(text, warning));
            }
        }

        let (win_w, win_h) = app.canvas.output_size().unwrap_or((1280, 800));
        let logical_size = app.canvas.window().size();
        let layout = compute_grid_layout(win_w, win_h);
        let max_scroll = max_scroll_for(total_apps, &layout);
        let thumb_h = scrollbar_thumb_h(&layout, max_scroll);
        let mut chrome = compute_chrome_layout(
            win_w,
            win_h,
            &layout,
            &quality_text,
            profile.codec.name(),
            &conn_text,
            host,
        );

        // After a resize the grid reflows: keep the selected card in view.
        if (win_w, win_h) != last_size {
            needs_redraw = true;
            if layout != last_layout && total_apps > 0 {
                target_scroll_y = scroll_to_show(selected, &layout, target_scroll_y.min(max_scroll), max_scroll);
                scroll_y = target_scroll_y;
            }
            last_size = (win_w, win_h);
            last_layout = layout;
        }

        let prev_selected = selected;
        let prev_profile = profile;
        let mut move_delta: Option<(i32, i32)> = None;
        let mut jump_to: Option<usize> = None;
        let mut tapped_card: Option<usize> = None;
        let mut trigger_launch = false;
        let mut trigger_refresh = false;
        let mut trigger_cycle_quality = false;
        let mut trigger_cycle_codec = false;
        let mut trigger_quit = false;
        let mut trigger_host: Option<HostSetting> = None;
        let in_viewport = |y: i32| (layout.viewport_top..=layout.viewport_bottom).contains(&y);
        let on_scrollbar = |x: i32, y: i32| {
            max_scroll > 1.0 && in_viewport(y) && x >= (win_w as i32).saturating_sub(SCROLLBAR_HIT_W)
        };

        let events: Vec<Event> = app.event_pump.poll_iter().collect();
        for ev in events {
            match ev {
                Event::Quit { .. } => {
                    trigger_quit = true;
                }
                Event::ControllerDeviceAdded { .. } | Event::ControllerDeviceRemoved { .. } => {
                    app.handle_controller_hotplug(&ev);
                }
                Event::Window { win_event, .. } => match win_event {
                    WindowEvent::FocusLost => {
                        drag = DragState::None;
                        last_pointer = None;
                        needs_redraw = true;
                    }
                    WindowEvent::Leave if drag == DragState::None => {
                        last_pointer = None;
                        needs_redraw = true;
                    }
                    WindowEvent::Resized(..) | WindowEvent::SizeChanged(..) | WindowEvent::Exposed => {
                        needs_redraw = true;
                    }
                    _ => {}
                },
                Event::KeyDown {
                    scancode: Some(sc),
                    keymod,
                    repeat,
                    ..
                } => match sc {
                    // Navigation may auto-repeat while held; actions fire once per press.
                    Scancode::Left | Scancode::A => move_delta = Some((-1, 0)),
                    Scancode::Right | Scancode::D => move_delta = Some((1, 0)),
                    Scancode::Up | Scancode::W => move_delta = Some((0, -1)),
                    Scancode::Down | Scancode::S => move_delta = Some((0, 1)),
                    Scancode::PageUp => move_delta = Some((0, -PAGE_ROWS)),
                    Scancode::PageDown => move_delta = Some((0, PAGE_ROWS)),
                    _ if repeat => {}
                    Scancode::Home => jump_to = Some(0),
                    Scancode::End => jump_to = Some(total_apps.saturating_sub(1)),
                    Scancode::Return | Scancode::KpEnter | Scancode::Space => {
                        trigger_launch = true;
                    }
                    Scancode::R | Scancode::F5 => {
                        trigger_refresh = true;
                    }
                    Scancode::Tab | Scancode::Y => {
                        trigger_cycle_quality = true;
                    }
                    Scancode::C => {
                        trigger_cycle_codec = true;
                    }
                    Scancode::B => trigger_host = Some(HostSetting::Browser),
                    Scancode::V => trigger_host = Some(HostSetting::MonitorsOff),
                    Scancode::Escape => {
                        trigger_quit = true;
                    }
                    Scancode::Q
                        if keymod.intersects(
                            sdl2::keyboard::Mod::LCTRLMOD | sdl2::keyboard::Mod::RCTRLMOD,
                        ) && keymod.intersects(
                            sdl2::keyboard::Mod::LSHIFTMOD | sdl2::keyboard::Mod::RSHIFTMOD,
                        ) =>
                    {
                        trigger_quit = true;
                    }
                    _ => {}
                },
                Event::MouseWheel { y, direction, .. } => {
                    let wheel_y = normalize_wheel_y(y, direction == MouseWheelDirection::Flipped);
                    target_scroll_y = (target_scroll_y - f32::from(wheel_y) * 90.0).clamp(0.0, max_scroll);
                    needs_redraw = true;
                }
                Event::MouseMotion { x, y, .. } => {
                    let (x, y) = window_to_canvas(x, y, logical_size, (win_w, win_h));
                    last_pointer = Some((x, y));
                    match &mut drag {
                        DragState::Scrollbar => {
                            target_scroll_y = scrollbar_scroll_for_y(y, &layout, thumb_h, max_scroll);
                            scroll_y = target_scroll_y;
                            needs_redraw = true;
                        }
                        DragState::Viewport {
                            start_y,
                            last_y,
                            dragging,
                            ..
                        } => {
                            if !*dragging && y.saturating_sub(*start_y).saturating_abs() >= DRAG_THRESHOLD_PX {
                                *dragging = true;
                            }
                            if *dragging {
                                // Content follows the finger 1:1 from where it was pressed.
                                target_scroll_y = (target_scroll_y - y.saturating_sub(*last_y) as f32)
                                    .clamp(0.0, max_scroll);
                                scroll_y = target_scroll_y;
                                *last_y = y;
                                needs_redraw = true;
                            }
                        }
                        DragState::None => {}
                    }
                }
                Event::MouseButtonDown {
                    mouse_btn: MouseButton::Left,
                    x,
                    y,
                    ..
                } => {
                    let (x, y) = window_to_canvas(x, y, logical_size, (win_w, win_h));
                    last_pointer = Some((x, y));
                    needs_redraw = true;
                    if y < layout.viewport_top {
                        match header_action_at(&chrome, x, y, codec_clickable) {
                            Some(HeaderAction::Quality) => trigger_cycle_quality = true,
                            Some(HeaderAction::Codec) => trigger_cycle_codec = true,
                            Some(HeaderAction::Refresh) => trigger_refresh = true,
                            Some(HeaderAction::Host(setting)) => trigger_host = Some(setting),
                            None => {}
                        }
                    } else if on_scrollbar(x, y) {
                        drag = DragState::Scrollbar;
                        target_scroll_y = scrollbar_scroll_for_y(y, &layout, thumb_h, max_scroll);
                        scroll_y = target_scroll_y;
                    } else if in_viewport(y) {
                        // Launching waits for the release, so a finger that drags to scroll never starts a game.
                        drag = DragState::Viewport {
                            start_y: y,
                            last_y: y,
                            dragging: false,
                            pressed_card: card_at(x, y, &layout, scroll_y, total_apps),
                        };
                    }
                }
                Event::MouseButtonUp {
                    mouse_btn: MouseButton::Left,
                    x,
                    y,
                    ..
                } => {
                    let (x, y) = window_to_canvas(x, y, logical_size, (win_w, win_h));
                    if let DragState::Viewport {
                        dragging: false,
                        pressed_card: Some(idx),
                        ..
                    } = drag
                        && card_at(x, y, &layout, scroll_y, total_apps) == Some(idx)
                    {
                        tapped_card = Some(idx);
                    }
                    drag = DragState::None;
                    needs_redraw = true;
                }
                _ => {}
            }
        }

        if let Some(idx) = tapped_card {
            // Tap a card to select it; tap the selected card (or double-click) to launch it.
            let is_double = last_click.is_some_and(|(li, lt)| li == idx && lt.elapsed() < DOUBLE_CLICK);
            if selected == idx || is_double {
                selected = idx;
                trigger_launch = true;
            } else {
                selected = idx;
                last_click = Some((idx, Instant::now()));
                target_scroll_y = scroll_to_show(selected, &layout, target_scroll_y, max_scroll);
            }
        }

        // Poll merged Steam Deck controllers
        if let Some(gp) = read_merged_controllers(&app.controllers) {
            if gp.buttons != last_gp_buttons {
                last_gp_buttons = gp.buttons;
                needs_redraw = true;
            }
            let lb_rb = buttons::LB | buttons::RB;
            if (gp.buttons & (lb_rb | buttons::START | buttons::BACK))
                == (lb_rb | buttons::START | buttons::BACK)
            {
                trigger_quit = true;
            }

            // View = browser client, Menu = monitors-off streaming: on release, and only pressed on their own. Followed
            // every frame, so a press that began while waiting for buttons to be let go is never taken for a tap.
            let chord = buttons::LB | buttons::RB | buttons::START | buttons::BACK;
            let view_tapped = view_tap.update(gp.buttons, buttons::BACK, chord & !buttons::BACK);
            let menu_tapped = menu_tap.update(gp.buttons, buttons::START, chord & !buttons::START);

            if wait_release {
                if (gp.buttons & held_mask) == 0 {
                    wait_release = false;
                    a_armed = true;
                    b_armed = true;
                    x_armed = true;
                    y_armed = true;
                    codec_armed = true;
                }
            } else {
                // D-Pad + Left Stick directional input
                const DEADZONE: i16 = 14_000;
                let dx = if (gp.buttons & buttons::DPAD_RIGHT) != 0 || gp.lx > DEADZONE {
                    1
                } else if (gp.buttons & buttons::DPAD_LEFT) != 0 || gp.lx < -DEADZONE {
                    -1
                } else {
                    0
                };
                let dy = if (gp.buttons & buttons::DPAD_DOWN) != 0 || gp.ly > DEADZONE {
                    1
                } else if (gp.buttons & buttons::DPAD_UP) != 0 || gp.ly < -DEADZONE {
                    -1
                } else {
                    0
                };

                // LT / RT page through the grid, with the same hold-to-repeat cadence as the D-Pad.
                let lt = gp.lt > TRIGGER_PRESSED;
                let rt = gp.rt > TRIGGER_PRESSED;
                let page_dir = match (lt, rt) {
                    (true, false) => Some((0, -PAGE_ROWS)),
                    (false, true) => Some((0, PAGE_ROWS)),
                    _ => None,
                };

                let cur_dir = if page_dir.is_some() {
                    page_dir
                } else if dx != 0 || dy != 0 {
                    // Prioritize dominant axis on stick
                    if dx != 0 && dy != 0 {
                        if gp.lx.saturating_abs() >= gp.ly.saturating_abs() {
                            Some((dx, 0))
                        } else {
                            Some((0, dy))
                        }
                    } else {
                        Some((dx, dy))
                    }
                } else {
                    None
                };

                let now = Instant::now();
                match (cur_dir, held_dir) {
                    (Some(d), Some(old)) if old == d => {
                        if now.saturating_duration_since(dir_pressed_at)
                            >= Duration::from_millis(260)
                            && now.saturating_duration_since(dir_last_step)
                                >= Duration::from_millis(95)
                        {
                            move_delta = Some(d);
                            dir_last_step = now;
                        }
                    }
                    (Some(d), _) => {
                        move_delta = Some(d);
                        held_dir = Some(d);
                        dir_pressed_at = now;
                        dir_last_step = now;
                    }
                    (None, _) => {
                        held_dir = None;
                    }
                }

                // A = Launch
                if (gp.buttons & buttons::A) != 0 {
                    if a_armed {
                        a_armed = false;
                        trigger_launch = true;
                    }
                } else {
                    a_armed = true;
                }

                // B = Quit
                if (gp.buttons & buttons::B) != 0 {
                    if b_armed {
                        b_armed = false;
                        trigger_quit = true;
                    }
                } else {
                    b_armed = true;
                }

                // X = Refresh Steam library
                if (gp.buttons & buttons::X) != 0 {
                    if x_armed {
                        x_armed = false;
                        trigger_refresh = true;
                    }
                } else {
                    x_armed = true;
                }

                // Y = Cycle resolution / FPS preset
                if (gp.buttons & buttons::Y) != 0 {
                    if y_armed {
                        y_armed = false;
                        trigger_cycle_quality = true;
                    }
                } else {
                    y_armed = true;
                }

                // LB / RB (alone) = Cycle hardware video codec (HEVC10 / HEVC / AV1 / H264)
                let lb_only = (gp.buttons & buttons::LB) != 0 && (gp.buttons & buttons::RB) == 0;
                let rb_only = (gp.buttons & buttons::RB) != 0 && (gp.buttons & buttons::LB) == 0;
                if lb_only || rb_only {
                    if codec_armed {
                        codec_armed = false;
                        trigger_cycle_codec = true;
                    }
                } else {
                    codec_armed = true;
                }

                if view_tapped {
                    trigger_host = Some(HostSetting::Browser);
                }
                if menu_tapped {
                    trigger_host = Some(HostSetting::MonitorsOff);
                }
            }
        }

        if trigger_quit {
            break LauncherOutcome::Quit;
        }
        if trigger_refresh {
            break LauncherOutcome::Refresh;
        }
        if let Some(setting) = trigger_host {
            let (request, (text, warning)) = host.press(setting);
            if let Some(action) = request {
                settings_link.request(action);
            }
            toast = Some(settings_toast(text, warning));
        }
        if trigger_cycle_codec && codec_clickable {
            let cur_i = supported_codecs
                .iter()
                .position(|&c| c == profile.codec)
                .unwrap_or(0);
            if let Some(&next) = supported_codecs.get((cur_i + 1) % supported_codecs.len()) {
                profile.codec = next;
            }
            let desc = match profile.codec {
                VideoCodec::Hevc10 => "HEVC10 (10-BIT OLED ZERO-BANDING)",
                VideoCodec::Hevc => "HEVC (8-BIT ULTRA LOW-LAG)",
                VideoCodec::Av1 => "AV1 (NEXT-GEN COMPRESSION)",
                VideoCodec::H264 => "H264 (LEGACY COMPAT)",
            };
            toast = Some((
                format!("CODEC: {desc}"),
                Instant::now(),
                Duration::from_secs(2),
                toast_color,
            ));
        }
        if trigger_cycle_quality {
            preset_idx = (preset_idx + 1) % QUALITY_PRESETS.len();
            if let Some(&(pw, ph, pfps, plabel)) = QUALITY_PRESETS.get(preset_idx) {
                profile.width = pw;
                profile.height = ph;
                profile.fps = pfps;
                quality_text = quality_label(&profile);
                toast = Some((
                    format!("STREAM QUALITY: {plabel}"),
                    Instant::now(),
                    Duration::from_secs(2),
                    toast_color,
                ));
            }
        }

        if let Some((dx, dy)) = move_delta
            && total_apps > 0
        {
            let cols = layout.cols as i32;
            let row = (selected as i32) / cols;
            let col = (selected as i32) % cols;
            let max_row = ((total_apps as i32) - 1) / cols;
            let new_row = (row + dy).clamp(0, max_row);
            let new_col = (col + dx).clamp(0, cols - 1);
            let candidate = (new_row * cols + new_col) as usize;
            selected = candidate.min(total_apps - 1);
        }
        if let Some(idx) = jump_to
            && total_apps > 0
        {
            selected = idx.min(total_apps - 1);
        }
        if (move_delta.is_some() || jump_to.is_some()) && total_apps > 0 {
            // Ensure selected card is cleanly visible in viewport
            target_scroll_y = scroll_to_show(selected, &layout, target_scroll_y, max_scroll);
        }

        if trigger_launch && let Some(chosen) = catalog.apps.get(selected) {
            break LauncherOutcome::Launch {
                app_id: chosen.app_id,
                app_name: chosen.name.clone(),
                profile,
            };
        }

        if selected != prev_selected || profile != prev_profile {
            needs_redraw = true;
            chrome = compute_chrome_layout(
                win_w,
                win_h,
                &layout,
                &quality_text,
                profile.codec.name(),
                &conn_text,
                host,
            );
        }

        // Clamp scroll bounds & interpolate smoothly
        target_scroll_y = target_scroll_y.clamp(0.0, max_scroll);
        let scroll_gap = target_scroll_y - scroll_y;
        if scroll_gap.abs() >= 0.5 {
            scroll_y += scroll_gap * 0.28;
            if (target_scroll_y - scroll_y).abs() < 0.5 {
                scroll_y = target_scroll_y;
            }
            needs_redraw = true;
        } else if scroll_gap.abs() > f32::EPSILON {
            scroll_y = target_scroll_y;
            needs_redraw = true;
        }

        // Hover follows the pointer and also the content scrolling under a still pointer.
        let (new_card, new_action, new_scrollbar_hot) = match (last_pointer, drag) {
            (_, DragState::Viewport { dragging: true, .. }) => (None, None, false),
            (Some((x, y)), d) => {
                let on_bar = on_scrollbar(x, y);
                let card = if on_bar {
                    None
                } else {
                    card_at(x, y, &layout, scroll_y, total_apps)
                };
                let action = if y < layout.viewport_top {
                    header_action_at(&chrome, x, y, codec_clickable)
                } else {
                    None
                };
                (card, action, d == DragState::Scrollbar || on_bar)
            }
            (None, d) => (None, None, d == DragState::Scrollbar),
        };
        if (new_card, new_action, new_scrollbar_hot) != (hovered_card, hovered_action, scrollbar_hot) {
            hovered_card = new_card;
            hovered_action = new_action;
            scrollbar_hot = new_scrollbar_hot;
            needs_redraw = true;
        }

        if let Some((_, ts, dur, _)) = toast {
            if ts.elapsed() >= dur {
                toast = None;
            }
            needs_redraw = true;
        }

        // Nothing changed: leave the last frame on screen and save the battery.
        if !needs_redraw {
            std::thread::sleep(FRAME_IDLE);
            continue;
        }
        needs_redraw = false;

        // ====================================================================
        // RENDER SLEEK OLED LAUNCHER UI
        // ====================================================================
        app.canvas.set_blend_mode(BlendMode::Blend);
        app.canvas.set_draw_color(Color::RGB(9, 13, 22));
        app.canvas.clear();

        // Subtle atmospheric top radial glow strip
        app.canvas.set_draw_color(Color::RGBA(30, 64, 115, 45));
        let _ = app
            .canvas
            .fill_rect(Rect::new(0, layout.viewport_top, win_w, 120));

        // Clip cards strictly to scroll viewport so they never bleed into header/footer!
        app.canvas.set_clip_rect(Some(Rect::new(
            0,
            layout.viewport_top,
            win_w,
            (layout.viewport_bottom - layout.viewport_top).max(1) as u32,
        )));

        for (idx, item) in catalog.apps.iter().enumerate() {
            let is_sel = idx == selected;
            let is_hover = !is_sel && hovered_card == Some(idx);
            let mut r = card_rect(idx, &layout, scroll_y);
            if r.y + r.h < layout.viewport_top - 20 || r.y > layout.viewport_bottom + 20 {
                continue;
            }
            if is_sel {
                r.y -= 5;
            }

            // Soft drop shadow
            app.canvas.set_draw_color(Color::RGBA(0, 0, 0, if is_sel { 170 } else { 105 }));
            let _ = app.canvas.fill_rect(Rect::new(
                r.x + 4,
                r.y + 6,
                r.w as u32,
                r.h as u32,
            ));

            // Focused outer glow halo
            if is_sel {
                app.canvas.set_draw_color(Color::RGBA(56, 189, 248, 70));
                let _ = app.canvas.fill_rect(Rect::new(
                    r.x - 6,
                    r.y - 6,
                    (r.w + 12) as u32,
                    (r.h + 12) as u32,
                ));
                app.canvas.set_draw_color(Color::RGB(56, 189, 248));
                let _ = app.canvas.fill_rect(Rect::new(
                    r.x - 3,
                    r.y - 3,
                    (r.w + 6) as u32,
                    (r.h + 6) as u32,
                ));
            }

            // Card Artwork (Desktop illustration / Steam Cover Art / Stylised Monogram fallback)
            if item.app_id == 0 {
                draw_desktop_art(&mut app.canvas, r);
            } else if let Some(tex) = cover_textures.get(&item.app_id) {
                let _ = app.canvas.copy(tex, None, Some(r));
            } else {
                draw_placeholder_art(&mut app.canvas, r, item);
            }

            // Bottom dark glass caption gradient scrim
            let scrim_h = 56;
            let scrim_y = r.y + r.h - scrim_h;
            app.canvas.set_draw_color(Color::RGBA(7, 11, 19, 145));
            let _ = app
                .canvas
                .fill_rect(Rect::new(r.x, scrim_y - 12, r.w as u32, 12));
            app.canvas.set_draw_color(Color::RGBA(7, 11, 19, 228));
            let _ = app
                .canvas
                .fill_rect(Rect::new(r.x, scrim_y, r.w as u32, scrim_h as u32));

            // Card title + subtitle
            let title_color = if is_sel || is_hover {
                Color::RGB(255, 255, 255)
            } else {
                Color::RGB(220, 229, 242)
            };
            let title_scale = if r.w >= 210 { 2 } else { 1 };
            let title_y = if title_scale == 2 { scrim_y + 10 } else { scrim_y + 12 };
            draw_text_truncated(
                &mut app.canvas,
                r.x + 10,
                title_y,
                title_scale,
                &item.name,
                r.w - 20,
                title_color,
            );

            let sub = if item.app_id == 0 {
                "STREAM PC DESKTOP".to_string()
            } else if item.is_running {
                "PLAYING NOW".to_string()
            } else {
                format_last_played(item.last_played, now_unix)
            };
            let sub_color = if item.is_running {
                Color::RGB(72, 232, 152)
            } else if is_sel {
                Color::RGB(125, 211, 252)
            } else {
                Color::RGB(132, 149, 174)
            };
            draw_text_truncated(
                &mut app.canvas,
                r.x + 10,
                r.y + r.h - 17,
                1,
                &sub,
                r.w - 20,
                sub_color,
            );

            // Live RUNNING pill badge on top-left if currently running on PC
            if item.is_running {
                let badge = "RUNNING";
                let bw = text_width(badge, 1) + 14;
                app.canvas.set_draw_color(Color::RGBA(16, 185, 129, 235));
                let _ = app
                    .canvas
                    .fill_rect(Rect::new(r.x + 8, r.y + 8, bw as u32, 19));
                draw_text(&mut app.canvas, r.x + 15, r.y + 14, 1, badge, Color::RGB(6, 20, 14));
            }

            if is_hover {
                // Hovered (not selected): a soft sky glow, quieter than the selection halo.
                app.canvas.set_draw_color(Color::RGBA(125, 211, 252, 110));
                let _ = app.canvas.draw_rect(Rect::new(
                    r.x - 2,
                    r.y - 2,
                    (r.w + 4) as u32,
                    (r.h + 4) as u32,
                ));
                app.canvas.set_draw_color(Color::RGBA(125, 211, 252, 230));
                let _ = app.canvas.draw_rect(r);
            } else if !is_sel {
                // Crisp hairline card border
                app.canvas.set_draw_color(Color::RGBA(255, 255, 255, 34));
                let _ = app.canvas.draw_rect(r);
            }
        }

        // Scrollbar indicator if more than one screen of games; wider and brighter while grabbed or pointed at.
        if max_scroll > 1.0 {
            let (track_top, track_h) = scrollbar_track(&layout);
            let thumb_y = track_top + ((scroll_y / max_scroll) * (track_h - thumb_h) as f32) as i32;
            let (bar_w, bar_inset, track_alpha, thumb_alpha) = if scrollbar_hot {
                (8, 14, 48, 250)
            } else {
                (4, 10, 26, 190)
            };
            let bar_x = win_w as i32 - bar_inset;
            app.canvas.set_draw_color(Color::RGBA(255, 255, 255, track_alpha));
            let _ = app
                .canvas
                .fill_rect(Rect::new(bar_x, track_top, bar_w, track_h as u32));
            app.canvas.set_draw_color(Color::RGBA(56, 189, 248, thumb_alpha));
            let _ = app
                .canvas
                .fill_rect(Rect::new(bar_x, thumb_y, bar_w, thumb_h as u32));
        }

        // Clear clip rect for Header & Footer chrome
        app.canvas.set_clip_rect(None);

        // --- TOP HEADER BAR ---
        app.canvas.set_draw_color(Color::RGBA(13, 19, 32, 245));
        let _ = app
            .canvas
            .fill_rect(Rect::new(0, 0, win_w, layout.viewport_top as u32));
        app.canvas.set_draw_color(Color::RGBA(255, 255, 255, 28));
        let _ = app.canvas.fill_rect(Rect::new(0, layout.viewport_top - 1, win_w, 1));

        // Brand bar + Host name
        app.canvas.set_draw_color(Color::RGB(56, 189, 248));
        let _ = app.canvas.fill_rect(Rect::new(26, 18, 5, 30));
        let brand_y = if chrome.brand_scale >= 3 { 22 } else { 26 };
        draw_text(
            &mut app.canvas,
            BRAND_X,
            brand_y,
            chrome.brand_scale,
            BRAND_TEXT,
            Color::RGB(242, 247, 255),
        );
        if chrome.host_badge_max_w > 0 {
            let host = catalog.host_name.to_ascii_uppercase();
            let games = catalog.apps.len().saturating_sub(1);
            let host_badge = if total_apps > 1 {
                format!("{host}  |  {games} GAMES  ({}/{total_apps})", selected + 1)
            } else {
                format!("{host}  |  {games} GAMES")
            };
            draw_text_truncated(
                &mut app.canvas,
                chrome.host_badge_x,
                29,
                1,
                &host_badge,
                chrome.host_badge_max_w,
                Color::RGB(148, 163, 184),
            );
        }

        // Right header pills: the host's settings, Quality, Codec and Refresh are controls; the Live Path/RTT pill is
        // status. A host setting is green when on, grey when off, and amber while the host has not said.
        if let Some(r) = chrome.conn_rect {
            draw_hud_pill(&mut app.canvas, r.x(), r.y(), 1, &conn_text, conn_accent);
        }
        let pills = [
            (
                HeaderAction::Quality,
                chrome.quality_rect,
                quality_text.as_str(),
                Color::RGB(167, 139, 250),
            ),
            (
                HeaderAction::Codec,
                chrome.codec_rect,
                profile.codec.name(),
                Color::RGB(52, 211, 153),
            ),
            (
                HeaderAction::Refresh,
                chrome.refresh_rect,
                REFRESH_LABEL,
                Color::RGB(148, 163, 184),
            ),
            (
                HeaderAction::Host(HostSetting::Browser),
                chrome.browser_rect,
                chrome.browser_label,
                setting_accent(host.web),
            ),
            (
                HeaderAction::Host(HostSetting::MonitorsOff),
                chrome.monitors_rect,
                chrome.monitors_label,
                setting_accent(host.virtual_display),
            ),
        ];
        for (action, r, label, accent) in pills {
            draw_hud_pill(&mut app.canvas, r.x(), r.y(), 1, label, accent);
            if hovered_action == Some(action) {
                // High-contrast 2 px ring on the control under the pointer.
                app.canvas.set_draw_color(Color::RGB(242, 247, 255));
                for inset in 1..=2 {
                    let _ = app.canvas.draw_rect(Rect::new(
                        r.x() - inset,
                        r.y() - inset,
                        r.width() + (inset * 2) as u32,
                        r.height() + (inset * 2) as u32,
                    ));
                }
            }
        }

        // --- BOTTOM INFO & CONTROLS FOOTER ---
        app.canvas.set_draw_color(Color::RGBA(13, 19, 32, 248));
        let _ = app
            .canvas
            .fill_rect(Rect::new(0, layout.viewport_bottom, win_w, chrome.footer_h));
        app.canvas.set_draw_color(Color::RGBA(255, 255, 255, 28));
        let _ = app.canvas.fill_rect(Rect::new(0, layout.viewport_bottom, win_w, 1));

        if let Some(sel_app) = catalog.apps.get(selected)
            && chrome.footer_title_max_w > 0
        {
            draw_text_truncated(
                &mut app.canvas,
                FOOTER_TITLE_X,
                layout.viewport_bottom + 12,
                2,
                &sel_app.name,
                chrome.footer_title_max_w,
                Color::RGB(245, 249, 255),
            );
            let status_txt = if sel_app.app_id == 0 {
                "CONNECT DIRECTLY TO YOUR PC DESKTOP".to_string()
            } else if sel_app.is_running {
                "GAME IS ALREADY RUNNING ON PC - PRESS A TO RESUME".to_string()
            } else if sel_app.last_played > 0 {
                format!("LAST PLAYED: {}", format_last_played(sel_app.last_played, now_unix))
            } else {
                "INSTALLED STEAM GAME - PRESS A TO LAUNCH".to_string()
            };
            draw_text_truncated(
                &mut app.canvas,
                FOOTER_TITLE_X,
                layout.viewport_bottom + 34,
                1,
                &status_txt,
                chrome.footer_title_max_w,
                if sel_app.is_running {
                    Color::RGB(72, 232, 152)
                } else {
                    Color::RGB(148, 163, 184)
                },
            );
        }

        draw_text(
            &mut app.canvas,
            chrome.hints_x,
            layout.viewport_bottom + 24,
            1,
            chrome.hints_text,
            Color::RGB(186, 202, 224),
        );

        // Optional toast pill (e.g. quality preset switch, library notice); smaller text if it would not fit, cut
        // with `..` if even that does not (a host's reason can be long).
        if let Some((ref msg, _, _, accent)) = toast {
            let room = (win_w as i32).saturating_sub(40);
            let (scale, fitted) = fit_pill_text(msg, 2, room);
            let tw = hud_pill_size(&fitted, scale).0;
            let tx = ((win_w as i32 - tw) / 2).max(20);
            draw_hud_pill(
                &mut app.canvas,
                tx,
                layout.viewport_top + 14,
                scale,
                &fitted,
                accent,
            );
        }

        app.canvas.present();
        std::thread::sleep(FRAME_DIRTY);
    };

    cover_stop.store(true, Ordering::Relaxed);
    Ok(outcome)
}

fn card_rect(idx: usize, layout: &GridLayout, scroll_y: f32) -> Rect {
    let row = (idx / layout.cols) as i32;
    let col = (idx % layout.cols) as i32;
    let x = layout.origin_x + col * (layout.card_w + layout.gap_x);
    let y = layout.origin_y + row * (layout.card_h + layout.gap_y) - scroll_y.round() as i32;
    Rect::new(x, y, layout.card_w as u32, layout.card_h as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZES: [(u32, u32); 4] = [(640, 480), (800, 600), (1280, 800), (1920, 1080)];

    /// Horizontal extent `[left, right)` of a rect.
    fn span(r: Rect) -> (i32, i32) {
        (r.x(), r.x() + r.width() as i32)
    }

    fn disjoint(a: (i32, i32), b: (i32, i32)) -> bool {
        a.1 <= b.0 || b.1 <= a.0
    }

    #[test]
    fn window_to_canvas_is_identity_at_1x() {
        assert_eq!(window_to_canvas(123, 456, (1280, 800), (1280, 800)), (123, 456));
    }

    #[test]
    fn window_to_canvas_scales_2x_hidpi() {
        assert_eq!(window_to_canvas(640, 400, (1280, 800), (2560, 1600)), (1280, 800));
        assert_eq!(window_to_canvas(0, 0, (1280, 800), (2560, 1600)), (0, 0));
        assert_eq!(window_to_canvas(1279, 799, (1280, 800), (2560, 1600)), (2558, 1598));
    }

    #[test]
    fn window_to_canvas_scales_fractional_1_5x() {
        assert_eq!(window_to_canvas(100, 200, (1280, 720), (1920, 1080)), (150, 300));
        // 3 * 1.5 = 4.5 rounds away from zero.
        assert_eq!(window_to_canvas(3, 3, (1280, 720), (1920, 1080)), (5, 5));
    }

    #[test]
    fn window_to_canvas_guards_a_zero_window() {
        assert_eq!(window_to_canvas(10, 20, (0, 800), (1920, 1080)), (10, 20));
        assert_eq!(window_to_canvas(10, 20, (1280, 0), (1920, 1080)), (10, 20));
        assert_eq!(window_to_canvas(10, 20, (0, 0), (0, 0)), (10, 20));
    }

    /// What the host can have said: nothing yet, and every mix of on and off (the widest labels are both off).
    const HOST_STATES: [HostSettings; 5] = [
        HostSettings { web: None, virtual_display: None, pending: None },
        HostSettings { web: Some(false), virtual_display: Some(false), pending: None },
        HostSettings { web: Some(true), virtual_display: Some(false), pending: None },
        HostSettings { web: Some(false), virtual_display: Some(true), pending: None },
        HostSettings { web: Some(true), virtual_display: Some(true), pending: None },
    ];

    fn known(web: bool, virtual_display: bool) -> HostSettings {
        HostSettings { web: Some(web), virtual_display: Some(virtual_display), pending: None }
    }

    fn assert_chrome_does_not_overlap(w: u32, h: u32, host: &str, conn: &str) {
        for state in HOST_STATES {
            assert_chrome_does_not_overlap_with(w, h, host, conn, state);
        }
    }

    fn assert_chrome_does_not_overlap_with(w: u32, h: u32, host: &str, conn: &str, state: HostSettings) {
        let layout = compute_grid_layout(w, h);
        let c = compute_chrome_layout(w, h, &layout, "1080P@90HZ", "HEVC10", conn, state);
        let ctx = format!("{w}x{h} conn={conn:?} host={state:?}");
        // Each host pill is as wide as the label it shows.
        assert_eq!(c.browser_rect.width() as i32, pill_width(c.browser_label), "{ctx}");
        assert_eq!(c.monitors_rect.width() as i32, pill_width(c.monitors_label), "{ctx}");

        // The brand ends before the badge starts; the badge (when shown) ends before the leftmost pill.
        let brand = (BRAND_X, c.brand_right);
        assert!(c.brand_right < c.host_badge_x, "{ctx}: brand runs into host badge");
        // The badge text is drawn truncated to host_badge_max_w, so this is its widest possible extent.
        let badge_text_w = text_width(host, 1).min(c.host_badge_max_w);
        let badge = (c.host_badge_x, c.host_badge_x + badge_text_w);
        assert!(c.host_badge_max_w == 0 || c.host_badge_max_w >= HOST_BADGE_MIN_W, "{ctx}");

        let mut pills = vec![
            span(c.refresh_rect),
            span(c.codec_rect),
            span(c.quality_rect),
            span(c.monitors_rect),
            span(c.browser_rect),
        ];
        if let Some(r) = c.conn_rect {
            pills.push(span(r));
        }
        for (i, p) in pills.iter().enumerate() {
            assert!(p.0 >= 0 && p.1 <= w as i32, "{ctx}: pill {p:?} leaves the window");
            assert!(disjoint(brand, *p), "{ctx}: brand overlaps pill {p:?}");
            if c.host_badge_max_w > 0 {
                assert!(disjoint(badge, *p), "{ctx}: host badge overlaps pill {p:?}");
            }
            for q in pills.iter().skip(i + 1) {
                assert!(disjoint(*p, *q), "{ctx}: pills {p:?} and {q:?} overlap");
            }
        }

        // Footer: the title column ends before the hints start, and the hints stay inside the window.
        let hints_w = text_width(c.hints_text, 1);
        assert!(!c.hints_text.is_empty(), "{ctx}");
        assert!(c.footer_title_max_w > 0, "{ctx}: no room for the title");
        assert!(
            FOOTER_TITLE_X + c.footer_title_max_w < c.hints_x,
            "{ctx}: footer title overlaps hints"
        );
        assert!(c.hints_x + hints_w <= w as i32, "{ctx}: hints leave the window");
    }

    #[test]
    fn chrome_never_overlaps_at_common_sizes_even_with_long_names() {
        let long_host = "MY-EXTREMELY-LONG-GAMING-PC-HOSTNAME.LOCAL.EXAMPLE.ORG  |  1234 GAMES  (999/1235)";
        for (w, h) in SIZES {
            for conn in ["LAN 1.2MS", "TAILSCALE 9999.9MS"] {
                assert_chrome_does_not_overlap(w, h, long_host, conn);
                assert_chrome_does_not_overlap(w, h, "PC", conn);
            }
        }
    }

    #[test]
    fn chrome_never_overlaps_across_the_supported_width_range() {
        for w in (640..=3840).step_by(16) {
            assert_chrome_does_not_overlap(w, 800, "A-VERY-LONG-HOST-NAME-THAT-GOES-ON", "TAILSCALE 9999.9MS");
        }
    }

    #[test]
    fn chrome_uses_the_roomy_tier_on_wide_windows_and_compacts_on_narrow_ones() {
        let off = known(false, false);
        let wide =
            compute_chrome_layout(1920, 1080, &compute_grid_layout(1920, 1080), "1080P@90HZ", "HEVC10", "LAN 1.2MS", off);
        assert_eq!(wide.brand_scale, 3);
        assert_eq!((wide.browser_label, wide.monitors_label), ("BROWSER: OFF", "MONITORS OFF: OFF"));
        assert!(wide.conn_rect.is_some());
        assert_eq!(wide.hints_text, FOOTER_HINTS[0]);
        assert!(wide.host_badge_max_w > 300);

        let narrow = compute_chrome_layout(
            640,
            480,
            &compute_grid_layout(640, 480),
            "1080P@90HZ",
            "HEVC10",
            "TAILSCALE 9999.9MS",
            off,
        );
        assert_eq!(narrow.brand_scale, 2);
        assert_eq!((narrow.browser_label, narrow.monitors_label), ("WEB: OFF", "M-OFF: OFF"));
        assert_ne!(narrow.hints_text, FOOTER_HINTS[0]);
        // Too little room for a readable badge: hidden, not overlapping.
        assert_eq!(narrow.host_badge_max_w, 0);
    }

    #[test]
    fn header_hit_test_finds_each_control_and_respects_codec_lock() {
        let layout = compute_grid_layout(1280, 800);
        let c = compute_chrome_layout(1280, 800, &layout, "1080P@90HZ", "HEVC10", "LAN 1.2MS", known(true, false));
        let centre = |r: Rect| (r.x() + r.width() as i32 / 2, r.y() + r.height() as i32 / 2);

        let (qx, qy) = centre(c.quality_rect);
        assert_eq!(header_action_at(&c, qx, qy, true), Some(HeaderAction::Quality));
        let (cx, cy) = centre(c.codec_rect);
        assert_eq!(header_action_at(&c, cx, cy, true), Some(HeaderAction::Codec));
        assert_eq!(header_action_at(&c, cx, cy, false), None);
        let (rx, ry) = centre(c.refresh_rect);
        assert_eq!(header_action_at(&c, rx, ry, true), Some(HeaderAction::Refresh));
        // The slop above the pill still hits it; the brand and the status pill do not.
        assert_eq!(header_action_at(&c, rx, PILL_Y - PILL_HIT_SLOP_Y, true), Some(HeaderAction::Refresh));
        assert_eq!(header_action_at(&c, rx, PILL_Y - PILL_HIT_SLOP_Y - 1, true), None);
        assert_eq!(header_action_at(&c, BRAND_X + 5, 30, true), None);
        let conn = c.conn_rect.expect("1280 px has room for the connection pill");
        let (nx, ny) = centre(conn);
        assert_eq!(header_action_at(&c, nx, ny, true), None);
    }

    #[test]
    fn header_hit_test_finds_the_host_settings_at_every_width_and_state() {
        let centre = |r: Rect| (r.x() + r.width() as i32 / 2, r.y() + r.height() as i32 / 2);
        for w in (640..=3840).step_by(64) {
            for state in HOST_STATES {
                let c = compute_chrome_layout(w, 800, &compute_grid_layout(w, 800), "1080P@90HZ", "HEVC10", "LAN 1.2MS", state);
                let browser = Some(HeaderAction::Host(HostSetting::Browser));
                let monitors = Some(HeaderAction::Host(HostSetting::MonitorsOff));
                let (bx, by) = centre(c.browser_rect);
                assert_eq!(header_action_at(&c, bx, by, true), browser, "{w} {state:?}");
                let (mx, my) = centre(c.monitors_rect);
                assert_eq!(header_action_at(&c, mx, my, true), monitors, "{w} {state:?}");
                // Both edges and the touch slop hit; the gap between the two pills does not.
                let r = c.browser_rect;
                assert_eq!(header_action_at(&c, r.x(), r.y() - PILL_HIT_SLOP_Y, true), browser);
                assert_eq!(header_action_at(&c, r.x() + r.width() as i32 - 1, r.bottom() + PILL_HIT_SLOP_Y - 1, true), browser);
                assert_eq!(header_action_at(&c, r.x() + r.width() as i32 + PILL_GAP / 2, by, true), None);
                assert_eq!(header_action_at(&c, bx, r.bottom() + PILL_HIT_SLOP_Y, true), None);
            }
        }
    }

    #[test]
    fn host_setting_labels_say_on_off_or_not_yet_known() {
        for short in [false, true] {
            for setting in [HostSetting::Browser, HostSetting::MonitorsOff] {
                assert!(setting.label(Some(true), short).ends_with(": ON"));
                assert!(setting.label(Some(false), short).ends_with(": OFF"));
                assert!(setting.label(None, short).ends_with(": ?"));
                assert!(pill_width(setting.label(Some(false), true)) < pill_width(setting.label(Some(false), false)));
            }
        }
        assert_eq!(HostSetting::MonitorsOff.name(), "MONITORS-OFF STREAMING");
    }

    #[test]
    fn a_press_switches_what_the_host_has_and_waits_for_its_answer() {
        let mut host = HostSettings::default();
        // Unknown (an older host, or no reply yet): a press asks again and changes nothing.
        assert_eq!(host.press(HostSetting::Browser).0, Some(SettingsAction::Get));
        assert_eq!(host.pending, None);

        assert_eq!(host.apply(&SettingsEvent::State { web: true, virtual_display: false }), None);
        let (request, (text, warning)) = host.press(HostSetting::Browser);
        assert_eq!(request, Some(SettingsAction::Web(false)));
        assert_eq!((text.as_str(), warning), ("TURNING BROWSER CLIENT OFF...", false));
        // A second press while that is under way sends nothing.
        assert_eq!(host.press(HostSetting::MonitorsOff).0, None);
        let done = host.apply(&SettingsEvent::Applied(SettingsAction::Web(false)));
        assert_eq!(done, Some(("BROWSER CLIENT OFF".to_string(), false)));
        assert_eq!(host.press(HostSetting::MonitorsOff).0, Some(SettingsAction::Virtual(true)));

        let failed = host.apply(&SettingsEvent::Failed(SettingsAction::Virtual(true), "no virtual output".into()));
        assert_eq!(failed, Some(("MONITORS-OFF STREAMING NOT CHANGED: NO VIRTUAL OUTPUT".to_string(), true)));
        assert_eq!(host.pending, None);
        host.press(HostSetting::MonitorsOff);
        let (text, warning) = host.apply(&SettingsEvent::NoAnswer(SettingsAction::Virtual(true))).unwrap();
        assert!(warning && text.contains("NO ANSWER"), "{text}");
        assert_eq!(host.pending, None);
    }

    #[test]
    fn view_and_menu_switch_only_when_pressed_on_their_own() {
        let chord = buttons::LB | buttons::RB | buttons::START | buttons::BACK;
        let others = chord & !buttons::BACK;
        let run = |frames: &[u32]| {
            let mut tap = CleanTap::default();
            frames.iter().filter(|&&held| tap.update(held, buttons::BACK, others)).count()
        };
        // A plain press fires once, on release.
        assert_eq!(run(&[buttons::BACK, buttons::BACK, 0, 0]), 1);
        assert_eq!(run(&[buttons::BACK, buttons::BACK]), 0);
        // Face buttons and the D-Pad do not spoil it.
        assert_eq!(run(&[buttons::BACK | buttons::A, buttons::BACK | buttons::DPAD_UP, 0]), 1);
        // The quit chord, in any order, never does.
        assert_eq!(run(&[buttons::BACK, buttons::BACK | buttons::START, chord, 0]), 0);
        assert_eq!(run(&[buttons::LB, buttons::LB | buttons::BACK, buttons::BACK, 0]), 0);
        assert_eq!(run(&[buttons::BACK, buttons::BACK | buttons::RB, buttons::BACK, 0, buttons::BACK, 0]), 1);
    }

    #[test]
    fn card_hit_test_maps_points_to_cards_and_misses_gaps() {
        let layout = compute_grid_layout(1280, 800);
        let r0 = card_rect(0, &layout, 0.0);
        assert_eq!(card_at(r0.x() + 5, r0.y() + 5, &layout, 0.0, 10), Some(0));
        let r1 = card_rect(1, &layout, 0.0);
        assert_eq!(card_at(r1.x() + 5, r1.y() + 5, &layout, 0.0, 10), Some(1));
        // The gap between cards 0 and 1 is not a card.
        assert_eq!(card_at(r0.x() + layout.card_w + layout.gap_x / 2, r0.y() + 5, &layout, 0.0, 10), None);
        // A card index past the end of the library is not a card.
        assert_eq!(card_at(r1.x() + 5, r1.y() + 5, &layout, 0.0, 1), None);
        // Header area is outside the viewport.
        assert_eq!(card_at(r0.x() + 5, layout.viewport_top - 1, &layout, 0.0, 10), None);
        // Scrolling moves the second row under the first row's position.
        let scroll = (layout.card_h + layout.gap_y) as f32;
        let second_row = layout.cols;
        assert_eq!(card_at(r0.x() + 5, r0.y() + 5, &layout, scroll, 20), Some(second_row));
    }

    #[test]
    fn scroll_to_show_keeps_the_first_card_at_the_top() {
        let layout = compute_grid_layout(1280, 800);
        let max = max_scroll_for(40, &layout);
        assert_eq!(scroll_to_show(0, &layout, 0.0, max), 0.0);
        // Scrolled away, selecting the first card brings the scroll back to 0, never negative.
        assert_eq!(scroll_to_show(0, &layout, 500.0, max), 0.0);
    }

    #[test]
    fn scroll_to_show_reaches_but_never_passes_the_last_card() {
        let layout = compute_grid_layout(1280, 800);
        let total = 40;
        let max = max_scroll_for(total, &layout);
        assert!(max > 0.0);
        let s = scroll_to_show(total - 1, &layout, 0.0, max);
        assert!(s > 0.0 && s <= max, "scroll {s} outside 0..={max}");
        let last = card_rect(total - 1, &layout, s);
        assert!(last.y() + last.height() as i32 <= layout.viewport_bottom, "last card still clipped");
    }

    #[test]
    fn scroll_to_show_does_not_move_for_a_visible_card_and_clamps_with_no_scroll_room() {
        let layout = compute_grid_layout(1280, 800);
        let max = max_scroll_for(40, &layout);
        assert_eq!(scroll_to_show(1, &layout, 0.0, max), 0.0);
        // With zero scroll room any request clamps to 0.
        assert_eq!(scroll_to_show(39, &layout, 0.0, 0.0), 0.0);
        assert_eq!(scroll_to_show(39, &layout, 0.0, -5.0), 0.0);
    }

    #[test]
    fn scrollbar_maps_track_ends_to_scroll_ends() {
        let layout = compute_grid_layout(1280, 800);
        let max = 1500.0;
        let thumb = scrollbar_thumb_h(&layout, max);
        let (top, track_h) = scrollbar_track(&layout);
        assert_eq!(scrollbar_scroll_for_y(top, &layout, thumb, max), 0.0);
        assert_eq!(scrollbar_scroll_for_y(layout.viewport_top - 100, &layout, thumb, max), 0.0);
        assert_eq!(scrollbar_scroll_for_y(top + track_h, &layout, thumb, max), max);
        assert_eq!(scrollbar_scroll_for_y(layout.viewport_bottom + 500, &layout, thumb, max), max);
        let mid = scrollbar_scroll_for_y(top + track_h / 2, &layout, thumb, max);
        assert!((mid - max / 2.0).abs() < max * 0.02, "middle of track gave {mid}");
    }

    #[test]
    fn scrollbar_with_no_scroll_room_stays_at_zero() {
        let layout = compute_grid_layout(1280, 800);
        let thumb = scrollbar_thumb_h(&layout, 0.0);
        let (top, track_h) = scrollbar_track(&layout);
        assert_eq!(thumb, track_h);
        assert_eq!(scrollbar_scroll_for_y(top + track_h, &layout, thumb, 0.0), 0.0);
    }

    #[test]
    fn max_scroll_is_zero_when_everything_fits() {
        let layout = compute_grid_layout(1920, 1080);
        assert_eq!(max_scroll_for(0, &layout), 0.0);
        assert_eq!(max_scroll_for(1, &layout), 0.0);
        assert!(max_scroll_for(100, &layout) > 0.0);
    }
}
