use crate::decoder;
use crate::font::{FontCache, measure_text};
use crate::gl_video::Sharpness;
use crate::net::{self, DecodedCover, SettingsEvent};
use crate::pointer::normalize_wheel_y;
use crate::theme::{self, Icon, PillStyle, UiMode, UiScale};
use crate::updater::{ClientUpdateState, HostUpdateCtx};
use crate::ui::{HudMode, PacingMode, SdlApp, read_merged_controllers};
use anyhow::Result;
use streamdeck_proto::packet::{LauncherApp, LauncherAppList, SettingsAction, VideoCodec, buttons};
use sdl2::event::{Event, WindowEvent};
use sdl2::keyboard::{Mod, Scancode};
use sdl2::mouse::{MouseButton, MouseWheelDirection};
use sdl2::pixels::{Color, PixelFormatEnum};
use sdl2::rect::Rect;
use sdl2::render::{BlendMode, Canvas, Texture, TextureCreator};
use sdl2::video::{Window, WindowContext};
use std::collections::HashMap;
use std::net::SocketAddr;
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
        format!("{}p · {} Hz {}", self.height, self.fps, self.codec.name())
    }
}

/// What was picked in the settings drawer, to be kept for this PC. The shortcuts (Y, C) change only the profile of
/// this run, so that a stray press cannot lower the picture for good.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KeptChoice {
    /// Width, height and refresh rate.
    pub quality: Option<(u16, u16, u16)>,
    pub codec: Option<VideoCodec>,
}

/// How the launcher was left, with the choices made in it whatever the outcome.
pub struct LauncherExit {
    pub outcome: LauncherOutcome,
    pub profile: StreamProfile,
    pub keep: KeptChoice,
}

pub enum LauncherOutcome {
    Launch {
        app_id: u32,
        app_name: String,
    },
    Refresh,
    /// Pick another PC, or pair with a new one.
    SwitchHost,
    RestartForUpdate,
    Quit,
}

const QUALITY_PRESETS: &[(u16, u16, u16, &str)] = &[
    (1920, 1080, 90, "1080p · 90 Hz"),
    (1280, 800, 90, "800p · 90 Hz"),
    (1280, 800, 60, "800p · 60 Hz"),
    (1920, 1080, 60, "1080p · 60 Hz"),
    (1920, 1080, 120, "1080p · 120 Hz"),
    (2560, 1440, 60, "1440p · 60 Hz"),
    (1280, 720, 60, "720p · 60 Hz"),
    (2560, 1440, 90, "1440p · 90 Hz"),
    (2560, 1440, 120, "1440p · 120 Hz"),
    (3840, 2160, 60, "4K · 60 Hz"),
];

/// The bitrate caps the settings drawer steps through, in Mbps.
const BITRATE_STEPS_MBPS: &[u32] = &[10, 15, 20, 25, 30, 40, 50, 65, 85, 100, 120];

/// When a game was last played, as a card says it.
pub(crate) fn format_last_played(ts: u64, now_unix: u64) -> String {
    if ts == 0 {
        return "Installed".to_string();
    }
    if ts >= now_unix {
        return "Just now".to_string();
    }
    let diff = now_unix - ts;
    if diff < 3600 {
        let mins = (diff / 60).max(1);
        format!("{mins}m ago")
    } else if diff < 86400 {
        format!("{}h ago", diff / 3600)
    } else if diff < 172_800 {
        "Yesterday".to_string()
    } else if diff < 86400 * 14 {
        format!("{}d ago", diff / 86400)
    } else if diff < 86400 * 60 {
        format!("{}w ago", diff / (86400 * 7))
    } else {
        format!("{}mo ago", diff / (86400 * 30))
    }
}

fn card_accent_color(app_id: u32) -> Color {
    if app_id == 0 {
        return theme::ACCENT_SKY;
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
                s.extend(ch.to_uppercase());
            }
        }
        return s;
    }
    name.chars()
        .filter(|c| c.is_alphanumeric())
        .take(2)
        .flat_map(char::to_uppercase)
        .collect()
}

fn round_cover_rgba(rgb: &[u8], width: u32, height: u32) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let mut out = Vec::with_capacity(w * h * 4);
    if w == 0 || h == 0 || rgb.len() < w * h * 3 {
        return out;
    }
    let rx = (width as f32 / 14.0).clamp(1.0, width as f32 * 0.5);
    let ry = (height as f32 / (14.0 * 1.46)).clamp(1.0, height as f32 * 0.5);
    let scale = rx.min(ry);
    for y in 0..h {
        let dy_edge = (y as f32 + 0.5).min(height as f32 - y as f32 - 0.5);
        let qy = (ry - dy_edge).max(0.0);
        for x in 0..w {
            let dx_edge = (x as f32 + 0.5).min(width as f32 - x as f32 - 0.5);
            let qx = (rx - dx_edge).max(0.0);
            let a = if qx > 0.0 && qy > 0.0 {
                let d_norm = ((qx / rx).powi(2) + (qy / ry).powi(2)).sqrt();
                ((0.5 - (d_norm - 1.0) * scale).clamp(0.0, 1.0) * 255.0).round() as u8
            } else {
                255
            };
            let idx = (y * w + x) * 3;
            let word = (u32::from(rgb[idx]) << 24)
                | (u32::from(rgb[idx + 1]) << 16)
                | (u32::from(rgb[idx + 2]) << 8)
                | u32::from(a);
            out.extend_from_slice(&word.to_ne_bytes());
        }
    }
    out
}

fn upload_cover_texture<'a>(
    creator: &'a TextureCreator<WindowContext>,
    cover: &DecodedCover,
) -> Option<Texture<'a>> {
    let rgba = round_cover_rgba(&cover.rgb, cover.width, cover.height);
    if rgba.len() != (cover.width as usize) * (cover.height as usize) * 4 {
        return None;
    }
    let mut tex = creator
        .create_texture_static(PixelFormatEnum::RGBA8888, cover.width, cover.height)
        .ok()?;
    let pitch = (cover.width as usize) * 4;
    tex.update(None, &rgba, pitch).ok()?;
    tex.set_blend_mode(BlendMode::Blend);
    Some(tex)
}

/// The Desktop card: a deep sky rounded gradient with a glowing monitor.
fn draw_desktop_art(canvas: &mut Canvas<Window>, icons: &mut theme::IconCache<'_>, rect: Rect, radius: i32) {
    theme::fill_rounded_vertical_gradient(
        canvas,
        rect,
        radius,
        Color::RGB(23, 52, 88),
        Color::RGB(10, 18, 32),
        true,
        true,
    );
    let c = rect.center();
    let glow = (rect.width() as i32 * 34) / 100;
    theme::fill_circle(canvas, c.x(), rect.y() + rect.height() as i32 * 36 / 100, glow, Color::RGBA(56, 189, 248, 34));
    theme::draw_icon(
        canvas,
        icons,
        Icon::Monitor,
        c.x(),
        rect.y() + rect.height() as i32 * 38 / 100,
        (rect.width() as i32 * 44) / 100,
        theme::ACCENT_SKY,
    );
}

/// A game without cover art: its accent as a soft rounded gradient, and its monogram.
fn draw_placeholder_art(
    canvas: &mut Canvas<Window>,
    fonts: &mut FontCache<'_>,
    rect: Rect,
    radius: i32,
    app: &LauncherApp,
    scale: UiScale,
) {
    let acc = card_accent_color(app.app_id);
    let top = Color::RGB(acc.r / 3 + 10, acc.g / 3 + 12, acc.b / 3 + 20);
    theme::fill_rounded_vertical_gradient(canvas, rect, radius, top, Color::RGB(12, 16, 26), true, true);
    let mono = app_monogram(&app.name);
    let px = (rect.width() as i32 / 3).clamp(scale.px(28), scale.px(96)) as u16;
    let area = Rect::new(rect.x(), rect.y() + rect.height() as i32 / 5, rect.width(), rect.height() / 3);
    fonts.draw_text_centered(canvas, area, &mono, px, true, Color::RGBA(acc.r, acc.g, acc.b, 230));
}

#[derive(Debug, Clone, Copy, PartialEq)]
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
    scale: UiScale,
}

/// Height of the top bar and the footer.
const HEADER_H: i32 = 72;
const FOOTER_H: i32 = 64;

#[cfg(test)]
fn compute_grid_layout(win_w: u32, win_h: u32) -> GridLayout {
    grid_layout(win_w, win_h, UiScale::compute(win_w, win_h, UiMode::Auto), false, false)
}

fn grid_layout(win_w: u32, win_h: u32, scale: UiScale, search: bool, update: bool) -> GridLayout {
    let w = win_w as i32;
    let h = win_h as i32;
    let gap_x = scale.px(22);
    let gap_y = scale.px(26);
    let inner_w = (w - 2 * scale.safe_margin_x).max(1);
    let cols = match scale.mode {
        UiMode::Tv => if inner_w >= scale.px(1060) { 4 } else { 3 },
        UiMode::Handheld if inner_w < 1100 => 4,
        UiMode::Handheld => 5,
        _ if inner_w < 820 => 3,
        _ if inner_w < 1100 => 4,
        _ if inner_w < 1650 => 5,
        _ if inner_w >= scale.px(1750) && scale.mode == UiMode::Desktop => 7,
        _ => 6,
    };
    let avail_w = inner_w - scale.px(68) - gap_x * (cols as i32 - 1);
    let card_w = (avail_w / cols as i32).clamp(1, scale.px(250));
    let card_h = (card_w as f32 * 1.46).round() as i32;
    let total_row_w = cols as i32 * card_w + (cols as i32 - 1) * gap_x;
    let top = library_header_bottom(win_w, scale)
        + if search { scale.px(46) } else { 0 }
        + if update { scale.px(58) } else { 0 };

    GridLayout {
        cols, card_w, card_h, gap_x, gap_y,
        origin_x: (w - total_row_w) / 2,
        origin_y: top + scale.px(24),
        viewport_top: top,
        viewport_bottom: (h - scale.safe_margin_y - scale.px(FOOTER_H)).max(top + 1),
        scale,
    }
}

fn filters_on_second_row(win_w: u32, scale: UiScale) -> bool {
    win_w as i32 - 2 * scale.safe_margin_x < scale.px(500)
}

fn library_header_bottom(win_w: u32, scale: UiScale) -> i32 {
    scale.safe_margin_y + scale.px(HEADER_H)
        + if filters_on_second_row(win_w, scale) { scale.px(38) } else { 0 }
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
/// The newest this many played games make the Recent tab.
const RECENT_LIMIT: usize = 24;

const BRAND_TEXT: &str = "StreamDeck";
const BRAND_X: i32 = 40;
const HEADER_MARGIN_R: i32 = 24;
/// Space kept clear between the brand, the PC pill and the controls.
const HEADER_CLEARANCE: i32 = 16;
/// A PC pill narrower than this would show a few letters, so it is hidden instead.
const PC_PILL_MIN_W: i32 = 90;
const ICON_BUTTON: i32 = 40;
const FILTER_GAP: i32 = 6;
/// Pills and buttons are this much easier to hit than they look, above and below.
const PILL_HIT_SLOP_Y: i32 = 5;

const FOOTER_TITLE_X: i32 = 28;
const FOOTER_MARGIN_R: i32 = 24;
const FOOTER_CLEARANCE: i32 = 24;
/// The footer drops to fewer hints rather than squeeze the selected game's title below this width.
const FOOTER_TITLE_MIN_W: i32 = 240;
const HINT_GAP: i32 = 18;
const FOOTER_HINTS: [&[(&str, &str)]; 4] = [
    &[
        ("A", "Play"),
        ("Y", "Quality"),
        ("LB/RB", "Filter"),
        ("X", "Refresh"),
        ("Menu", "Settings"),
        ("View", "Switch PC"),
        ("B", "Quit"),
    ],
    &[("A", "Play"), ("LB/RB", "Filter"), ("Menu", "Settings"), ("View", "Switch PC"), ("B", "Quit")],
    &[("A", "Play"), ("Menu", "Settings"), ("B", "Quit")],
    &[("A", "Play"), ("B", "Quit")],
];

const FOOTER_HINTS_KB: [&[(&str, &str)]; 4] = [
    &[
        ("Enter", "Play"),
        ("/", "Search"),
        ("Y", "Quality"),
        ("Tab", "Filter"),
        ("R", "Refresh"),
        ("M", "Settings"),
        ("P", "Switch PC"),
        ("Esc", "Quit"),
    ],
    &[("Enter", "Play"), ("/", "Search"), ("Tab", "Filter"), ("M", "Settings"), ("Esc", "Quit")],
    &[("Enter", "Play"), ("M", "Settings"), ("Esc", "Quit")],
    &[("Enter", "Play"), ("Esc", "Quit")],
];

fn hints_width(hints: &[(&str, &str)], scale: UiScale) -> i32 {
    let n = i32::try_from(hints.len()).unwrap_or(0);
    hints.iter().map(|(k, l)| theme::key_hint_width_scaled(k, l, scale)).sum::<i32>() + scale.px(HINT_GAP) * (n - 1).max(0)
}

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

/// Which games the grid shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LibraryFilter {
    All,
    Recent,
    Running,
}

const FILTERS: [LibraryFilter; 3] = [LibraryFilter::All, LibraryFilter::Recent, LibraryFilter::Running];

impl LibraryFilter {
    fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Recent => "Recent",
            Self::Running => "Running",
        }
    }

    fn index(self) -> usize {
        FILTERS.iter().position(|&f| f == self).unwrap_or(0)
    }

    /// The tab `step` places along, wrapping.
    fn step(self, step: i32) -> Self {
        let n = FILTERS.len() as i32;
        FILTERS[((self.index() as i32 + step).rem_euclid(n)) as usize]
    }
}

/// Indices into `apps` the grid shows under `filter`. The Desktop always comes first, so no tab is ever empty: Recent
/// is the `RECENT_LIMIT` games played last, newest first; Running is what runs on the PC now.
#[cfg(test)]
fn filter_apps(apps: &[LauncherApp], filter: LibraryFilter) -> Vec<usize> {
    filter_apps_with_query(apps, filter, "")
}

fn filter_apps_with_query(apps: &[LauncherApp], filter: LibraryFilter, query: &str) -> Vec<usize> {
    let q = query.trim().to_ascii_lowercase();
    let matches_q = |a: &LauncherApp| q.is_empty() || a.name.to_ascii_lowercase().contains(&q);
    let desktop = apps
        .iter()
        .position(|a| a.app_id == 0 && (q.is_empty() || "desktop".contains(&q)));
    let games = apps
        .iter()
        .enumerate()
        .filter(|(_, a)| a.app_id != 0 && matches_q(a));
    let mut out: Vec<usize> = desktop.into_iter().collect();
    match filter {
        LibraryFilter::All => out.extend(games.map(|(i, _)| i)),
        LibraryFilter::Recent => {
            let mut played: Vec<(usize, u64)> =
                games.filter(|(_, a)| a.last_played > 0).map(|(i, a)| (i, a.last_played)).collect();
            played.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
            out.extend(played.into_iter().take(RECENT_LIMIT).map(|(i, _)| i));
        }
        LibraryFilter::Running => out.extend(games.filter(|(_, a)| a.is_running).map(|(i, _)| i)),
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeaderAction {
    SwitchHost,
    Filter(LibraryFilter),
    Settings,
    Refresh,
    Search,
    Fullscreen,
    Update,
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
            Self::Browser => "Browser client",
            Self::MonitorsOff => "Monitors-off streaming",
        }
    }
}

/// How a host setting reads in the drawer: on, off, or not known yet (no reply, or a host too old to say).
fn host_value_label(state: Option<bool>, pending: bool) -> &'static str {
    match (pending, state) {
        (true, _) => "Switching…",
        (false, Some(true)) => "On",
        (false, Some(false)) => "Off",
        (false, None) => "Checking…",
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
            return (None, ("Still waiting for the PC".into(), false));
        }
        let Some(on) = self.get(setting) else {
            return (Some(SettingsAction::Get), ("Asking the PC for its settings…".into(), false));
        };
        self.pending = Some(setting);
        let verb = if on { "off" } else { "on" };
        (Some(setting.action(!on)), (format!("Turning {} {verb}…", setting.name().to_lowercase()), false))
    }

    /// Takes in what the settings link reports; returns a notice for the toast, if the event deserves one.
    fn apply(&mut self, event: &SettingsEvent) -> Option<Notice> {
        let on_off = |on: bool| if on { "on" } else { "off" };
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
                let reason = if reason.trim().is_empty() { "no reason given" } else { reason.trim() };
                Some((format!("{} not changed: {reason}", setting.name()), true))
            }
            SettingsEvent::NoAnswer(action) => {
                self.pending = None;
                let (setting, _) = HostSetting::of(*action)?;
                Some((format!("{} not changed: no answer (older StreamDeck on the PC?)", setting.name()), true))
            }
        }
    }
}

/// A press of one button with none of `others` held at any time during it, reported on release. The quit chord
/// (LB + RB + Menu + View) can be pressed in any order, and a plain press of View or Menu on its way would otherwise
/// open the PC picker or the settings drawer.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct CleanTap {
    down: bool,
    spoiled: bool,
}

impl CleanTap {
    pub(crate) fn update(&mut self, held: u32, button: u32, others: u32) -> bool {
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

/// Where the top bar and footer go, chosen so nothing overlaps at any window width.
#[derive(Debug, Clone, PartialEq)]
struct ChromeLayout {
    /// `0` when there is no room for the brand's name (the accent bar stays).
    brand_px: u16,
    brand_right: i32,
    /// The Active PC pill; `None` when too narrow to read.
    pc_rect: Option<Rect>,
    filter_rects: [Rect; 3],
    settings_rect: Rect,
    refresh_rect: Rect,
    search_rect: Rect,
    fullscreen_rect: Option<Rect>,
    search_field: Option<Rect>,
    banner: Option<UpdateBanner>,
    hit_slop_y: i32,
    hints: &'static [(&'static str, &'static str)],
    hints_x: i32,
    footer_title_max_w: i32,
    footer_h: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UpdateBanner {
    panel: Rect,
    button: Option<Rect>,
}

fn banner_label(state: &ClientUpdateState) -> Option<&'static str> {
    match state {
        ClientUpdateState::Available { .. } => Some("Update"),
        ClientUpdateState::ReadyToRestart { .. } => Some("Restart"),
        _ => None,
    }
}

fn update_visible(state: &ClientUpdateState) -> bool {
    matches!(state, ClientUpdateState::Available { .. } | ClientUpdateState::Downloading { .. }
        | ClientUpdateState::ReadyToRestart { .. })
}

/// Test layout with the standard library header and footer.
#[cfg(test)]
fn compute_chrome_layout(win_w: u32, win_h: u32, layout: &GridLayout, pc_label: &str) -> ChromeLayout {
    compute_chrome_layout_for(win_w, win_h, layout, pc_label, true, false, &ClientUpdateState::Idle)
}

fn compute_chrome_layout_for(
    win_w: u32,
    win_h: u32,
    layout: &GridLayout,
    pc_label: &str,
    gamepad_hints: bool,
    search_visible: bool,
    update: &ClientUpdateState,
) -> ChromeLayout {
    let w = win_w as i32;
    let h = win_h as i32;
    let scale = layout.scale;
    let px = |n| scale.px(n);
    let left = scale.safe_margin_x;
    let top = scale.safe_margin_y;
    let header_right = w - left - px(HEADER_MARGIN_R);
    let pill_at = |x, width: i32| Rect::new(x, top + px(HEADER_H - theme::PILL_H) / 2, width.max(1) as u32, scale.u32_px(theme::PILL_H as u32));
    let icon_button = |right| Rect::new(right - px(ICON_BUTTON), top + px(HEADER_H - ICON_BUTTON) / 2, scale.u32_px(ICON_BUTTON as u32), scale.u32_px(ICON_BUTTON as u32));

    let refresh_rect = icon_button(header_right);
    let settings_rect = icon_button(refresh_rect.x() - px(10));
    let search_rect = icon_button(settings_rect.x() - px(10));
    let fullscreen_rect = (w - 2 * left >= px(650) && matches!(scale.mode, UiMode::Auto | UiMode::Desktop))
        .then(|| icon_button(search_rect.x() - px(10)));
    let inline_right = fullscreen_rect.unwrap_or(search_rect).x() - px(HEADER_CLEARANCE);
    let stacked = filters_on_second_row(win_w, scale);
    let filter_widths = FILTERS.map(|filter| theme::pill_width_scaled(filter.label(), false, scale));
    let filter_span = filter_widths.iter().sum::<i32>() + px(FILTER_GAP) * 2;
    let mut right = if stacked { (w + filter_span) / 2 } else { inline_right };
    let mut filter_rects = [Rect::new(0, 0, 1, 1); 3];
    for (i, &width) in filter_widths.iter().enumerate().rev() {
        let x = right - width;
        let mut rect = pill_at(x, width);
        if stacked {
            rect.set_y(top + px(HEADER_H - 6));
        }
        filter_rects[i] = rect;
        right = x - px(FILTER_GAP);
    }
    let controls_left = if stacked { inline_right } else { filter_rects[0].x() };

    let brand_x = left + px(BRAND_X);
    let pc_want = theme::pill_width_scaled(pc_label, true, scale);
    let mut chosen = (0u16, brand_x - px(6), None);
    for base_px in [26u16, 22, 0] {
        let brand_px = scale.font_px(base_px);
        let brand_right = if brand_px == 0 { brand_x - px(6) } else { brand_x + measure_text(BRAND_TEXT, brand_px, true).0 };
        let pc_x = brand_right + px(HEADER_CLEARANCE);
        let room = controls_left - px(HEADER_CLEARANCE) - pc_x;
        let pc_rect = (room >= px(PC_PILL_MIN_W)).then(|| pill_at(pc_x, pc_want.min(room)));
        chosen = (brand_px, brand_right, pc_rect);
        if pc_rect.is_some() || (stacked && brand_px > 0 && brand_right < controls_left) {
            break;
        }
    }
    let (brand_px, brand_right, pc_rect) = chosen;

    let mut next_y = library_header_bottom(win_w, scale);
    let search_field = search_visible.then(|| {
        let width = (header_right - left - px(24)).clamp(1, px(540));
        let field = Rect::new((w - width) / 2, next_y + px(2), width as u32, scale.u32_px(36));
        next_y += px(46);
        field
    });
    let banner = update_visible(update).then(|| {
        let panel = Rect::new(left + px(24), next_y + px(3), (header_right - left - px(24)).max(1) as u32, scale.u32_px(48));
        let button = banner_label(update).map(|label| {
            let width = theme::pill_width_scaled(&format!("{label} · U/X"), false, scale) + px(4);
            Rect::new(panel.right() - px(8) - width, panel.y() + px(7), width as u32, scale.u32_px(34))
        });
        UpdateBanner { panel, button }
    });

    let hint_sets = if gamepad_hints { &FOOTER_HINTS } else { &FOOTER_HINTS_KB };
    let mut footer = None;
    for &hints in hint_sets {
        // X is advertised beside the update action while it owns the shortcut.
        if gamepad_hints && banner_label(update).is_some() && hints.iter().any(|&(key, _)| key == "X") {
            continue;
        }
        let hints_x = w - left - hints_width(hints, scale) - px(FOOTER_MARGIN_R);
        let title_max_w = hints_x - px(FOOTER_CLEARANCE) - left - px(FOOTER_TITLE_X);
        footer = Some((hints, hints_x, title_max_w));
        if title_max_w >= px(FOOTER_TITLE_MIN_W) {
            break;
        }
    }
    let (hints, hints_x, title_max_w) = footer.unwrap_or((&[], w, 0));
    ChromeLayout {
        brand_px, brand_right, pc_rect, filter_rects, settings_rect, refresh_rect, search_rect,
        fullscreen_rect, search_field, banner, hit_slop_y: px(PILL_HIT_SLOP_Y), hints, hints_x,
        footer_title_max_w: title_max_w.max(0),
        footer_h: h.saturating_sub(layout.viewport_bottom).max(1) as u32,
    }
}

/// The chrome control under `(x, y)`.
fn header_action_at(chrome: &ChromeLayout, x: i32, y: i32) -> Option<HeaderAction> {
    let hit = |r: Rect| {
        let slop = chrome.hit_slop_y;
        Rect::new(r.x(), r.y() - slop, r.width(), r.height() + (2 * slop) as u32).contains_point((x, y))
    };
    if chrome.banner.and_then(|banner| banner.button).is_some_and(|r| r.contains_point((x, y))) {
        return Some(HeaderAction::Update);
    }
    if hit(chrome.search_rect) || chrome.search_field.is_some_and(|r| r.contains_point((x, y))) {
        return Some(HeaderAction::Search);
    }
    if chrome.fullscreen_rect.is_some_and(hit) {
        return Some(HeaderAction::Fullscreen);
    }
    if hit(chrome.refresh_rect) {
        return Some(HeaderAction::Refresh);
    }
    if hit(chrome.settings_rect) {
        return Some(HeaderAction::Settings);
    }
    if let Some(i) = chrome.filter_rects.iter().position(|r| hit(*r)) {
        return Some(HeaderAction::Filter(FILTERS[i]));
    }
    if chrome.pc_rect.is_some_and(hit) {
        return Some(HeaderAction::SwitchHost);
    }
    None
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
    if total_apps == 0 {
        return 0.0;
    }
    let total_rows = total_apps.div_ceil(layout.cols.max(1)) as i32;
    let content_h = layout.origin_y + total_rows * (layout.card_h + layout.gap_y) + layout.scale.px(16);
    (content_h - layout.viewport_bottom).max(0) as f32
}

/// The scroll offset that brings card `selected` fully into view, moving as little as possible from `current_scroll`.
fn scroll_to_show(selected: usize, layout: &GridLayout, current_scroll: f32, max_scroll: f32) -> f32 {
    let row = i32::try_from(selected / layout.cols.max(1)).unwrap_or(i32::MAX);
    let sel_top = layout
        .origin_y
        .saturating_add(row.saturating_mul(layout.card_h + layout.gap_y));
    let sel_bot = sel_top.saturating_add(layout.card_h);
    let visible_top = layout.viewport_top + layout.scale.px(18);
    let visible_bot = layout.viewport_bottom - layout.scale.px(18);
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
        layout.viewport_top + layout.scale.px(12),
        (layout.viewport_bottom - layout.viewport_top - layout.scale.px(24)).max(layout.scale.px(40)),
    )
}

fn scrollbar_thumb_h(layout: &GridLayout, max_scroll: f32) -> i32 {
    let (_, track_h) = scrollbar_track(layout);
    let track = track_h as f32;
    (track * (track / (track + max_scroll.max(0.0)))).clamp(layout.scale.px(28) as f32, track) as i32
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
    Drawer { start_y: i32, scroll: i32, pressed: Option<DrawerHit>, dragging: bool },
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
        (text, Instant::now(), LIBRARY_NOTICE_TOAST, theme::ACCENT_AMBER)
    } else {
        (text, Instant::now(), Duration::from_secs(2), theme::ACCENT_SKY)
    }
}

// ============================================================================
// The Settings & PC Controls drawer
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DrawerRow {
    Quality,
    Codec,
    Bitrate,
    Pacing,
    Hud,
    UiMode,
    Sharpness,
    Fullscreen,
    AutoUpdate,
    CheckUpdate,
    Browser,
    MonitorsOff,
    SwitchPc,
    Refresh,
}

const DRAWER_ROWS: [DrawerRow; 14] = [
    DrawerRow::Quality,
    DrawerRow::Codec,
    DrawerRow::Bitrate,
    DrawerRow::Pacing,
    DrawerRow::Hud,
    DrawerRow::UiMode,
    DrawerRow::Sharpness,
    DrawerRow::Fullscreen,
    DrawerRow::AutoUpdate,
    DrawerRow::CheckUpdate,
    DrawerRow::Browser,
    DrawerRow::MonitorsOff,
    DrawerRow::SwitchPc,
    DrawerRow::Refresh,
];

impl DrawerRow {
    fn title(self) -> &'static str {
        match self {
            Self::Quality => "Quality Preset",
            Self::Codec => "Video Codec",
            Self::Bitrate => "Max Bitrate",
            Self::Pacing => "Frame Pacing",
            Self::Hud => "Performance HUD",
            Self::UiMode => "UI Scale / Mode",
            Self::Sharpness => "Image Sharpness",
            Self::Fullscreen => "Full Screen",
            Self::AutoUpdate => "Auto-Update",
            Self::CheckUpdate => "Software Update",
            Self::Browser => "Browser / TV Client",
            Self::MonitorsOff => "Monitors-Off Streaming",
            Self::SwitchPc => "Switch or Pair Desktop PC",
            Self::Refresh => "Refresh Library",
        }
    }

    fn icon(self) -> Icon {
        match self {
            Self::Quality => Icon::Resolution,
            Self::Codec => Icon::Chip,
            Self::Bitrate => Icon::Gauge,
            Self::Pacing => Icon::Timer,
            Self::Hud => Icon::Activity,
            Self::UiMode => Icon::Resolution,
            Self::Sharpness => Icon::Sparkles,
            Self::Fullscreen => Icon::Fullscreen,
            Self::AutoUpdate | Self::CheckUpdate => Icon::Download,
            Self::Browser => Icon::Wifi,
            Self::MonitorsOff => Icon::Monitor,
            Self::SwitchPc => Icon::Controller,
            Self::Refresh => Icon::Refresh,
        }
    }

    fn host_setting(self) -> Option<HostSetting> {
        match self {
            Self::Browser => Some(HostSetting::Browser),
            Self::MonitorsOff => Some(HostSetting::MonitorsOff),
            _ => None,
        }
    }
}

const PACING_ORDER: [PacingMode; 3] = [PacingMode::AdaptiveSmooth, PacingMode::UltraLowLag, PacingMode::Vsync];
const HUD_ORDER: [HudMode; 3] = [HudMode::Compact, HudMode::Detailed, HudMode::Off];

fn pacing_name(mode: PacingMode) -> &'static str {
    match mode {
        PacingMode::AdaptiveSmooth => "Adaptive Smooth",
        PacingMode::UltraLowLag => "Ultra Low-Lag",
        PacingMode::Vsync => "VSync",
    }
}

fn hud_name(mode: HudMode) -> &'static str {
    match mode {
        HudMode::Compact => "Compact",
        HudMode::Detailed => "Detailed",
        HudMode::Off => "Off",
    }
}

/// The choices the drawer edits, apart from the host's settings.
#[derive(Debug, Clone, PartialEq)]
struct LauncherPrefs {
    profile: StreamProfile,
    /// `None`: a size or rate that is not one of the presets (from the command line).
    preset_idx: Option<usize>,
    /// The codecs this device decodes in hardware; never empty.
    codecs: Vec<VideoCodec>,
    pacing: PacingMode,
    hud: HudMode,
    ui_mode: UiMode,
    sharpness: Sharpness,
    fullscreen: bool,
    auto_update: bool,
    keep: KeptChoice,
}

/// What activating a drawer row asks of the launcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DrawerEffect {
    Nothing,
    /// A choice changed; persisted ones are saved by the caller.
    Changed(DrawerRow),
    CheckUpdate,
    Host(HostSetting),
    SwitchHost,
    Refresh,
}

/// Turns a held direction into steps: one at once, then a repeat. After `ignore_held` nothing until it is let go, so
/// a stick still held from browsing does not change the setting the drawer opens on.
#[derive(Debug, Default)]
struct DirRepeat {
    held: Option<((i32, i32), Instant, Instant)>,
    ignoring: bool,
}

impl DirRepeat {
    fn update(&mut self, dir: Option<(i32, i32)>, now: Instant) -> Option<(i32, i32)> {
        let Some(d) = dir else {
            *self = Self::default();
            return None;
        };
        if self.ignoring {
            return None;
        }
        match &mut self.held {
            Some((old, pressed_at, last_step)) if *old == d => {
                let due = now.saturating_duration_since(*pressed_at) >= Duration::from_millis(260)
                    && now.saturating_duration_since(*last_step) >= Duration::from_millis(95);
                if due {
                    *last_step = now;
                }
                due.then_some(d)
            }
            _ => {
                self.held = Some((d, now, now));
                Some(d)
            }
        }
    }

    fn ignore_held(&mut self) {
        self.ignoring = true;
    }
}

/// The next index of `n` from `i` by `dir`, wrapping (`dir == 0` steps forward).
fn cycle(i: usize, n: usize, dir: i32) -> usize {
    let step = if dir < 0 { -1 } else { 1 };
    (i as i32 + step).rem_euclid(n.max(1) as i32) as usize
}

fn bitrate_step_idx(kbps: u32) -> usize {
    BITRATE_STEPS_MBPS
        .iter()
        .enumerate()
        .min_by_key(|(_, m)| (i64::from(**m) * 1000 - i64::from(kbps)).abs())
        .map_or(0, |(i, _)| i)
}

impl LauncherPrefs {
    /// `activate` for a row pressed in the drawer: a quality or codec picked there is kept for this PC.
    fn activate_in_drawer(&mut self, row: DrawerRow, dir: i32) -> DrawerEffect {
        let effect = self.activate(row, dir);
        match effect {
            DrawerEffect::Changed(DrawerRow::Quality) => {
                self.keep.quality = Some((self.profile.width, self.profile.height, self.profile.fps));
            }
            DrawerEffect::Changed(DrawerRow::Codec) => self.keep.codec = Some(self.profile.codec),
            _ => {}
        }
        effect
    }

    /// `dir` is -1 (left), +1 (right) or 0 (press: forward, wrapping). Left and right step a bitrate without
    /// wrapping; actions (switch PC, refresh) happen only on a press.
    fn activate(&mut self, row: DrawerRow, dir: i32) -> DrawerEffect {
        match row {
            DrawerRow::Quality => {
                let n = QUALITY_PRESETS.len();
                let next = self.preset_idx.map_or(if dir < 0 { n - 1 } else { 0 }, |i| cycle(i, n, dir));
                self.preset_idx = Some(next);
                if let Some(&(w, h, fps, _)) = QUALITY_PRESETS.get(next) {
                    (self.profile.width, self.profile.height, self.profile.fps) = (w, h, fps);
                }
                DrawerEffect::Changed(row)
            }
            DrawerRow::Codec => {
                if self.codecs.len() < 2 {
                    return DrawerEffect::Nothing;
                }
                let cur = self.codecs.iter().position(|&c| c == self.profile.codec).unwrap_or(0);
                self.profile.codec = self.codecs[cycle(cur, self.codecs.len(), dir)];
                DrawerEffect::Changed(row)
            }
            DrawerRow::Bitrate => {
                let cur = bitrate_step_idx(self.profile.max_bitrate_kbps);
                let next = match dir {
                    0 => cycle(cur, BITRATE_STEPS_MBPS.len(), 0),
                    d if d < 0 => cur.saturating_sub(1),
                    _ => (cur + 1).min(BITRATE_STEPS_MBPS.len() - 1),
                };
                let kbps = BITRATE_STEPS_MBPS[next] * 1000;
                if kbps == self.profile.max_bitrate_kbps {
                    return DrawerEffect::Nothing;
                }
                self.profile.max_bitrate_kbps = kbps;
                DrawerEffect::Changed(row)
            }
            DrawerRow::Pacing => {
                let cur = PACING_ORDER.iter().position(|&m| m == self.pacing).unwrap_or(0);
                self.pacing = PACING_ORDER[cycle(cur, PACING_ORDER.len(), dir)];
                DrawerEffect::Changed(row)
            }
            DrawerRow::Hud => {
                let cur = HUD_ORDER.iter().position(|&m| m == self.hud).unwrap_or(0);
                self.hud = HUD_ORDER[cycle(cur, HUD_ORDER.len(), dir)];
                DrawerEffect::Changed(row)
            }
            DrawerRow::UiMode => {
                self.ui_mode = self.ui_mode.next();
                if dir < 0 {
                    self.ui_mode = self.ui_mode.next().next();
                }
                DrawerEffect::Changed(row)
            }
            DrawerRow::Sharpness => {
                let current = Sharpness::ALL.iter().position(|&value| value == self.sharpness).unwrap_or(0);
                self.sharpness = Sharpness::ALL[cycle(current, Sharpness::ALL.len(), dir)];
                DrawerEffect::Changed(row)
            }
            DrawerRow::Fullscreen | DrawerRow::AutoUpdate => {
                let value = if row == DrawerRow::Fullscreen { &mut self.fullscreen } else { &mut self.auto_update };
                *value = match dir {
                    0 => !*value,
                    d => d > 0,
                };
                DrawerEffect::Changed(row)
            }
            DrawerRow::CheckUpdate if dir == 0 => DrawerEffect::CheckUpdate,
            DrawerRow::CheckUpdate => DrawerEffect::Nothing,
            DrawerRow::Browser | DrawerRow::MonitorsOff => {
                row.host_setting().map_or(DrawerEffect::Nothing, DrawerEffect::Host)
            }
            DrawerRow::SwitchPc if dir == 0 => DrawerEffect::SwitchHost,
            DrawerRow::Refresh if dir == 0 => DrawerEffect::Refresh,
            DrawerRow::SwitchPc | DrawerRow::Refresh => DrawerEffect::Nothing,
        }
    }

    /// What `row` shows on its right.
    fn value(&self, row: DrawerRow, host: &HostSettings) -> String {
        match row {
            DrawerRow::Quality => self
                .preset_idx
                .and_then(|i| QUALITY_PRESETS.get(i))
                .map_or_else(|| format!("{}p · {} Hz", self.profile.height, self.profile.fps), |p| p.3.to_string()),
            DrawerRow::Codec => self.profile.codec.name().to_string(),
            DrawerRow::Bitrate => format!("{} Mbps", self.profile.max_bitrate_kbps / 1000),
            DrawerRow::Pacing => pacing_name(self.pacing).to_string(),
            DrawerRow::Hud => hud_name(self.hud).to_string(),
            DrawerRow::UiMode => self.ui_mode.label().to_string(),
            DrawerRow::Sharpness => self.sharpness.label().to_string(),
            DrawerRow::Fullscreen | DrawerRow::AutoUpdate | DrawerRow::CheckUpdate => String::new(),
            DrawerRow::Browser | DrawerRow::MonitorsOff => {
                let setting = row.host_setting().unwrap_or(HostSetting::Browser);
                host_value_label(host.get(setting), host.pending == Some(setting)).to_string()
            }
            DrawerRow::SwitchPc | DrawerRow::Refresh => String::new(),
        }
    }
}

/// The drawer: open or not, its focused row, and how far it has slid in (0..=1).
#[derive(Debug, Clone, Copy, PartialEq)]
struct Drawer {
    open: bool,
    focus: usize,
    anim: f32,
    scroll: i32,
}

impl Drawer {
    fn closed() -> Self {
        Self { open: false, focus: 0, anim: 0.0, scroll: 0 }
    }

    fn toggle(&mut self) {
        self.open = !self.open;
    }

    /// Moves the focus by `dy` rows, stopping at the ends.
    fn move_focus(&mut self, dy: i32) {
        self.focus = (self.focus as i32 + dy).clamp(0, DRAWER_ROWS.len() as i32 - 1) as usize;
    }

    /// Advances the slide by one frame; whether it is still moving.
    fn animate(&mut self) -> bool {
        let target = if self.open { 1.0 } else { 0.0 };
        let gap = target - self.anim;
        if gap.abs() < 0.01 {
            self.anim = target;
            return false;
        }
        self.anim += gap * 0.32;
        true
    }

    fn visible(&self) -> bool {
        self.open || self.anim > 0.0
    }
}

/// The drawer panel at its open position, its section headers, and its rows.
#[derive(Debug, Clone, PartialEq)]
struct DrawerLayout {
    panel: Rect,
    close: Rect,
    section_labels: Vec<(i32, &'static str)>,
    rows: Vec<Rect>,
    viewport: Rect,
    max_scroll: i32,
    show_hint_bar: bool,
    header_h: i32,
}

const DRAWER_HEADER_H: i32 = 68;
const DRAWER_SECTION_H: i32 = 22;
const DRAWER_SECTION_GAP: i32 = 8;
const DRAWER_HINT_BAR_H: i32 = 34;

fn drawer_section_start(i: usize) -> Option<&'static str> {
    match DRAWER_ROWS[i] {
        DrawerRow::Quality => Some("STREAM"),
        DrawerRow::UiMode => Some("DEVICE"),
        DrawerRow::Browser => Some("HOST PC"),
        DrawerRow::SwitchPc => Some("ACTIONS"),
        _ => None,
    }
}

#[cfg(test)]
fn drawer_layout(win_w: u32, win_h: u32) -> DrawerLayout {
    scaled_drawer_layout(win_w, win_h, UiScale::compute(win_w, win_h, UiMode::Auto))
}

fn scaled_drawer_layout(win_w: u32, win_h: u32, scale: UiScale) -> DrawerLayout {
    let w = win_w as i32;
    let h = win_h as i32;
    let px = |n| scale.px(n);
    let side = scale.safe_margin_x;
    let top = scale.safe_margin_y;
    let panel_w = (w * 36 / 100).clamp(px(340), px(460)).min(w - 2 * side - px(24)).max(1);
    let panel = Rect::new(w - side - panel_w, top, panel_w as u32, (h - 2 * top).max(1) as u32);
    let header_h = px(DRAWER_HEADER_H);
    let close = Rect::new(panel.right() - px(20 + ICON_BUTTON), top + (header_h - px(ICON_BUTTON)) / 2,
        px(ICON_BUTTON) as u32, px(ICON_BUTTON) as u32);
    let show_hint_bar = panel.height() as i32 >= px(460);
    let bottom = panel.bottom() - if show_hint_bar { px(DRAWER_HINT_BAR_H) } else { px(8) };
    let mut y = top + header_h;
    let viewport = Rect::new(panel.x(), y, panel.width(), (bottom - y).max(1) as u32);
    let mut section_labels = Vec::new();
    let mut rows = Vec::with_capacity(DRAWER_ROWS.len());
    for i in 0..DRAWER_ROWS.len() {
        if let Some(title) = drawer_section_start(i) {
            if i > 0 {
                y += px(DRAWER_SECTION_GAP);
            }
            section_labels.push((y, title));
            y += px(DRAWER_SECTION_H);
        }
        rows.push(Rect::new(panel.x() + px(12), y, (panel_w - px(24)).max(1) as u32, px(46) as u32));
        y += px(46) + px(4);
    }
    let max_scroll = (y + px(4) - viewport.bottom()).max(0);
    DrawerLayout { panel, close, section_labels, rows, viewport, max_scroll, show_hint_bar, header_h }
}

impl DrawerLayout {
    fn scroll_to_row(&self, row: usize, scroll: i32) -> i32 {
        let rect = self.rows[row];
        scroll.max(rect.bottom() - self.viewport.bottom()).min(rect.y() - self.viewport.y())
            .clamp(0, self.max_scroll)
    }
}

/// How far right the drawer is drawn for slide progress `anim`, eased.
fn drawer_offset(layout: &DrawerLayout, anim: f32) -> i32 {
    let t = anim.clamp(0.0, 1.0);
    let eased = 1.0 - (1.0 - t).powi(3);
    ((1.0 - eased) * layout.panel.width() as f32).round() as i32
}

/// What a click at `(x, y)` does with the drawer open (fully or sliding): a row, the close button, or (outside the
/// panel) closing it. `None` for a click on the panel between rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DrawerHit {
    Row(usize),
    Close,
}

fn drawer_hit(layout: &DrawerLayout, offset: i32, scroll: i32, x: i32, y: i32) -> Option<DrawerHit> {
    let x = x - offset;
    if !layout.panel.contains_point((x, y)) || layout.close.contains_point((x, y)) {
        return Some(DrawerHit::Close);
    }
    if !layout.viewport.contains_point((x, y)) {
        return None;
    }
    layout.rows.iter().position(|r| r.contains_point((x, y + scroll))).map(DrawerHit::Row)
}

#[allow(clippy::too_many_arguments)]
fn draw_drawer(
    canvas: &mut Canvas<Window>,
    fonts: &mut FontCache<'_>,
    icons: &mut theme::IconCache<'_>,
    drawer: &Drawer,
    prefs: &LauncherPrefs,
    host: &HostSettings,
    host_name: &str,
    update: &ClientUpdateState,
    scale: UiScale,
    hovered: Option<DrawerHit>,
    gamepad_hints: bool,
) {
    let (w, h) = canvas.output_size().unwrap_or((1280, 800));
    let l = scaled_drawer_layout(w, h, scale);
    let scroll = drawer.scroll.min(l.max_scroll);
    let off = drawer_offset(&l, drawer.anim);
    let px = |n| scale.px(n);
    let shift = |mut r: Rect| { r.offset(off, 0); r };
    canvas.set_blend_mode(BlendMode::Blend);
    canvas.set_draw_color(Color::RGBA(0, 0, 0, (170.0 * drawer.anim.clamp(0.0, 1.0)) as u8));
    let _ = canvas.fill_rect(Rect::new(0, 0, w, h));
    let panel = shift(l.panel);
    theme::fill_vertical_gradient(canvas, panel, Color::RGB(16, 22, 34), theme::BG_BASE);
    theme::draw_rounded_rect(canvas, panel, 0, theme::BORDER_CONTROL);
    let title_px = scale.font_px(22);
    let (_, th) = measure_text("Settings", title_px, true);
    fonts.draw_text(canvas, panel.x() + px(24), panel.y() + (l.header_h - th) / 2 - px(8),
        "Settings", title_px, true, theme::TEXT_PRIMARY);
    let sub = format!("Streaming from {host_name}");
    fonts.draw_text_truncated(canvas, panel.x() + px(24), panel.y() + l.header_h / 2 + px(6),
        &sub, scale.font_px(13), false, panel.width() as i32 - px(100), theme::TEXT_MUTED);
    theme::draw_icon_button(canvas, icons, shift(l.close), Icon::Close, false, hovered == Some(DrawerHit::Close));
    canvas.set_clip_rect(Some(shift(l.viewport)));
    for &(sy, label) in &l.section_labels {
        fonts.draw_text(canvas, panel.x() + px(22), sy + px(4) - scroll, label, scale.font_px(11), true, theme::TEXT_MUTED);
    }
    for (i, (&row, &rect)) in DRAWER_ROWS.iter().zip(&l.rows).enumerate() {
        let mut r = shift(rect);
        r.offset(0, -scroll);
        if !r.has_intersection(shift(l.viewport)) {
            continue;
        }
        let focused = drawer.focus == i;
        let hover = hovered == Some(DrawerHit::Row(i));
        if focused || hover {
            let fill = if focused { Color::RGBA(56, 189, 248, 36) } else { Color::RGBA(255, 255, 255, 14) };
            theme::fill_rounded_rect(canvas, r, px(12), fill);
            if focused {
                theme::draw_rounded_stroke(canvas, r, px(12), 1.5 * scale.scale, theme::BORDER_FOCUS);
            }
        }
        let mid = r.center().y();
        let action_row = matches!(row, DrawerRow::SwitchPc | DrawerRow::Refresh | DrawerRow::CheckUpdate);
        let icon_color = if focused || action_row { theme::ACCENT_SKY } else { theme::TEXT_SECONDARY };
        theme::draw_icon(canvas, icons, row.icon(), r.x() + px(22), mid, px(19), icon_color);
        let title_px = scale.font_px(15);
        let value_px = scale.font_px(14);
        let (_, tth) = measure_text(row.title(), title_px, true);
        let value = if row == DrawerRow::CheckUpdate { update.action_label() } else { prefs.value(row, host) };
        let toggle = match row {
            DrawerRow::AutoUpdate => Some(Some(prefs.auto_update)),
            DrawerRow::Fullscreen => Some(Some(prefs.fullscreen)),
            _ => row.host_setting().map(|setting| {
                if host.pending == Some(setting) { None } else { host.get(setting) }
            }),
        };
        let (vw, vh) = measure_text(&value, value_px, false);
        let value_w = vw.min(r.width() as i32 / 2 - px(24)).max(0);
        let right_w = if toggle.is_some() { px(theme::TOGGLE_W + 12) } else { value_w + px(46) };
        let title_w = r.width() as i32 - px(50) - right_w;
        fonts.draw_text_truncated(canvas, r.x() + px(44), mid - tth / 2, row.title(), title_px, true, title_w, theme::TEXT_PRIMARY);
        if let Some(on) = toggle {
            theme::draw_toggle_switch_scaled(canvas, r.right() - px(12 + theme::TOGGLE_W),
                mid - px(theme::TOGGLE_H) / 2, on, false, scale);
        } else {
            let vx = r.right() - px(32) - value_w;
            if !action_row {
                theme::draw_icon(canvas, icons, Icon::ArrowLeft, vx - px(12), mid, px(13), theme::TEXT_MUTED);
            }
            fonts.draw_text_truncated(canvas, vx, mid - vh / 2, &value, value_px, false, value_w, theme::ACCENT_SKY);
            theme::draw_icon(canvas, icons, Icon::ArrowRight, r.right() - px(18), mid, px(13), theme::TEXT_MUTED);
        }
    }
    if l.max_scroll > 0 {
        let track = shift(l.viewport);
        let track_h = track.height() as i32;
        let thumb_h = (track_h * track_h / (track_h + l.max_scroll)).max(px(24)).min(track_h);
        let y = track.y() + (track_h - thumb_h) * scroll / l.max_scroll;
        theme::fill_rounded_rect(canvas, Rect::new(track.right() - px(6), y, px(3) as u32, thumb_h as u32),
            px(2), theme::TEXT_MUTED);
    }
    canvas.set_clip_rect(None);
    if l.show_hint_bar {
        let bar_y = panel.bottom() - px(DRAWER_HINT_BAR_H);
        canvas.set_draw_color(theme::BORDER_SUBTLE);
        let _ = canvas.fill_rect(Rect::new(panel.x() + px(16), bar_y, panel.width().saturating_sub(scale.u32_px(32)), 1));
        let hint = if gamepad_hints { "A / D-Pad Change  ·  B Close" } else { "Enter / Arrows Change  ·  Esc Close" };
        let font = scale.font_px(12);
        let (_, hh) = measure_text(hint, font, false);
        fonts.draw_text_truncated(canvas, panel.x() + px(22), bar_y + (px(DRAWER_HINT_BAR_H) - hh) / 2,
            hint, font, false, panel.width() as i32 - px(44), theme::TEXT_MUTED);
    }

}

fn draw_update_banner(
    canvas: &mut Canvas<Window>,
    fonts: &mut FontCache<'_>,
    icons: &mut theme::IconCache<'_>,
    banner: UpdateBanner,
    state: &ClientUpdateState,
    scale: UiScale,
    focused: bool,
) {
    let panel = banner.panel;
    let radius = scale.px(14);
    theme::draw_glass_panel(canvas, panel, radius);
    let center = panel.center().y();
    theme::draw_icon(canvas, icons, Icon::Download, panel.x() + scale.px(24), center, scale.px(20), theme::ACCENT_SKY);
    let detail = match state {
        ClientUpdateState::Available { version, source, .. } => format!("Update v{version} available · {}", source.label()),
        ClientUpdateState::Downloading { version, source } => format!("Downloading v{version}… · {}", source.label()),
        ClientUpdateState::ReadyToRestart { version, source } => format!("v{version} installed · {}", source.label()),
        _ => return,
    };
    let x = panel.x() + scale.px(44);
    let font = scale.font_px(15);
    let (_, height) = measure_text(&detail, font, true);
    let mut right = panel.right() - scale.px(12);
    if let Some(button) = banner.button
        && let Some(label) = banner_label(state)
    {
        let label = format!("{label} · U/X");
        theme::draw_pill_scaled(canvas, fonts, button, &label, theme::ACCENT_SKY, false, PillStyle::Active, focused, scale);
        right = button.x() - scale.px(12);
    }
    fonts.draw_text_truncated(canvas, x, center - height / 2, &detail, font, true, right - x, theme::TEXT_PRIMARY);
}

/// Interactive Steam Deck game launcher (Desktop + installed Steam games sorted by Last Played) with filter tabs and
/// the Settings & PC Controls drawer. `library_notice`, when given, is shown as an amber notice on entry (e.g. the
/// Steam library could not be loaded).
#[allow(clippy::too_many_arguments)]
pub fn run_launcher(
    app: &mut SdlApp,
    update_host: Option<HostUpdateCtx>,
    peer: SocketAddr,
    probe_rtt: Duration,
    psk: &str,
    host_id: Option<&str>,
    catalog: &LauncherAppList,
    profile: StreamProfile,
    initial_selected_app_id: Option<u32>,
    library_notice: Option<&str>,
) -> Result<LauncherExit> {
    let path_label = net::classify_path(peer);
    let rtt_ms = probe_rtt.as_secs_f32() * 1000.0;
    let pc_label = format!("{} · {} {:.1} ms", catalog.host_name, path_label, rtt_ms);
    let conn_accent = if rtt_ms < 8.0 {
        theme::ACCENT_EMERALD
    } else if rtt_ms < 30.0 {
        theme::ACCENT_SKY
    } else {
        theme::ACCENT_AMBER
    };

    // The host's settings, read at once on a thread of their own; unknown until the host answers (an older one never does).
    let settings_link = net::spawn_settings_link(peer, psk.to_string());
    let mut host = HostSettings::default();

    let texture_creator = app.canvas.texture_creator();
    let mut cover_textures: HashMap<u32, Texture<'_>> = HashMap::new();
    let mut fonts = FontCache::new(&texture_creator);
    let mut icons = theme::IconCache::new(&texture_creator);
    let text_input = app.sdl.video().ok().map(|v| v.text_input());
    let mut typing = false;

    let mut filter = LibraryFilter::All;
    let mut search_active = false;
    let mut search_query = String::new();
    let mut last_input_gamepad = !app.controllers.is_empty();
    let mut view = filter_apps_with_query(&catalog.apps, filter, &search_query);
    let mut selected: usize = initial_selected_app_id
        .and_then(|aid| view.iter().position(|&i| catalog.apps.get(i).is_some_and(|a| a.app_id == aid)))
        .unwrap_or(0);

    // Scroll the initially selected game card into view (e.g., when returning from a game further down the grid).
    let mut last_size = app.canvas.output_size().unwrap_or((1280, 800));
    let mut update_state = app.updater.state();
    let mut last_layout = grid_layout(last_size.0, last_size.1, app.ui_scale(last_size.0, last_size.1),
        false, update_visible(&update_state));
    let init_scroll = if view.is_empty() {
        0.0
    } else {
        scroll_to_show(selected, &last_layout, 0.0, max_scroll_for(view.len(), &last_layout))
    };
    let mut scroll_y: f32 = init_scroll;
    let mut target_scroll_y: f32 = init_scroll;

    // Start background cover-art loader (disk cache hits appear instantly; misses stream over UDP!)
    let cover_stop = Arc::new(AtomicBool::new(false));
    let cover_ids: Vec<u32> = catalog
        .apps
        .iter()
        .filter(|a| a.app_id != 0 && a.has_cover)
        .map(|a| a.app_id)
        .collect();
    let covers = net::spawn_cover_fetcher(
        peer, psk.to_string(), host_id, cover_ids,
        cover_priority(&catalog.apps, &view, selected, &last_layout, scroll_y),
        Arc::clone(&cover_stop),
    );

    // Build list of hardware-supported codecs on this device so the drawer only cycles working codecs!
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
    let mut prefs = LauncherPrefs {
        profile,
        preset_idx: QUALITY_PRESETS
            .iter()
            .position(|&(w, h, f, _)| w == profile.width && h == profile.height && f == profile.fps),
        codecs: supported_codecs,
        pacing: app.settings.pacing.as_deref().and_then(PacingMode::from_tag).unwrap_or(PacingMode::AdaptiveSmooth),
        hud: app.settings.hud.as_deref().and_then(HudMode::from_label).unwrap_or(HudMode::Compact),
        ui_mode: last_layout.scale.mode,
        sharpness: app.settings.sharpness.as_deref().and_then(Sharpness::from_tag).unwrap_or_default(),
        fullscreen: app.fullscreen(),
        auto_update: app.settings.auto_update.unwrap_or(false),
        keep: KeptChoice::default(),
    };
    let mut drawer = Drawer::closed();
    let mut banner_focused = false;

    let update_error = match &update_state {
        ClientUpdateState::Error(error) => Some(error.as_str()),
        _ => None,
    };
    let mut toast = library_notice.or(update_error).map(|msg| {
        (msg.to_string(), Instant::now(), LIBRARY_NOTICE_TOAST, theme::ACCENT_AMBER)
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
    let mut dir_repeat = DirRepeat::default();
    let mut a_armed = !wait_release;
    let mut b_armed = !wait_release;
    let mut x_armed = !wait_release;
    let mut y_armed = !wait_release;
    let mut shoulder_armed = !wait_release;
    let mut view_tap = CleanTap::default();
    let mut menu_tap = CleanTap::default();
    let mut last_click: Option<(usize, Instant)> = None;
    let mut last_gp_buttons: u32 = 0;

    // Pointer state, all in canvas pixels.
    let mut drag = DragState::None;
    let mut last_pointer: Option<(i32, i32)> = None;
    let mut hovered_card: Option<usize> = None;
    let mut hovered_action: Option<HeaderAction> = None;
    let mut hovered_drawer: Option<DrawerHit> = None;
    let mut scrollbar_hot = false;

    let mut needs_redraw = true;

    let outcome = loop {
        // Upload any newly decoded cover art textures (non-blocking, up to 3 per frame for silky 60+ fps!)
        for _ in 0..3 {
            match covers.decoded.try_recv() {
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
        let current_update = app.updater.state();
        if current_update != update_state {
            if let ClientUpdateState::Error(error) = &current_update {
                toast = Some(settings_toast(error.clone(), true));
            }
            update_state = current_update;
            banner_focused &= banner_label(&update_state).is_some();
            needs_redraw = true;
        }
        let scale = app.ui_scale(win_w, win_h);
        let px = |n| scale.px(n);
        let search_visible = search_active || !search_query.is_empty();
        let layout = grid_layout(win_w, win_h, scale, search_visible, update_visible(&update_state));
        let total_apps = view.len();
        let max_scroll = max_scroll_for(total_apps, &layout);
        let thumb_h = scrollbar_thumb_h(&layout, max_scroll);
        let chrome = compute_chrome_layout_for(win_w, win_h, &layout, &pc_label, last_input_gamepad, search_visible, &update_state);
        let dlayout = scaled_drawer_layout(win_w, win_h, scale);
        drawer.scroll = drawer.scroll.min(dlayout.max_scroll);
        let doffset = drawer_offset(&dlayout, drawer.anim);

        // After a resize the grid reflows: keep the selected card in view.
        if (win_w, win_h) != last_size || layout != last_layout {
            needs_redraw = true;
            if drawer.open && (win_w, win_h) != last_size {
                drawer.scroll = dlayout.scroll_to_row(drawer.focus, drawer.scroll);
            }
            if layout != last_layout && total_apps > 0 {
                target_scroll_y = scroll_to_show(selected, &layout, target_scroll_y.min(max_scroll), max_scroll);
                scroll_y = target_scroll_y;
            }
            last_size = (win_w, win_h);
            last_layout = layout;
        }

        let prev_selected = selected;
        let mut move_delta: Option<(i32, i32)> = None;
        let mut jump_to: Option<usize> = None;
        let mut tapped_card: Option<usize> = None;
        let mut trigger_launch = false;
        let mut trigger_refresh = false;
        let mut trigger_switch_host = false;
        let mut trigger_drawer = false;
        let mut close_drawer = false;
        let mut drawer_press: Option<(usize, i32)> = None;
        let mut quick_row: Option<DrawerRow> = None;
        let mut set_filter: Option<LibraryFilter> = None;
        let mut trigger_quit = false;
        let mut trigger_update = false;
        let mut trigger_fullscreen = false;
        let in_viewport = |y: i32| (layout.viewport_top..=layout.viewport_bottom).contains(&y);
        let on_scrollbar = |x: i32, y: i32| {
            max_scroll > 1.0 && in_viewport(y) && x >= win_w as i32 - scale.safe_margin_x - px(SCROLLBAR_HIT_W)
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
                Event::TextInput { text, .. } if search_active && !drawer.open => {
                    let prev = search_query.len();
                    for ch in text.chars().filter(|c| !c.is_control()) {
                        if search_query.chars().count() < 48 {
                            search_query.push(ch);
                        }
                    }
                    if search_query.len() != prev {
                        view = filter_apps_with_query(&catalog.apps, filter, &search_query);
                        selected = 0;
                        target_scroll_y = 0.0;
                        scroll_y = 0.0;
                        needs_redraw = true;
                    }
                }
                Event::KeyDown {
                    scancode: Some(sc),
                    keymod,
                    repeat,
                    ..
                } => {
                    last_input_gamepad = false;
                    let ctrl = keymod.intersects(Mod::LCTRLMOD | Mod::RCTRLMOD);
                    let shift = keymod.intersects(Mod::LSHIFTMOD | Mod::RSHIFTMOD);
                    if sc == Scancode::Q && ctrl && shift {
                        trigger_quit = true;
                    } else if search_active && !drawer.open {
                        match sc {
                            Scancode::Escape => {
                                search_active = false;
                                if !search_query.is_empty() {
                                    search_query.clear();
                                    view = filter_apps_with_query(&catalog.apps, filter, &search_query);
                                    selected = 0;
                                    target_scroll_y = 0.0;
                                    scroll_y = 0.0;
                                }
                                needs_redraw = true;
                            }
                            Scancode::Backspace => {
                                if search_query.pop().is_some() {
                                    view = filter_apps_with_query(&catalog.apps, filter, &search_query);
                                    selected = 0;
                                    target_scroll_y = 0.0;
                                    scroll_y = 0.0;
                                    needs_redraw = true;
                                }
                            }
                            Scancode::Return | Scancode::KpEnter if !repeat => {
                                search_active = false;
                                needs_redraw = true;
                            }
                            Scancode::Left => move_delta = Some((-1, 0)),
                            Scancode::Right => move_delta = Some((1, 0)),
                            Scancode::Up => move_delta = Some((0, -1)),
                            Scancode::Down => move_delta = Some((0, 1)),
                            _ => {}
                        }
                    } else if drawer.open {
                        match sc {
                            Scancode::Up | Scancode::W => move_delta = Some((0, -1)),
                            Scancode::Down | Scancode::S => move_delta = Some((0, 1)),
                            Scancode::Left | Scancode::A => move_delta = Some((-1, 0)),
                            Scancode::Right | Scancode::D => move_delta = Some((1, 0)),
                            _ if repeat => {}
                            Scancode::Return | Scancode::KpEnter | Scancode::Space => {
                                drawer_press = Some((drawer.focus, 0));
                            }
                            Scancode::Escape | Scancode::M | Scancode::F2 => close_drawer = true,
                            _ => {}
                        }
                    } else {
                        match sc {
                            // Navigation may auto-repeat while held; actions fire once per press.
                            Scancode::Left | Scancode::A => move_delta = Some((-1, 0)),
                            Scancode::Right | Scancode::D => move_delta = Some((1, 0)),
                            Scancode::Up | Scancode::W => move_delta = Some((0, -1)),
                            Scancode::Down | Scancode::S => move_delta = Some((0, 1)),
                            Scancode::PageUp => move_delta = Some((0, -PAGE_ROWS)),
                            Scancode::PageDown => move_delta = Some((0, PAGE_ROWS)),
                            _ if repeat => {}
                            Scancode::Slash => {
                                search_active = true;
                                needs_redraw = true;
                            }
                            Scancode::F if ctrl => {
                                search_active = true;
                                needs_redraw = true;
                            }
                            Scancode::Home => jump_to = Some(0),
                            Scancode::End => jump_to = Some(total_apps.saturating_sub(1)),
                            Scancode::Return | Scancode::KpEnter | Scancode::Space => trigger_launch = true,
                            Scancode::R | Scancode::F5 => trigger_refresh = true,
                            Scancode::F11 => trigger_fullscreen = true,
                            Scancode::U if banner_label(&update_state).is_some() => trigger_update = true,
                            Scancode::Y => quick_row = Some(DrawerRow::Quality),
                            Scancode::C => quick_row = Some(DrawerRow::Codec),
                            Scancode::Tab => set_filter = Some(filter.step(if shift { -1 } else { 1 })),
                            Scancode::Num1 => set_filter = Some(LibraryFilter::All),
                            Scancode::Num2 => set_filter = Some(LibraryFilter::Recent),
                            Scancode::Num3 => set_filter = Some(LibraryFilter::Running),
                            Scancode::M | Scancode::F2 => trigger_drawer = true,
                            Scancode::P => trigger_switch_host = true,
                            Scancode::Escape => {
                                if !search_query.is_empty() {
                                    search_query.clear();
                                    view = filter_apps_with_query(&catalog.apps, filter, &search_query);
                                    selected = 0;
                                    needs_redraw = true;
                                } else {
                                    trigger_quit = true;
                                }
                            }
                            _ => {}
                        }
                    }
                }
                Event::MouseWheel { y, direction, .. } if drawer.open => {
                    let wheel_y = i32::from(normalize_wheel_y(y, direction == MouseWheelDirection::Flipped));
                    drawer.scroll = (drawer.scroll - wheel_y * px(84)).clamp(0, dlayout.max_scroll);
                    needs_redraw = true;
                }
                Event::MouseWheel { y, direction, .. } => {
                    let wheel_y = normalize_wheel_y(y, direction == MouseWheelDirection::Flipped);
                    target_scroll_y = (target_scroll_y - f32::from(wheel_y) * px(90) as f32).clamp(0.0, max_scroll);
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
                            if !*dragging && y.saturating_sub(*start_y).saturating_abs() >= px(DRAG_THRESHOLD_PX) {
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
                        DragState::Drawer { start_y, scroll, dragging, .. } => {
                            let dy = y - *start_y;
                            *dragging |= dy.abs() >= px(DRAG_THRESHOLD_PX);
                            if *dragging {
                                drawer.scroll = (*scroll - dy).clamp(0, dlayout.max_scroll);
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
                    if drawer.open {
                        drag = DragState::Drawer {
                            start_y: y,
                            scroll: drawer.scroll,
                            pressed: drawer_hit(&dlayout, doffset, drawer.scroll, x, y),
                            dragging: false,
                        };
                    } else if y < layout.viewport_top {
                        match header_action_at(&chrome, x, y) {
                            Some(HeaderAction::Refresh) => trigger_refresh = true,
                            Some(HeaderAction::Settings) => trigger_drawer = true,
                            Some(HeaderAction::SwitchHost) => trigger_switch_host = true,
                            Some(HeaderAction::Filter(f)) => set_filter = Some(f),
                            Some(HeaderAction::Search) => search_active = true,
                            Some(HeaderAction::Fullscreen) => trigger_fullscreen = true,
                            Some(HeaderAction::Update) => trigger_update = true,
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
                    if let DragState::Drawer { pressed: Some(pressed), dragging: false, .. } = drag
                        && drawer_hit(&dlayout, doffset, drawer.scroll, x, y) == Some(pressed)
                    {
                        match pressed {
                            DrawerHit::Close => close_drawer = true,
                            DrawerHit::Row(i) => drawer_press = Some((i, 0)),
                        }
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
                if gp.buttons != 0 {
                    last_input_gamepad = true;
                }
                needs_redraw = true;
            }
            let lb_rb = buttons::LB | buttons::RB;
            if (gp.buttons & (lb_rb | buttons::START | buttons::BACK))
                == (lb_rb | buttons::START | buttons::BACK)
            {
                trigger_quit = true;
            }

            // View = Switch PC, Menu = Settings drawer: on release, and only pressed on their own. Followed every
            // frame, so a press that began while waiting for buttons to be let go is never taken for a tap.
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
                    shoulder_armed = true;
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
                    (true, false) if !drawer.open => Some((0, -PAGE_ROWS)),
                    (false, true) if !drawer.open => Some((0, PAGE_ROWS)),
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

                if let Some(step) = dir_repeat.update(cur_dir, Instant::now()) {
                    move_delta = Some(step);
                }

                // A = Launch (or the focused drawer row)
                if (gp.buttons & buttons::A) != 0 {
                    if a_armed {
                        a_armed = false;
                        if drawer.open {
                            drawer_press = Some((drawer.focus, 0));
                        } else {
                            trigger_launch = true;
                        }
                    }
                } else {
                    a_armed = true;
                }

                // B = Quit (or close the drawer)
                if (gp.buttons & buttons::B) != 0 {
                    if b_armed {
                        b_armed = false;
                        if drawer.open {
                            close_drawer = true;
                        } else {
                            trigger_quit = true;
                        }
                    }
                } else {
                    b_armed = true;
                }

                // X = Refresh Steam library
                if (gp.buttons & buttons::X) != 0 {
                    if x_armed {
                        x_armed = false;
                        if !drawer.open {
                            if banner_label(&update_state).is_some() {
                                trigger_update = true;
                            } else {
                                trigger_refresh = true;
                            }
                        }
                    }
                } else {
                    x_armed = true;
                }

                // Y = Next quality preset
                if (gp.buttons & buttons::Y) != 0 {
                    if y_armed {
                        y_armed = false;
                        if !drawer.open {
                            quick_row = Some(DrawerRow::Quality);
                        }
                    }
                } else {
                    y_armed = true;
                }

                // LB / RB (alone) = previous / next filter tab
                let lb_only = (gp.buttons & buttons::LB) != 0 && (gp.buttons & buttons::RB) == 0;
                let rb_only = (gp.buttons & buttons::RB) != 0 && (gp.buttons & buttons::LB) == 0;
                if lb_only || rb_only {
                    if shoulder_armed {
                        shoulder_armed = false;
                        if !drawer.open {
                            set_filter = Some(filter.step(if lb_only { -1 } else { 1 }));
                        }
                    }
                } else if (gp.buttons & lb_rb) == 0 {
                    shoulder_armed = true;
                }

                if view_tapped && !drawer.open {
                    trigger_switch_host = true;
                }
                if menu_tapped {
                    trigger_drawer = true;
                }
            }
        }

        if trigger_quit {
            break LauncherOutcome::Quit;
        }
        if trigger_refresh {
            break LauncherOutcome::Refresh;
        }
        if trigger_switch_host {
            break LauncherOutcome::SwitchHost;
        }
        if trigger_drawer {
            banner_focused = false;
            drawer.toggle();
            move_delta = None;
            dir_repeat.ignore_held();
            needs_redraw = true;
        }
        if close_drawer && drawer.open {
            drawer.toggle();
            needs_redraw = true;
        }

        // Up/down move drawer focus, and left/right change the focused row.
        if drawer.open
            && let Some((dx, dy)) = move_delta.take()
        {
            if dy != 0 {
                drawer.move_focus(dy.signum());
                drawer.scroll = dlayout.scroll_to_row(drawer.focus, drawer.scroll);
            } else if dx != 0 {
                drawer_press = Some((drawer.focus, dx.signum()));
            }
            needs_redraw = true;
        }
        let effect = match drawer_press {
            Some((i, dir)) => {
                drawer.focus = i.min(DRAWER_ROWS.len() - 1);
                DRAWER_ROWS.get(i).map(|&row| prefs.activate_in_drawer(row, dir))
            }
            None => quick_row.map(|row| prefs.activate(row, 0)),
        };
        if let Some(effect) = effect {
            needs_redraw = true;
            match effect {
                DrawerEffect::Nothing => {}
                DrawerEffect::CheckUpdate => trigger_update = true,
                DrawerEffect::SwitchHost => break LauncherOutcome::SwitchHost,
                DrawerEffect::Refresh => break LauncherOutcome::Refresh,
                DrawerEffect::Host(setting) => {
                    let (request, (text, warning)) = host.press(setting);
                    if let Some(action) = request {
                        settings_link.request(action);
                    }
                    toast = Some(settings_toast(text, warning));
                }
                DrawerEffect::Changed(row) => {
                    // Bitrate, pacing and HUD are remembered in client.conf; quality and codec with the PC, when
                    // picked here rather than with a shortcut.
                    match row {
                        DrawerRow::Bitrate => app.settings.max_bitrate_kbps = Some(prefs.profile.max_bitrate_kbps),
                        DrawerRow::Pacing => app.settings.pacing = Some(prefs.pacing.hud_tag().to_string()),
                        DrawerRow::Hud => app.settings.hud = Some(prefs.hud.label().to_string()),
                        DrawerRow::UiMode => {
                            app.settings.ui_mode = Some(prefs.ui_mode.tag().to_owned());
                            drawer.scroll = scaled_drawer_layout(win_w, win_h, app.ui_scale(win_w, win_h))
                                .scroll_to_row(drawer.focus, drawer.scroll);
                        }
                        DrawerRow::Sharpness => app.set_sharpness(prefs.sharpness),
                        DrawerRow::Fullscreen => trigger_fullscreen = prefs.fullscreen != app.fullscreen(),
                        DrawerRow::AutoUpdate => {
                            app.settings.auto_update = Some(prefs.auto_update);
                            app.updater.set_auto_update(prefs.auto_update);
                        }
                        _ => {}
                    }
                    if matches!(row, DrawerRow::Bitrate | DrawerRow::Pacing | DrawerRow::Hud
                        | DrawerRow::UiMode | DrawerRow::AutoUpdate) {
                        app.settings.save();
                    }
                    if !drawer.open {
                        let until = if matches!(row, DrawerRow::Quality | DrawerRow::Codec) { " · not saved" } else { "" };
                        toast = Some((
                            format!("{}: {}{until}", row.title(), prefs.value(row, &host)),
                            Instant::now(),
                            Duration::from_secs(2),
                            theme::ACCENT_SKY,
                        ));
                    }
                }
            }
        }

        if trigger_fullscreen {
            if let Err(error) = app.set_fullscreen(!app.fullscreen()) {
                toast = Some(settings_toast(format!("Could not change full screen: {error}"), true));
            }
            prefs.fullscreen = app.fullscreen();
            needs_redraw = true;
        }
        if tapped_card.is_some() || search_active || set_filter.is_some() {
            banner_focused = false;
        }
        if !drawer.open && !search_active && banner_label(&update_state).is_some() {
            if banner_focused && trigger_launch {
                trigger_update = true;
                trigger_launch = false;
            }
            if let Some((_, dy)) = move_delta {
                if banner_focused {
                    if dy > 0 {
                        banner_focused = false;
                    }
                    move_delta = None;
                    needs_redraw = true;
                } else if dy == -1 && selected < layout.cols {
                    banner_focused = true;
                    move_delta = None;
                    needs_redraw = true;
                }
            }
        }
        if trigger_update {
            match update_state {
                ClientUpdateState::ReadyToRestart { .. } => break LauncherOutcome::RestartForUpdate,
                ClientUpdateState::Available { .. } => app.updater.start_download(),
                ClientUpdateState::Checking | ClientUpdateState::Downloading { .. } => {}
                _ => { app.updater.check(update_host.clone(), prefs.auto_update); }
            }
        }

        if let Some(f) = set_filter.filter(|f| *f != filter) {
            let keep = view.get(selected).and_then(|&i| catalog.apps.get(i)).map(|a| a.app_id);
            filter = f;
            view = filter_apps_with_query(&catalog.apps, filter, &search_query);
            selected = keep.and_then(|id| view.iter().position(|&i| catalog.apps.get(i).is_some_and(|a| a.app_id == id))).unwrap_or(0);
            let max = max_scroll_for(view.len(), &layout);
            target_scroll_y = scroll_to_show(selected, &layout, 0.0, max);
            scroll_y = target_scroll_y;
            hovered_card = None;
            needs_redraw = true;
        }
        let total_apps = view.len();
        let max_scroll = max_scroll_for(total_apps, &layout);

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

        if trigger_launch
            && !drawer.open
            && let Some(chosen) = view.get(selected).and_then(|&i| catalog.apps.get(i))
        {
            break LauncherOutcome::Launch {
                app_id: chosen.app_id,
                app_name: chosen.name.clone(),
            };
        }

        if selected != prev_selected {
            needs_redraw = true;
        }
        if drawer.animate() {
            needs_redraw = true;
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

        if needs_redraw {
            covers.prioritize(cover_priority(&catalog.apps, &view, selected, &layout, scroll_y));
        }

        // Hover follows the pointer and also the content scrolling under a still pointer.
        let doffset = drawer_offset(&dlayout, drawer.anim);
        let (new_card, new_action, new_scrollbar_hot, new_drawer) = match (last_pointer, drag) {
            (Some((x, y)), _) if drawer.visible() => {
                // The backdrop closes the drawer too, but only the close button lights up for it.
                let on_close = dlayout.close.contains_point((x - doffset, y));
                let hit = drawer_hit(&dlayout, doffset, drawer.scroll, x, y).filter(|h| *h != DrawerHit::Close || on_close);
                (None, None, false, hit)
            }
            (_, DragState::Viewport { dragging: true, .. }) => (None, None, false, None),
            (Some((x, y)), d) => {
                let on_bar = on_scrollbar(x, y);
                let card = if on_bar { None } else { card_at(x, y, &layout, scroll_y, total_apps) };
                let action = if y < layout.viewport_top { header_action_at(&chrome, x, y) } else { None };
                (card, action, d == DragState::Scrollbar || on_bar, None)
            }
            (None, d) => (None, None, d == DragState::Scrollbar, None),
        };
        if (new_card, new_action, new_scrollbar_hot, new_drawer) != (hovered_card, hovered_action, scrollbar_hot, hovered_drawer) {
            hovered_card = new_card;
            hovered_action = new_action;
            scrollbar_hot = new_scrollbar_hot;
            hovered_drawer = new_drawer;
            needs_redraw = true;
        }

        if let Some((_, ts, dur, _)) = toast {
            if ts.elapsed() >= dur {
                toast = None;
            }
            needs_redraw = true;
        }

        // Keep SDL text input active only while the launcher search bar owns typing.
        let wants_text = search_active && !drawer.open;
        if wants_text != typing {
            if let Some(ti) = &text_input {
                if wants_text { ti.start() } else { ti.stop() }
            }
            typing = wants_text;
        }

        // Nothing changed: leave the last frame on screen and save the battery.
        if !needs_redraw {
            std::thread::sleep(FRAME_IDLE);
            continue;
        }
        needs_redraw = false;

        // ====================================================================
        // RENDER THE OLED LAUNCHER
        // ====================================================================
        let canvas = &mut app.canvas;
        canvas.set_blend_mode(BlendMode::Blend);
        canvas.set_draw_color(theme::BG_BASE);
        canvas.clear();
        theme::fill_vertical_gradient(
            canvas,
            Rect::new(0, layout.viewport_top, win_w, scale.u32_px(260)),
            Color::RGB(14, 26, 46),
            theme::BG_BASE,
        );

        // Clip cards strictly to scroll viewport so they never bleed into header/footer!
        canvas.set_clip_rect(Some(Rect::new(
            0,
            layout.viewport_top,
            win_w,
            (layout.viewport_bottom - layout.viewport_top).max(1) as u32,
        )));

        let card_radius = (layout.card_w / 14).clamp(px(10), px(16));
        if view.is_empty() {
            let cw = (win_w as i32 - 2 * scale.safe_margin_x - px(80)).clamp(1, px(520));
            let ch = px(160);
            let box_r = Rect::new(
                (win_w as i32 - cw) / 2,
                layout.viewport_top + (layout.viewport_bottom - layout.viewport_top - ch) / 2,
                cw as u32,
                ch as u32,
            );
            theme::draw_glass_panel(canvas, box_r, px(18));
            theme::draw_icon(canvas, &mut icons, Icon::Search, box_r.center().x(), box_r.y() + px(44), px(30), theme::ACCENT_SKY);
            let heading = if search_query.is_empty() {
                "No games to show".to_string()
            } else {
                format!("No games match \"{search_query}\"")
            };
            fonts.draw_text_centered(
                canvas,
                Rect::new(box_r.x() + px(20), box_r.y() + px(72), box_r.width().saturating_sub(scale.u32_px(40)), scale.u32_px(28)),
                &heading,
                scale.font_px(18),
                true,
                theme::TEXT_PRIMARY,
            );
            let hint = if search_query.is_empty() {
                "Try another filter tab or refresh the library."
            } else {
                "Press Esc to clear the search filter."
            };
            fonts.draw_text_centered(
                canvas,
                Rect::new(box_r.x() + px(20), box_r.y() + px(106), box_r.width().saturating_sub(scale.u32_px(40)), scale.u32_px(24)),
                hint,
                scale.font_px(14),
                false,
                theme::TEXT_SECONDARY,
            );
        }
        for (idx, &app_idx) in view.iter().enumerate() {
            let Some(item) = catalog.apps.get(app_idx) else { continue };
            let is_sel = idx == selected && !drawer.open && !banner_focused;
            let is_hover = !is_sel && hovered_card == Some(idx);
            let mut r = card_rect(idx, &layout, scroll_y);
            if r.y + r.h < layout.viewport_top - 20 || r.y > layout.viewport_bottom + 20 {
                continue;
            }
            if is_sel {
                // The focused card lifts cleanly inside the viewport margin.
                r.y -= px(5);
            }

            theme::draw_shadow(canvas, r, card_radius, if is_sel { 215 } else { 120 });
            if is_sel {
                theme::draw_card_selection_glow(canvas, r, card_radius);
            }

            // Alpha-rounded card artwork (no corner mask patches over focus rings or gradients).
            if item.app_id == 0 {
                draw_desktop_art(canvas, &mut icons, r, card_radius);
            } else if let Some(tex) = cover_textures.get(&item.app_id) {
                let _ = canvas.copy(tex, None, Some(r));
            } else {
                draw_placeholder_art(canvas, &mut fonts, r, card_radius, item, scale);
            }

            // Smooth alpha-rounded bottom caption scrim (ease-in curve keeps titles crisp over bright art).
            let scrim_h = px(96).min(r.h);
            theme::fill_rounded_scrim(
                canvas,
                Rect::new(r.x, r.y + r.h - scrim_h, r.w as u32, scrim_h as u32),
                card_radius,
                theme::with_alpha(theme::BG_BASE, 242),
            );
            if is_sel {
                theme::draw_card_selection_frame(canvas, r, card_radius);
            } else if is_hover {
                theme::draw_rounded_stroke(canvas, r, card_radius, 2.0, Color::RGBA(125, 211, 252, 220));
            } else {
                theme::draw_rounded_rect(canvas, r, card_radius, theme::BORDER_SUBTLE);
            }

            // Card title + subtitle
            let title_color = if is_sel || is_hover { theme::TEXT_PRIMARY } else { Color::RGB(222, 230, 242) };
            let title_px = scale.font_px(if r.w >= px(210) { 17 } else { 15 });
            let max_w = r.w - px(24);
            fonts.draw_text_truncated(canvas, r.x + px(12), r.y + r.h - px(50), &item.name, title_px, true, max_w, title_color);
            let sub = if item.app_id == 0 {
                "Stream your PC desktop".to_string()
            } else if item.is_running {
                "Playing now".to_string()
            } else {
                format_last_played(item.last_played, now_unix)
            };
            let sub_color = if item.is_running {
                theme::ACCENT_EMERALD
            } else if is_sel {
                Color::RGB(125, 211, 252)
            } else {
                theme::TEXT_MUTED
            };
            fonts.draw_text_truncated(canvas, r.x + px(12), r.y + r.h - px(26), &sub, scale.font_px(13), false, max_w, sub_color);

            // Live "Running" badge on top-left if currently running on PC
            if item.is_running {
                let bw = theme::pill_width_scaled("Running", true, scale);
                let badge = Rect::new(r.x + px(10), r.y + px(10), bw.min(r.w - px(20)).max(1) as u32, scale.u32_px(28));
                theme::draw_pill_scaled(canvas, &mut fonts, badge, "Running", theme::ACCENT_EMERALD, true, PillStyle::Glass, false, scale);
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
            let bar_x = win_w as i32 - scale.safe_margin_x - px(bar_inset);
            let bar_w = scale.u32_px(bar_w);
            theme::fill_rounded_rect(canvas, Rect::new(bar_x, track_top, bar_w, track_h as u32), bar_w as i32 / 2, Color::RGBA(255, 255, 255, track_alpha));
            theme::fill_rounded_rect(canvas, Rect::new(bar_x, thumb_y, bar_w, thumb_h as u32), bar_w as i32 / 2, theme::with_alpha(theme::ACCENT_SKY, thumb_alpha));
        }

        // Clear clip rect for Header & Footer chrome
        canvas.set_clip_rect(None);

        // --- TOP BAR ---
        let header_mid = scale.safe_margin_y + px(HEADER_H) / 2;
        theme::fill_vertical_gradient(canvas, Rect::new(0, 0, win_w, layout.viewport_top as u32), Color::RGBA(16, 22, 35, 250), Color::RGBA(10, 14, 23, 250));
        canvas.set_draw_color(theme::BORDER_SUBTLE);
        let _ = canvas.fill_rect(Rect::new(0, layout.viewport_top - 1, win_w, 1));
        theme::fill_rounded_rect(canvas, Rect::new(scale.safe_margin_x + px(24), header_mid - px(15), scale.u32_px(6), scale.u32_px(30)), px(3), theme::ACCENT_SKY);
        if chrome.brand_px > 0 {
            let (_, bh) = measure_text(BRAND_TEXT, chrome.brand_px, true);
            fonts.draw_text(canvas, scale.safe_margin_x + px(BRAND_X), header_mid - bh / 2, BRAND_TEXT, chrome.brand_px, true, theme::TEXT_PRIMARY);
        }
        if let Some(r) = chrome.pc_rect {
            let hover = hovered_action == Some(HeaderAction::SwitchHost);
            theme::draw_pill_scaled(canvas, &mut fonts, r, &pc_label, conn_accent, true, PillStyle::Glass, hover, scale);
        }
        let seg_pad = px(3);
        let seg_left = chrome.filter_rects[0].x() - seg_pad;
        let seg_right = chrome.filter_rects[2].right() + seg_pad;
        let seg_top = chrome.filter_rects[0].y() - seg_pad;
        let seg_h = chrome.filter_rects[0].height() + (seg_pad * 2) as u32;
        let seg_track = Rect::new(seg_left, seg_top, (seg_right - seg_left).max(1) as u32, seg_h);
        let seg_r = (chrome.filter_rects[0].height() as i32 / 2) + seg_pad;
        theme::fill_rounded_rect(canvas, seg_track, seg_r, theme::BG_SURFACE);
        theme::draw_rounded_rect(canvas, seg_track, seg_r, theme::BORDER_CONTROL);
        for (i, r) in chrome.filter_rects.iter().enumerate() {
            let f = FILTERS[i];
            let style = if f == filter { PillStyle::Active } else { PillStyle::Segment };
            let hover = hovered_action == Some(HeaderAction::Filter(f));
            theme::draw_pill_scaled(canvas, &mut fonts, *r, f.label(), theme::ACCENT_SKY, false, style, hover, scale);
        }
        theme::draw_icon_button(canvas, &mut icons, chrome.settings_rect, Icon::Gear, drawer.open, hovered_action == Some(HeaderAction::Settings));
        theme::draw_icon_button(canvas, &mut icons, chrome.refresh_rect, Icon::Refresh, false, hovered_action == Some(HeaderAction::Refresh));

        theme::draw_icon_button(canvas, &mut icons, chrome.search_rect, Icon::Search, search_active,
            hovered_action == Some(HeaderAction::Search));
        if let Some(rect) = chrome.fullscreen_rect {
            theme::draw_icon_button(canvas, &mut icons, rect, Icon::Fullscreen, prefs.fullscreen,
                hovered_action == Some(HeaderAction::Fullscreen));
        }
        if let Some(rect) = chrome.search_field {
            let label = if search_query.is_empty() {
                "Search games…".to_owned()
            } else if search_active {
                format!("{search_query}_")
            } else {
                search_query.clone()
            };
            let radius = rect.height() as i32 / 2;
            theme::fill_rounded_rect(canvas, rect, radius, theme::BG_SURFACE);
            let border = if search_active { theme::BORDER_FOCUS } else { theme::BORDER_CONTROL };
            theme::draw_rounded_stroke(canvas, rect, radius, 1.5 * scale.scale, border);
            theme::draw_icon(canvas, &mut icons, Icon::Search, rect.x() + px(20), rect.center().y(), px(16), theme::ACCENT_SKY);
            let text_rect = Rect::new(rect.x() + px(36), rect.y(), rect.width().saturating_sub(scale.u32_px(50)), rect.height());
            let font = scale.font_px(theme::PILL_PX);
            let (_, th) = measure_text(&label, font, false);
            let ink = if search_query.is_empty() { theme::TEXT_MUTED } else { theme::TEXT_PRIMARY };
            fonts.draw_text_truncated(canvas, text_rect.x(), text_rect.center().y() - th / 2, &label, font, false, text_rect.width() as i32, ink);
        }
        if let Some(banner) = chrome.banner {
            draw_update_banner(canvas, &mut fonts, &mut icons, banner, &update_state, scale,
                banner_focused || hovered_action == Some(HeaderAction::Update));
        }

        // --- FOOTER ---
        canvas.set_draw_color(Color::RGBA(10, 14, 23, 248));
        let _ = canvas.fill_rect(Rect::new(0, layout.viewport_bottom, win_w, chrome.footer_h));
        canvas.set_draw_color(theme::BORDER_SUBTLE);
        let _ = canvas.fill_rect(Rect::new(0, layout.viewport_bottom, win_w, 1));

        if let Some(sel_app) = view.get(selected).and_then(|&i| catalog.apps.get(i))
            && chrome.footer_title_max_w > 0
        {
            fonts.draw_text_truncated(
                canvas,
                scale.safe_margin_x + px(FOOTER_TITLE_X),
                layout.viewport_bottom + px(9),
                &sel_app.name,
                scale.font_px(19),
                true,
                chrome.footer_title_max_w,
                theme::TEXT_PRIMARY,
            );
            let activate_btn = if last_input_gamepad { "A" } else { "Enter" };
            let status_txt = if sel_app.app_id == 0 {
                "Connect directly to your PC desktop".to_string()
            } else if sel_app.is_running {
                format!("Already running on the PC · press {activate_btn} to resume")
            } else if sel_app.last_played > 0 {
                format!("Last played {}", format_last_played(sel_app.last_played, now_unix).to_lowercase())
            } else {
                format!("Installed · press {activate_btn} to launch")
            };
            // The quality it will stream at comes first: the end is what a narrow window cuts off.
            let status_txt = format!("{} · {status_txt}", prefs.profile.short_label());
            let color = if sel_app.is_running { theme::ACCENT_EMERALD } else { theme::TEXT_MUTED };
            fonts.draw_text_truncated(canvas, scale.safe_margin_x + px(FOOTER_TITLE_X), layout.viewport_bottom + px(36), &status_txt, scale.font_px(13), false, chrome.footer_title_max_w, color);
        }
        let mut hx = chrome.hints_x;
        for (key, label) in chrome.hints {
            hx += theme::draw_key_hint_scaled(canvas, &mut fonts, hx, layout.viewport_bottom + px(FOOTER_H - 22) / 2, key, label, scale) + px(HINT_GAP);
        }

        if drawer.visible() {
            draw_drawer(
                canvas,
                &mut fonts,
                &mut icons,
                &drawer,
                &prefs,
                &host,
                &catalog.host_name,
                &update_state,
                scale,
                hovered_drawer,
                last_input_gamepad,
            );
        }

        if let Some((ref msg, _, _, accent)) = toast {
            let room = win_w as i32 - 2 * scale.safe_margin_x - px(40);
            let width = theme::pill_width_scaled(msg, true, scale).min(room).max(1);
            let rect = Rect::new((win_w as i32 - width) / 2, layout.viewport_top + px(10),
                width as u32, scale.u32_px(theme::PILL_H as u32));
            theme::draw_pill_scaled(canvas, &mut fonts, rect, msg, accent, true, PillStyle::Glass, false, scale);
        }

        canvas.present();
        std::thread::sleep(FRAME_DIRTY);
    };

    if typing && let Some(ti) = &text_input {
        ti.stop();
    }
    cover_stop.store(true, Ordering::Relaxed);
    Ok(LauncherExit { outcome, profile: prefs.profile, keep: prefs.keep })
}

fn cover_priority(
    apps: &[LauncherApp],
    view: &[usize],
    selected: usize,
    layout: &GridLayout,
    scroll_y: f32,
) -> Vec<u32> {
    let stride = layout.card_h + layout.gap_y;
    let offset = scroll_y.round() as i32 - layout.origin_y;
    let first = ((layout.viewport_top + offset).max(0) / stride) as usize * layout.cols;
    let end = ((layout.viewport_bottom + offset).max(0) / stride + 1) as usize * layout.cols;
    std::iter::once(selected)
        .chain((first..end.min(view.len())).filter(|&idx| idx != selected))
        .filter_map(|idx| apps.get(*view.get(idx)?))
        .filter(|item| item.has_cover && item.app_id != 0)
        .map(|item| item.app_id)
        .collect()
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

    fn assert_chrome_does_not_overlap(w: u32, h: u32, pc_label: &str) {
        let layout = compute_grid_layout(w, h);
        let c = compute_chrome_layout(w, h, &layout, pc_label);
        let ctx = format!("{w}x{h} pc={pc_label:?}");
        let brand = (layout.scale.px(BRAND_X), c.brand_right);
        let mut controls = vec![span(c.refresh_rect), span(c.settings_rect), span(c.search_rect)];
        controls.extend(c.fullscreen_rect.map(span));
        controls.extend(c.filter_rects.iter().map(|r| span(*r)));
        // Each filter tab is as wide as its label.
        for (r, f) in c.filter_rects.iter().zip(FILTERS) {
            assert_eq!(r.width() as i32, theme::pill_width_scaled(f.label(), false, layout.scale), "{ctx}");
        }
        if let Some(pc) = c.pc_rect {
            assert!(pc.width() as i32 >= layout.scale.px(PC_PILL_MIN_W), "{ctx}: unreadable PC pill");
            assert!(pc.width() as i32 <= theme::pill_width_scaled(pc_label, true, layout.scale), "{ctx}: PC pill wider than its label");
            assert!(pc.x() >= c.brand_right + layout.scale.px(HEADER_CLEARANCE), "{ctx}: brand runs into the PC pill");
            controls.push(span(pc));
        }
        for (i, p) in controls.iter().enumerate() {
            assert!(p.0 >= 0 && p.1 <= w as i32, "{ctx}: control {p:?} leaves the window");
            if c.brand_px > 0 {
                assert!(disjoint(brand, *p), "{ctx}: brand overlaps control {p:?}");
            }
            for q in controls.iter().skip(i + 1) {
                assert!(disjoint(*p, *q), "{ctx}: controls {p:?} and {q:?} overlap");
            }
        }
        // Every control sits inside the top bar.
        for r in [c.refresh_rect, c.settings_rect, c.filter_rects[0]] {
            assert!(r.y() >= 0 && r.bottom() <= layout.viewport_top, "{ctx}");
        }

        // Footer: the title column ends before the hints start, and the hints stay inside the window.
        assert!(!c.hints.is_empty(), "{ctx}");
        assert!(c.footer_title_max_w > 0, "{ctx}: no room for the title");
        assert!(layout.scale.px(FOOTER_TITLE_X) + c.footer_title_max_w < c.hints_x, "{ctx}: footer title overlaps hints");
        assert!(c.hints_x + hints_width(c.hints, layout.scale) <= w as i32, "{ctx}: hints leave the window");
    }

    #[test]
    fn chrome_never_overlaps_at_common_sizes_even_with_long_names() {
        let long_pc = "MY-EXTREMELY-LONG-GAMING-PC-HOSTNAME.LOCAL.EXAMPLE.ORG · TAILSCALE 9999.9 ms";
        for (w, h) in SIZES {
            assert_chrome_does_not_overlap(w, h, long_pc);
            assert_chrome_does_not_overlap(w, h, "PC · LAN 1.2 ms");
        }
    }

    #[test]
    fn chrome_never_overlaps_across_the_supported_width_range() {
        for w in (640..=3840).step_by(16) {
            assert_chrome_does_not_overlap(w, 800, "A-Very-Long-Host-Name-That-Goes-On · TAILSCALE 9999.9 ms");
            assert_chrome_does_not_overlap(w, 800, "Den PC · LAN 0.8 ms");
        }
    }

    #[test]
    fn chrome_uses_the_roomy_tier_on_wide_windows_and_compacts_on_narrow_ones() {
        let label = "Den PC · LAN 1.2 ms";
        let wide = compute_chrome_layout(1920, 1080, &compute_grid_layout(1920, 1080), label);
        let wide_scale = UiScale::compute(1920, 1080, UiMode::Auto);
        assert_eq!(wide.brand_px, wide_scale.font_px(26));
        assert_eq!(wide.pc_rect.unwrap().width() as i32, theme::pill_width_scaled(label, true, wide_scale), "the whole label fits");
        assert_eq!(wide.hints, FOOTER_HINTS[0]);

        let deck = compute_chrome_layout(1280, 800, &compute_grid_layout(1280, 800), label);
        assert!(deck.brand_px > 0 && deck.pc_rect.is_some(), "the Deck shows brand and PC pill");

        let narrow = compute_chrome_layout(640, 480, &compute_grid_layout(640, 480), label);
        assert_ne!(narrow.hints, FOOTER_HINTS[0]);
        assert!(narrow.pc_rect.is_some(), "a short PC name still shows at 640 px");
        // A long PC name at 640 px is cut to the room left, never pushed out.
        let long = "A-Very-Long-Host-Name-That-Goes-On · TAILSCALE 9999.9 ms";
        let cramped = compute_chrome_layout(640, 480, &compute_grid_layout(640, 480), long);
        let pill = cramped.pc_rect.expect("the PC pill stays at 640 px");
        assert!((pill.width() as i32) < theme::pill_width(long, true));
        assert!(pill.right() + UiScale::compute(640, 480, UiMode::Auto).px(HEADER_CLEARANCE) <= cramped.filter_rects[0].x());
    }

    #[test]
    fn header_hit_test_finds_each_control() {
        let c = compute_chrome_layout(1280, 800, &compute_grid_layout(1280, 800), "Den PC · LAN 1.2 ms");
        let centre = |r: Rect| (r.x() + r.width() as i32 / 2, r.y() + r.height() as i32 / 2);
        let (rx, ry) = centre(c.refresh_rect);
        assert_eq!(header_action_at(&c, rx, ry), Some(HeaderAction::Refresh));
        let (sx, sy) = centre(c.settings_rect);
        assert_eq!(header_action_at(&c, sx, sy), Some(HeaderAction::Settings));
        for (r, f) in c.filter_rects.iter().zip(FILTERS) {
            let (fx, fy) = centre(*r);
            assert_eq!(header_action_at(&c, fx, fy), Some(HeaderAction::Filter(f)));
            // The slop above the pill still hits it; the gap between tabs does not.
            assert_eq!(header_action_at(&c, fx, r.y() - PILL_HIT_SLOP_Y), Some(HeaderAction::Filter(f)));
            assert_eq!(header_action_at(&c, fx, r.y() - PILL_HIT_SLOP_Y - 1), None);
        }
        assert_eq!(header_action_at(&c, c.filter_rects[0].right() + FILTER_GAP / 2, sy), None);
        let (px, py) = centre(c.pc_rect.expect("1280 px has room for the PC pill"));
        assert_eq!(header_action_at(&c, px, py), Some(HeaderAction::SwitchHost));
        assert_eq!(header_action_at(&c, BRAND_X + 5, 36), None);
    }

    #[test]
    fn header_hit_test_finds_every_control_at_every_width() {
        let centre = |r: Rect| (r.x() + r.width() as i32 / 2, r.y() + r.height() as i32 / 2);
        for w in (640..=3840).step_by(64) {
            let c = compute_chrome_layout(w, 800, &compute_grid_layout(w, 800), "Den PC · LAN 1.2 ms");
            for (r, want) in [(c.refresh_rect, HeaderAction::Refresh), (c.settings_rect, HeaderAction::Settings)]
                .into_iter()
                .chain(c.filter_rects.iter().zip(FILTERS).map(|(r, f)| (*r, HeaderAction::Filter(f))))
                .chain(c.pc_rect.map(|r| (r, HeaderAction::SwitchHost)))
            {
                let (x, y) = centre(r);
                assert_eq!(header_action_at(&c, x, y), Some(want), "{w}");
            }
        }
    }

    #[test]
    fn search_and_update_banner_hits_follow_scaled_chrome() {
        use crate::updater::ClientUpdateSource;
        for (w, h, mode) in [(320, 240, UiMode::Auto), (640, 480, UiMode::Auto),
            (1280, 800, UiMode::Handheld), (3840, 2160, UiMode::Tv)]
        {
            let scale = UiScale::compute(w, h, mode);
            let layout = grid_layout(w, h, scale, true, true);
            let state = ClientUpdateState::Available {
                version: "1.0.0".into(), source: ClientUpdateSource::HostOta, notes: None,
            };
            let chrome = compute_chrome_layout_for(w, h, &layout, "PC", false, true, &state);
            let cases = [
                (chrome.search_rect, HeaderAction::Search),
                (chrome.search_field.unwrap(), HeaderAction::Search),
                (chrome.banner.unwrap().button.unwrap(), HeaderAction::Update),
            ];
            for (rect, action) in cases {
                let point = rect.center();
                assert!(rect.bottom() <= layout.viewport_top);
                assert_eq!(header_action_at(&chrome, point.x(), point.y()), Some(action));
            }
        }
    }

    #[test]
    fn device_drawer_rows_cycle_and_trigger_update() {
        let mut prefs = prefs();
        for row in [DrawerRow::UiMode, DrawerRow::Sharpness, DrawerRow::Fullscreen, DrawerRow::AutoUpdate] {
            assert!(DRAWER_ROWS.contains(&row));
            assert_eq!(prefs.activate_in_drawer(row, 0), DrawerEffect::Changed(row));
        }
        assert_eq!(prefs.ui_mode, UiMode::Handheld);
        assert_eq!(prefs.sharpness, Sharpness::Subtle);
        assert!(prefs.fullscreen && prefs.auto_update);
        assert!(DRAWER_ROWS.contains(&DrawerRow::CheckUpdate));
        assert_eq!(prefs.activate_in_drawer(DrawerRow::CheckUpdate, 0), DrawerEffect::CheckUpdate);
    }

    #[test]
    fn header_hit_test_maps_hidpi_clicks() {
        // A 2x display: the window is 1280x800 logical, the canvas 2560x1600.
        let c = compute_chrome_layout(2560, 1600, &compute_grid_layout(2560, 1600), "Den PC · LAN 1.2 ms");
        let r = c.settings_rect;
        let logical = ((r.x() + r.width() as i32 / 2) / 2, (r.y() + r.height() as i32 / 2) / 2);
        let (x, y) = window_to_canvas(logical.0, logical.1, (1280, 800), (2560, 1600));
        assert_eq!(header_action_at(&c, x, y), Some(HeaderAction::Settings));
        // Unmapped, the same click would miss.
        assert_ne!(header_action_at(&c, logical.0, logical.1), Some(HeaderAction::Settings));
    }

    fn app(app_id: u32, name: &str, last_played: u64, is_running: bool) -> LauncherApp {
        LauncherApp { app_id, name: name.into(), last_played, has_cover: false, is_running }
    }

    #[test]
    fn cover_priority_follows_selection_and_scrolled_filtered_view() {
        let apps: Vec<_> = (0..100).map(|id| LauncherApp {
            has_cover: true, ..app(id, "Game", 0, false)
        }).collect();
        let layout = compute_grid_layout(1280, 800);
        let view: Vec<_> = (0..apps.len()).rev().collect();
        let scroll = (layout.card_h + layout.gap_y) as f32 * 5.0;
        let ids = cover_priority(&apps, &view, 27, &layout, scroll);
        assert_eq!(ids[0], 72);
        assert!(ids.contains(&74));
        assert!(!ids.contains(&99));
        assert_eq!(ids.iter().filter(|&&id| id == 72).count(), 1);
        assert!(cover_priority(&apps, &[], 0, &layout, 0.0).is_empty());
    }

    #[test]
    fn filter_tabs_pick_all_recent_and_running_with_the_desktop_first() {
        let mut apps = vec![app(0, "Desktop", 0, false)];
        apps.push(app(10, "Old", 100, false));
        apps.push(app(11, "Never", 0, false));
        apps.push(app(12, "Newest", 900, true));
        apps.push(app(13, "Middle", 500, false));
        let names = |apps: &[LauncherApp], f| filter_apps(apps, f).into_iter().map(|i| apps[i].name.clone()).collect::<Vec<_>>();
        assert_eq!(names(&apps, LibraryFilter::All), ["Desktop", "Old", "Never", "Newest", "Middle"]);
        assert_eq!(names(&apps, LibraryFilter::Recent), ["Desktop", "Newest", "Middle", "Old"]);
        assert_eq!(names(&apps, LibraryFilter::Running), ["Desktop", "Newest"]);
        // Nothing running: the Desktop alone, never an empty grid.
        apps[3].is_running = false;
        assert_eq!(names(&apps, LibraryFilter::Running), ["Desktop"]);
        // Recent is bounded.
        let many: Vec<LauncherApp> = (1..=60).map(|i| app(i, "g", u64::from(i), false)).collect();
        assert_eq!(filter_apps(&many, LibraryFilter::Recent).len(), RECENT_LIMIT);
        assert_eq!(filter_apps(&many, LibraryFilter::Recent)[0], 59, "newest first");
        // Tabs wrap both ways.
        assert_eq!(LibraryFilter::All.step(-1), LibraryFilter::Running);
        assert_eq!(LibraryFilter::Running.step(1), LibraryFilter::All);
        assert_eq!(LibraryFilter::All.step(1), LibraryFilter::Recent);
    }

    fn prefs() -> LauncherPrefs {
        LauncherPrefs {
            profile: StreamProfile { width: 1920, height: 1080, fps: 90, codec: VideoCodec::Hevc10, max_bitrate_kbps: 65_000 },
            preset_idx: Some(0),
            codecs: vec![VideoCodec::Hevc10, VideoCodec::Hevc, VideoCodec::H264],
            pacing: PacingMode::AdaptiveSmooth,
            hud: HudMode::Compact,
            ui_mode: UiMode::Auto,
            sharpness: Sharpness::Off,
            fullscreen: false,
            auto_update: false,
            keep: KeptChoice::default(),
        }
    }

    #[test]
    fn a_direction_held_while_the_drawer_opens_changes_nothing() {
        let t = Instant::now();
        let at = |ms| t + Duration::from_millis(ms);
        let right = Some((1, 0));
        let mut r = DirRepeat::default();
        assert_eq!(r.update(right, at(0)), right, "a press steps at once");
        assert_eq!(r.update(right, at(200)), None);
        assert_eq!(r.update(right, at(260)), right, "then it repeats");
        assert_eq!(r.update(right, at(300)), None);
        r.ignore_held();
        assert_eq!(r.update(right, at(2000)), None);
        assert_eq!(r.update(Some((0, 1)), at(2100)), None, "rolling the stick is not letting go");
        assert_eq!(r.update(None, at(2200)), None);
        assert_eq!(r.update(right, at(2300)), right, "let go and pressed again");
    }

    #[test]
    fn a_size_that_is_no_preset_is_shown_as_it_is() {
        let mut p = LauncherPrefs { profile: StreamProfile { width: 1280, height: 720, ..prefs().profile }, preset_idx: None, ..prefs() };
        assert_eq!(p.value(DrawerRow::Quality, &HostSettings::default()), "720p · 90 Hz");
        p.activate(DrawerRow::Quality, 1);
        assert_eq!((p.preset_idx, p.profile.height), (Some(0), 1080));
    }

    #[test]
    fn the_footer_always_has_room_for_the_quality() {
        for &(width, height, fps, _) in QUALITY_PRESETS {
            for codec in [VideoCodec::Hevc10, VideoCodec::Hevc, VideoCodec::Av1, VideoCodec::H264] {
                let label = StreamProfile { width, height, fps, codec, max_bitrate_kbps: 65_000 }.short_label();
                assert!(measure_text(&label, 13, false).0 <= FOOTER_TITLE_MIN_W, "{label}");
            }
        }
    }

    #[test]
    fn only_the_drawer_keeps_a_quality_or_codec() {
        let mut p = prefs();
        // The Y and C shortcuts: this run only.
        p.activate(DrawerRow::Quality, 0);
        p.activate(DrawerRow::Codec, 0);
        assert_eq!((p.profile.height, p.profile.codec), (800, VideoCodec::Hevc));
        assert_eq!(p.keep, KeptChoice::default());
        // A codec picked in the drawer does not drag the shortcut's quality along with it.
        p.activate_in_drawer(DrawerRow::Codec, 1);
        assert_eq!(p.keep, KeptChoice { quality: None, codec: Some(VideoCodec::H264) });
        p.activate_in_drawer(DrawerRow::Quality, 1);
        assert_eq!(p.keep.quality, Some((1280, 800, 60)));
        // A later shortcut does not replace what was picked there.
        p.activate(DrawerRow::Quality, 0);
        assert_eq!((p.profile.width, p.keep.quality), (1920, Some((1280, 800, 60))));
    }

    #[test]
    fn drawer_rows_change_their_settings_both_ways() {
        let mut p = prefs();
        let host = HostSettings::default();
        assert_eq!(p.value(DrawerRow::Quality, &host), "1080p · 90 Hz");
        assert_eq!(p.activate(DrawerRow::Quality, 0), DrawerEffect::Changed(DrawerRow::Quality));
        assert_eq!((p.profile.width, p.profile.height, p.profile.fps), (1280, 800, 90));
        assert_eq!(p.value(DrawerRow::Quality, &host), "800p · 90 Hz");
        p.activate(DrawerRow::Quality, -1);
        p.activate(DrawerRow::Quality, -1);
        assert_eq!(p.value(DrawerRow::Quality, &host), "4K · 60 Hz", "left wraps to the last preset");

        p.activate(DrawerRow::Codec, 1);
        assert_eq!(p.profile.codec, VideoCodec::Hevc);
        p.activate(DrawerRow::Codec, -1);
        p.activate(DrawerRow::Codec, -1);
        assert_eq!(p.profile.codec, VideoCodec::H264);
        let mut single = LauncherPrefs { codecs: vec![VideoCodec::H264], ..prefs() };
        assert_eq!(single.activate(DrawerRow::Codec, 0), DrawerEffect::Nothing, "nothing to switch to");

        assert_eq!(p.value(DrawerRow::Bitrate, &host), "65 Mbps");
        p.activate(DrawerRow::Bitrate, 1);
        assert_eq!(p.profile.max_bitrate_kbps, 85_000);
        for _ in 0..20 {
            p.activate(DrawerRow::Bitrate, 1);
        }
        assert_eq!(p.profile.max_bitrate_kbps, 120_000);
        assert_eq!(p.activate(DrawerRow::Bitrate, 1), DrawerEffect::Nothing, "right stops at the top");
        p.activate(DrawerRow::Bitrate, 0);
        assert_eq!(p.profile.max_bitrate_kbps, 10_000, "a press wraps");
        assert_eq!(p.activate(DrawerRow::Bitrate, -1), DrawerEffect::Nothing, "left stops at the bottom");
        // A cap remembered between steps snaps to the nearest one.
        let mut odd = LauncherPrefs { profile: StreamProfile { max_bitrate_kbps: 47_000, ..prefs().profile }, ..prefs() };
        odd.activate(DrawerRow::Bitrate, 1);
        assert_eq!(odd.profile.max_bitrate_kbps, 65_000);

        assert_eq!(p.value(DrawerRow::Pacing, &host), "Adaptive Smooth");
        p.activate(DrawerRow::Pacing, 0);
        assert_eq!((p.pacing, p.value(DrawerRow::Pacing, &host).as_str()), (PacingMode::UltraLowLag, "Ultra Low-Lag"));
        p.activate(DrawerRow::Pacing, 0);
        assert_eq!(p.pacing, PacingMode::Vsync);
        p.activate(DrawerRow::Hud, -1);
        assert_eq!((p.hud, p.value(DrawerRow::Hud, &host).as_str()), (HudMode::Off, "Off"));
        // What client.conf gets is what the stream reads back.
        assert_eq!(PacingMode::from_tag(p.pacing.hud_tag()), Some(p.pacing));
        assert_eq!(HudMode::from_label(p.hud.label()), Some(p.hud));
    }

    #[test]
    fn drawer_actions_happen_only_on_a_press() {
        let mut p = prefs();
        assert_eq!(p.activate(DrawerRow::SwitchPc, 0), DrawerEffect::SwitchHost);
        assert_eq!(p.activate(DrawerRow::Refresh, 0), DrawerEffect::Refresh);
        assert_eq!(p.activate(DrawerRow::SwitchPc, 1), DrawerEffect::Nothing);
        assert_eq!(p.activate(DrawerRow::Refresh, -1), DrawerEffect::Nothing);
        assert_eq!(p.activate(DrawerRow::Browser, 1), DrawerEffect::Host(HostSetting::Browser));
        assert_eq!(p.activate(DrawerRow::MonitorsOff, 0), DrawerEffect::Host(HostSetting::MonitorsOff));
    }

    #[test]
    fn drawer_shows_what_the_host_says_and_follows_its_answers() {
        let p = prefs();
        let mut host = HostSettings::default();
        assert_eq!(p.value(DrawerRow::Browser, &host), "Checking…");
        host.apply(&SettingsEvent::State { web: true, virtual_display: false });
        assert_eq!((p.value(DrawerRow::Browser, &host).as_str(), p.value(DrawerRow::MonitorsOff, &host).as_str()), ("On", "Off"));
        let (request, _) = host.press(HostSetting::MonitorsOff);
        assert_eq!(request, Some(SettingsAction::Virtual(true)));
        assert_eq!(p.value(DrawerRow::MonitorsOff, &host), "Switching…");
        host.apply(&SettingsEvent::Applied(SettingsAction::Virtual(true)));
        host.apply(&SettingsEvent::State { web: true, virtual_display: true });
        assert_eq!(p.value(DrawerRow::MonitorsOff, &host), "On");
    }

    #[test]
    fn drawer_navigation_stops_at_the_ends_and_slides() {
        let mut d = Drawer::closed();
        assert!(!d.visible());
        d.toggle();
        let mut frames = 0;
        while d.animate() {
            frames += 1;
            assert!(frames < 60, "the slide ends");
        }
        assert_eq!(d.anim, 1.0);
        d.move_focus(-1);
        assert_eq!(d.focus, 0);
        for _ in 0..20 {
            d.move_focus(1);
        }
        assert_eq!(d.focus, DRAWER_ROWS.len() - 1);
        d.toggle();
        assert!(d.visible(), "still sliding out");
        while d.animate() {}
        assert!(!d.visible());
    }

    #[test]
    fn drawer_fits_every_window_and_its_rows_are_hit() {
        for w in (640..=3840).step_by(128) {
            for h in [480, 600, 800, 1080, 2160] {
                let l = drawer_layout(w, h);
                assert!(l.panel.x() >= 24 - 1 && l.panel.right() == w as i32, "{w}x{h}: {:?}", l.panel);
                let mut prev_bottom = l.viewport.y() - 1;
                for (i, r) in l.rows.iter().enumerate() {
                    assert!(r.y() > prev_bottom, "{w}x{h}: row {i} {r:?}");
                    assert!(r.x() >= l.panel.x() && r.right() <= l.panel.right());
                    prev_bottom = r.bottom();
                    let scroll = l.scroll_to_row(i, 0);
                    let c = r.center();
                    assert!(r.y() - scroll >= l.viewport.y() && r.bottom() - scroll <= l.viewport.bottom());
                    assert_eq!(drawer_hit(&l, 0, scroll, c.x(), c.y() - scroll), Some(DrawerHit::Row(i)));
                }
                // The backdrop and the close button close it; the panel's header does not.
                assert_eq!(drawer_hit(&l, 0, 0, l.panel.x() - 5, 200), Some(DrawerHit::Close));
                assert_eq!(drawer_hit(&l, 0, 0, l.close.center().x(), l.close.center().y()), Some(DrawerHit::Close));
                assert_eq!(drawer_hit(&l, 0, 0, l.panel.x() + 30, 20), None);
            }
        }
        // While it slides, hits follow it.
        let l = drawer_layout(1280, 800);
        let off = drawer_offset(&l, 0.5);
        assert!(off > 0 && off < l.panel.width() as i32);
        let r = l.rows[2];
        assert_eq!(drawer_hit(&l, off, 0, r.x() + off + 5, r.center().y()), Some(DrawerHit::Row(2)));
        assert_eq!(drawer_offset(&l, 1.0), 0);
        assert_eq!(drawer_offset(&l, 0.0), l.panel.width() as i32);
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
        assert_eq!((text.as_str(), warning), ("Turning browser client off…", false));
        // A second press while that is under way sends nothing.
        assert_eq!(host.press(HostSetting::MonitorsOff).0, None);
        let done = host.apply(&SettingsEvent::Applied(SettingsAction::Web(false)));
        assert_eq!(done, Some(("Browser client off".to_string(), false)));
        assert_eq!(host.press(HostSetting::MonitorsOff).0, Some(SettingsAction::Virtual(true)));

        let failed = host.apply(&SettingsEvent::Failed(SettingsAction::Virtual(true), "no virtual output".into()));
        assert_eq!(failed, Some(("Monitors-off streaming not changed: no virtual output".to_string(), true)));
        assert_eq!(host.pending, None);
        host.press(HostSetting::MonitorsOff);
        let (text, warning) = host.apply(&SettingsEvent::NoAnswer(SettingsAction::Virtual(true))).unwrap();
        assert!(warning && text.contains("no answer"), "{text}");
        assert_eq!(host.pending, None);
    }

    #[test]
    fn host_setting_values_say_on_off_or_not_yet_known() {
        assert_eq!(host_value_label(Some(true), false), "On");
        assert_eq!(host_value_label(Some(false), false), "Off");
        assert_eq!(host_value_label(None, false), "Checking…");
        assert_eq!(host_value_label(Some(true), true), "Switching…");
        assert_eq!(HostSetting::MonitorsOff.name(), "Monitors-off streaming");
    }

    #[test]
    fn view_and_menu_act_only_when_pressed_on_their_own() {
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
    fn last_played_reads_naturally() {
        let now = 1_000_000;
        assert_eq!(format_last_played(0, now), "Installed");
        assert_eq!(format_last_played(now, now), "Just now");
        assert_eq!(format_last_played(now - 30, now), "1m ago");
        assert_eq!(format_last_played(now - 7200, now), "2h ago");
        assert_eq!(format_last_played(now - 100_000, now), "Yesterday");
        assert_eq!(format_last_played(now - 86_400 * 3, now), "3d ago");
        assert_eq!(app_monogram("Portal 2"), "P2");
        assert_eq!(app_monogram("half-life"), "HL");
        assert_eq!(app_monogram("ōkami"), "ŌK");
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
    fn card_hit_test_maps_hidpi_taps() {
        let layout = compute_grid_layout(2560, 1600);
        let r = card_rect(3, &layout, 0.0);
        let logical = ((r.x() + 20) / 2, (r.y() + 20) / 2);
        let (x, y) = window_to_canvas(logical.0, logical.1, (1280, 800), (2560, 1600));
        assert_eq!(card_at(x, y, &layout, 0.0, 10), Some(3));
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

    #[test]
    fn round_cover_rgba_masks_corners_transparent_and_keeps_center_opaque() {
        let (w, h) = (100u32, 146u32);
        let rgb = vec![180u8; (w * h * 3) as usize];
        let rgba = round_cover_rgba(&rgb, w, h);
        assert_eq!(rgba.len(), (w * h * 4) as usize);
        let alpha_at = |x: u32, y: u32| -> u8 {
            let i = ((y * w + x) * 4) as usize;
            let word = u32::from_ne_bytes([rgba[i], rgba[i + 1], rgba[i + 2], rgba[i + 3]]);
            (word & 0xFF) as u8
        };
        assert_eq!(alpha_at(0, 0), 0);
        assert_eq!(alpha_at(w - 1, 0), 0);
        assert_eq!(alpha_at(0, h - 1), 0);
        assert_eq!(alpha_at(w - 1, h - 1), 0);
        assert_eq!(alpha_at(w / 2, h / 2), 255);
        let has_aa = (0..12).any(|y| (0..12).any(|x| (1..255).contains(&alpha_at(x, y))));
        assert!(has_aa, "expected anti-aliased corner transition pixels");
    }

    #[test]
    fn scroll_to_show_leaves_room_for_focus_lift_and_glow() {
        let layout = compute_grid_layout(1280, 800);
        let max = max_scroll_for(40, &layout);
        // Selecting a card on the second row scrolls it cleanly with top margin for -5px lift + 8px glow.
        let idx = layout.cols;
        let s = scroll_to_show(idx, &layout, max, max);
        let r = card_rect(idx, &layout, s);
        assert!(
            r.y() - 5 - 8 >= layout.viewport_top,
            "top glow clipped: r.y={} viewport_top={}",
            r.y(),
            layout.viewport_top
        );
        // Selecting the last card keeps its bottom glow inside viewport_bottom.
        let s_bot = scroll_to_show(39, &layout, 0.0, max);
        let r_bot = card_rect(39, &layout, s_bot);
        assert!(
            r_bot.bottom() + 8 <= layout.viewport_bottom,
            "bottom glow clipped: r.bottom={} viewport_bottom={}",
            r_bot.bottom(),
            layout.viewport_bottom
        );
    }

    #[test]
    #[ignore]
    fn render_ui_preview_ppms() {
        let dir = std::env::var("STREAMDECK_PREVIEW_DIR")
            .unwrap_or_else(|_| "/tmp/streamdeck-ui-preview".to_string());
        std::fs::create_dir_all(&dir).expect("create preview dir");

        let save_ppm = |canvas: &Canvas<sdl2::surface::Surface<'_>>, name: &str| {
            let (w, h) = canvas.output_size().expect("output_size");
            let bytes = canvas.read_pixels(None, PixelFormatEnum::RGB24).expect("read_pixels");
            let mut ppm = format!("P6\n{w} {h}\n255\n").into_bytes();
            let pitch = (w as usize) * 3;
            if bytes.len() == pitch * h as usize {
                ppm.extend_from_slice(&bytes);
            } else {
                // SDL2 may pad rows; copy row-by-row if needed.
                let stride = bytes.len() / h as usize;
                for y in 0..h as usize {
                    ppm.extend_from_slice(&bytes[y * stride..y * stride + pitch]);
                }
            }
            std::fs::write(format!("{dir}/{name}"), ppm).expect("write ppm");
        };

        // 1) Icons preview: all 17 SDF icons at 20px and 48px + icon button states.
        {
            let surf = sdl2::surface::Surface::new(1080, 340, PixelFormatEnum::RGBA8888).expect("surface");
            let mut canvas = surf.into_canvas().expect("canvas");
            let creator = canvas.texture_creator();
            let mut fonts = FontCache::new(&creator);
            let mut icons = theme::IconCache::new(&creator);
            canvas.set_draw_color(theme::BG_BASE);
            canvas.clear();

            let names = [
                "Monitor", "Controller", "Wifi", "Gear", "Plus", "Refresh", "Lock", "Check",
                "Close", "Left", "Right", "Res", "Chip", "Gauge", "Timer", "Act", "Search",
            ];
            for (i, (&icon, &label)) in theme::ALL_ICONS.iter().zip(names.iter()).enumerate() {
                let cx = 36 + i as i32 * 62;
                theme::fill_rounded_rect(&mut canvas, Rect::new(cx - 26, 20, 52, 52), 12, theme::BG_SURFACE);
                theme::draw_rounded_rect(&mut canvas, Rect::new(cx - 26, 20, 52, 52), 12, theme::BORDER_SUBTLE);
                theme::draw_icon(&mut canvas, &mut icons, icon, cx, 46, 20, theme::TEXT_PRIMARY);
                theme::fill_rounded_rect(&mut canvas, Rect::new(cx - 28, 86, 56, 68), 14, theme::BG_SURFACE);
                theme::draw_icon(&mut canvas, &mut icons, icon, cx, 120, 48, theme::ACCENT_SKY);
                let (lw, _) = measure_text(label, 11, false);
                fonts.blit(&mut canvas, (cx - lw / 2, 162), label, 11, false, theme::TEXT_SECONDARY);
            }

            // Icon buttons: Settings & Refresh (idle, focused/hover, active).
            let states = [("Idle", false, false), ("Hover / Focus", false, true), ("Active", true, false)];
            for (idx, &(lbl, active, focused)) in states.iter().enumerate() {
                let x0 = 60 + idx as i32 * 260;
                fonts.blit(&mut canvas, (x0, 206), lbl, 14, true, theme::TEXT_SECONDARY);
                theme::draw_icon_button(&mut canvas, &mut icons, Rect::new(x0, 238, 40, 40), Icon::Gear, active, focused);
                theme::draw_icon_button(&mut canvas, &mut icons, Rect::new(x0 + 60, 238, 40, 40), Icon::Refresh, active, focused);
                theme::draw_icon_button(&mut canvas, &mut icons, Rect::new(x0 + 120, 238, 40, 40), Icon::Close, active, focused);
            }
            // Toggles: OFF, ON, Pending.
            fonts.blit(&mut canvas, (840, 206), "Toggles", 14, true, theme::TEXT_SECONDARY);
            theme::draw_toggle_switch(&mut canvas, 840, 245, Some(false), false);
            theme::draw_toggle_switch(&mut canvas, 904, 245, Some(true), false);
            theme::draw_toggle_switch(&mut canvas, 968, 245, None, false);
            save_ppm(&canvas, "icons_preview.ppm");
        }

        // 2) Full 1280x800 launcher + open Settings drawer preview.
        {
            let (win_w, win_h) = (1280u32, 800u32);
            let surf = sdl2::surface::Surface::new(win_w, win_h, PixelFormatEnum::RGBA8888).expect("surface");
            let mut canvas = surf.into_canvas().expect("canvas");
            let creator = canvas.texture_creator();
            let mut fonts = FontCache::new(&creator);
            let mut icons = theme::IconCache::new(&creator);
            canvas.set_draw_color(theme::BG_BASE);
            canvas.clear();
            let layout = compute_grid_layout(win_w, win_h);
            let pc_label = "Gaming PC · LAN 1.8 ms";
            let chrome = compute_chrome_layout(win_w, win_h, &layout, pc_label);
            theme::fill_vertical_gradient(
                &mut canvas,
                Rect::new(0, layout.viewport_top, win_w, 260),
                Color::RGB(14, 26, 46),
                theme::BG_BASE,
            );

            // Synthetic colorful alpha-rounded cover art (200x292).
            let make_cover = |c1: (u8, u8, u8), c2: (u8, u8, u8)| -> Texture<'_> {
                let (cw, ch) = (200u32, 292u32);
                let mut rgb = Vec::with_capacity((cw * ch * 3) as usize);
                for y in 0..ch {
                    let ty = y as f32 / ch as f32;
                    for x in 0..cw {
                        let tx = x as f32 / cw as f32;
                        let r = (f32::from(c1.0) * (1.0 - ty) + f32::from(c2.0) * ty + 35.0 * (tx - 0.5).abs()).clamp(0.0, 255.0) as u8;
                        let g = (f32::from(c1.1) * (1.0 - ty) + f32::from(c2.1) * ty + 20.0 * (1.0 - tx)).clamp(0.0, 255.0) as u8;
                        let b = (f32::from(c1.2) * (1.0 - ty) + f32::from(c2.2) * ty).clamp(0.0, 255.0) as u8;
                        rgb.extend_from_slice(&[r, g, b]);
                    }
                }
                let rgba = round_cover_rgba(&rgb, cw, ch);
                let mut tex = creator.create_texture_static(PixelFormatEnum::RGBA8888, cw, ch).expect("tex");
                tex.update(None, &rgba, cw as usize * 4).expect("update");
                tex.set_blend_mode(BlendMode::Blend);
                tex
            };
            let cov1 = make_cover((245, 165, 45), (140, 42, 92));
            let cov2 = make_cover((72, 185, 225), (28, 45, 128));
            let cov3 = make_cover((232, 232, 240), (120, 140, 170)); // bright cover to test scrim contrast!

            let card_radius = (layout.card_w / 14).clamp(10, 16);
            let entries: [(&str, &str, usize); 5] = [
                ("Desktop", "Stream your PC desktop", 0),
                ("Cyberpunk 2077", "Playing now", 1),
                ("Elden Ring", "Yesterday", 2),
                ("Bright Art Test", "2d ago", 3),
                ("Hollow Knight", "1w ago", 4),
            ];
            for (idx, &(title, sub, kind)) in entries.iter().enumerate() {
                let is_sel = idx == 1;
                let is_hover = idx == 2;
                let mut r = card_rect(idx, &layout, 0.0);
                if is_sel {
                    r.y -= 5;
                }
                theme::draw_shadow(&mut canvas, r, card_radius, if is_sel { 215 } else { 120 });
                if is_sel {
                    theme::draw_card_selection_glow(&mut canvas, r, card_radius);
                }
                match kind {
                    0 => {
                        theme::fill_rounded_vertical_gradient(&mut canvas, r, card_radius, Color::RGB(23, 52, 88), Color::RGB(10, 18, 32), true, true);
                        let c = r.center();
                        theme::fill_circle(&mut canvas, c.x(), r.y() + r.h * 36 / 100, r.w * 34 / 100, Color::RGBA(56, 189, 248, 34));
                        theme::draw_icon(&mut canvas, &mut icons, Icon::Monitor, c.x(), r.y() + r.h * 38 / 100, r.w * 44 / 100, theme::ACCENT_SKY);
                    }
                    1 => { let _ = canvas.copy(&cov1, None, Some(r)); }
                    2 => { let _ = canvas.copy(&cov2, None, Some(r)); }
                    3 => { let _ = canvas.copy(&cov3, None, Some(r)); }
                    _ => {
                        theme::fill_rounded_vertical_gradient(&mut canvas, r, card_radius, Color::RGB(64, 52, 96), Color::RGB(12, 16, 26), true, true);
                        let (mw, mh) = measure_text("HK", 68, true);
                        fonts.blit(&mut canvas, (r.x() + (r.w - mw) / 2, r.y() + r.h / 4 - mh / 2), "HK", 68, true, theme::ACCENT_VIOLET);
                    }
                }
                let scrim_h = 96.min(r.h);
                theme::fill_rounded_scrim(&mut canvas, Rect::new(r.x(), r.y() + r.h - scrim_h, r.w as u32, scrim_h as u32), card_radius, Color::RGBA(6, 9, 15, 242));
                if is_sel {
                    theme::draw_card_selection_frame(&mut canvas, r, card_radius);
                } else if is_hover {
                    theme::draw_rounded_stroke(&mut canvas, r, card_radius, 2.0, Color::RGBA(125, 211, 252, 220));
                } else {
                    theme::draw_rounded_rect(&mut canvas, r, card_radius, theme::BORDER_SUBTLE);
                }
                let sub_c = if idx == 1 { theme::ACCENT_EMERALD } else { theme::TEXT_MUTED };
                fonts.blit(&mut canvas, (r.x() + 12, r.y() + r.h - 50), title, 16, true, theme::TEXT_PRIMARY);
                fonts.blit(&mut canvas, (r.x() + 12, r.y() + r.h - 26), sub, 13, false, sub_c);
            }

            // Top bar with segmented filter track, Settings, and Refresh buttons.
            theme::fill_vertical_gradient(&mut canvas, Rect::new(0, 0, win_w, HEADER_H as u32), Color::RGBA(16, 22, 35, 250), Color::RGBA(10, 14, 23, 250));
            canvas.set_draw_color(theme::BORDER_SUBTLE);
            let _ = canvas.fill_rect(Rect::new(0, HEADER_H - 1, win_w, 1));
            theme::fill_rounded_rect(&mut canvas, Rect::new(24, HEADER_H / 2 - 15, 6, 30), 3, theme::ACCENT_SKY);
            let (_, bh) = measure_text(BRAND_TEXT, chrome.brand_px, true);
            fonts.blit(&mut canvas, (BRAND_X, (HEADER_H - bh) / 2), BRAND_TEXT, chrome.brand_px, true, theme::TEXT_PRIMARY);
            if let Some(pcr) = chrome.pc_rect {
                let rad = pcr.height() as i32 / 2;
                theme::fill_rounded_rect(&mut canvas, pcr, rad, Color::RGBA(28, 36, 52, 232));
                theme::draw_rounded_rect(&mut canvas, pcr, rad, theme::BORDER_CONTROL);
                theme::fill_circle(&mut canvas, pcr.x() + 18, pcr.center().y(), 4, theme::ACCENT_EMERALD);
                let (_, ph) = measure_text(pc_label, theme::PILL_PX, true);
                fonts.blit(&mut canvas, (pcr.x() + 30, pcr.y() + (pcr.height() as i32 - ph) / 2 + crate::font::visual_center_offset(theme::PILL_PX, true)), pc_label, theme::PILL_PX, true, theme::TEXT_PRIMARY);
            }
            let seg_pad = 3;
            let seg = Rect::new(
                chrome.filter_rects[0].x() - seg_pad,
                chrome.filter_rects[0].y() - seg_pad,
                (chrome.filter_rects[2].right() - chrome.filter_rects[0].x() + seg_pad * 2) as u32,
                chrome.filter_rects[0].height() + (seg_pad * 2) as u32,
            );
            let sr = (chrome.filter_rects[0].height() as i32 / 2) + seg_pad;
            theme::fill_rounded_rect(&mut canvas, seg, sr, theme::BG_SURFACE);
            theme::draw_rounded_rect(&mut canvas, seg, sr, theme::BORDER_CONTROL);
            for (i, r) in chrome.filter_rects.iter().enumerate() {
                let active = i == 0;
                if active {
                    theme::fill_rounded_rect(&mut canvas, *r, r.height() as i32 / 2, theme::ACCENT_SKY);
                }
                let lbl = FILTERS[i].label();
                let (lw, lh) = measure_text(lbl, theme::PILL_PX, true);
                let c = if active { theme::BG_BASE } else { theme::TEXT_SECONDARY };
                fonts.blit(&mut canvas, (r.x() + (r.w - lw) / 2, r.y() + (r.h - lh) / 2 + crate::font::visual_center_offset(theme::PILL_PX, true)), lbl, theme::PILL_PX, true, c);
            }
            theme::draw_icon_button(&mut canvas, &mut icons, chrome.settings_rect, Icon::Gear, false, true);
            theme::draw_icon_button(&mut canvas, &mut icons, chrome.refresh_rect, Icon::Refresh, false, false);

            // Footer (drawn before the drawer, matching real render order).
            canvas.set_draw_color(Color::RGBA(10, 14, 23, 248));
            let _ = canvas.fill_rect(Rect::new(0, layout.viewport_bottom, win_w, chrome.footer_h));
            canvas.set_draw_color(theme::BORDER_SUBTLE);
            let _ = canvas.fill_rect(Rect::new(0, layout.viewport_bottom, win_w, 1));
            fonts.blit(&mut canvas, (FOOTER_TITLE_X, layout.viewport_bottom + 9), "Cyberpunk 2077", 19, true, theme::TEXT_PRIMARY);
            fonts.blit(&mut canvas, (FOOTER_TITLE_X, layout.viewport_bottom + 36), "1080p · 90 Hz HEVC10 · Already running on the PC · press A to resume", 13, false, theme::ACCENT_EMERALD);

            // Save unobstructed launcher view first (segmented filter track + Settings & Refresh buttons).
            save_ppm(&canvas, "header_and_cards_preview.ppm");

            // Now overlay the open Settings drawer on top of the dimmed launcher.
            canvas.set_blend_mode(BlendMode::Blend);
            canvas.set_draw_color(Color::RGBA(0, 0, 0, 170));
            let _ = canvas.fill_rect(Rect::new(0, 0, win_w, win_h));
            let dlayout = drawer_layout(win_w, win_h);
            let panel = dlayout.panel;
            theme::fill_vertical_gradient(&mut canvas, panel, Color::RGB(16, 22, 34), Color::RGB(10, 14, 22));
            canvas.set_draw_color(theme::BORDER_SUBTLE);
            let _ = canvas.fill_rect(Rect::new(panel.x(), 0, 1, win_h));
            let (_, th) = measure_text("Settings", 22, true);
            fonts.blit(&mut canvas, (panel.x() + 24, (DRAWER_HEADER_H - th) / 2 - 8), "Settings", 22, true, theme::TEXT_PRIMARY);
            fonts.blit(&mut canvas, (panel.x() + 24, DRAWER_HEADER_H / 2 + 6), "Streaming from Gaming PC", 13, false, theme::TEXT_MUTED);
            theme::draw_icon_button(&mut canvas, &mut icons, dlayout.close, Icon::Close, false, false);
            for &(sy, label) in &dlayout.section_labels {
                fonts.blit(&mut canvas, (panel.x() + 22, sy + 4), label, 11, true, theme::TEXT_MUTED);
            }
            let p = prefs();
            let host = HostSettings { web: Some(false), virtual_display: Some(true), pending: None };
            for (i, (&row, &r)) in DRAWER_ROWS.iter().zip(&dlayout.rows).enumerate() {
                let focused = i == 0;
                if focused {
                    theme::fill_rounded_rect(&mut canvas, r, 12, Color::RGBA(56, 189, 248, 36));
                    theme::draw_rounded_stroke(&mut canvas, r, 12, 1.5, theme::with_alpha(theme::BORDER_FOCUS, 220));
                }
                let mid = r.y() + r.h / 2;
                let action_row = matches!(row, DrawerRow::SwitchPc | DrawerRow::Refresh);
                let ic = if focused || action_row { theme::ACCENT_SKY } else { theme::TEXT_SECONDARY };
                theme::draw_icon(&mut canvas, &mut icons, row.icon(), r.x() + 22, mid, 19, ic);
                let (_, tth) = measure_text(row.title(), 15, true);
                fonts.blit(&mut canvas, (r.x() + 44, mid - tth / 2), row.title(), 15, true, theme::TEXT_PRIMARY);
                match row.host_setting() {
                    Some(s) => {
                        theme::draw_toggle_switch(&mut canvas, r.right() - 12 - theme::TOGGLE_W, mid - theme::TOGGLE_H / 2, host.get(s), false);
                    }
                    None if action_row => {
                        theme::draw_icon(&mut canvas, &mut icons, Icon::ArrowRight, r.right() - 20, mid, 15, theme::TEXT_SECONDARY);
                    }
                    None => {
                        let val = p.value(row, &host);
                        let (vw, vh) = measure_text(&val, 14, false);
                        let vx = r.right() - 32 - vw;
                        let ac = if focused { theme::TEXT_PRIMARY } else { theme::with_alpha(theme::TEXT_MUTED, 165) };
                        theme::draw_icon(&mut canvas, &mut icons, Icon::ArrowLeft, vx - 14, mid, 13, ac);
                        fonts.blit(&mut canvas, (vx, mid - vh / 2), &val, 14, false, theme::ACCENT_SKY);
                        theme::draw_icon(&mut canvas, &mut icons, Icon::ArrowRight, r.right() - 18, mid, 13, ac);
                    }
                }
            }
            let bar_y = win_h as i32 - DRAWER_HINT_BAR_H;
            canvas.set_draw_color(theme::BORDER_SUBTLE);
            let _ = canvas.fill_rect(Rect::new(panel.x() + 16, bar_y, panel.width().saturating_sub(32), 1));
            fonts.blit(&mut canvas, (panel.x() + 22, bar_y + 10), "A / D-Pad Change  ·  B Close", 12, false, theme::TEXT_MUTED);

            save_ppm(&canvas, "launcher_preview.ppm");
        }
    }
}
