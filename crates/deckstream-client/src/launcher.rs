use crate::decoder;
use crate::hud::{draw_hud_pill, draw_text, draw_text_truncated, text_width};
use crate::net::{self, DecodedCover};
use crate::ui::{SdlApp, read_merged_controllers};
use anyhow::Result;
use deckstream_proto::packet::{LauncherApp, LauncherAppList, VideoCodec, buttons};
use sdl2::event::Event;
use sdl2::keyboard::Scancode;
use sdl2::mouse::MouseButton;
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

#[derive(Clone, Copy)]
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

/// Interactive Moonlight-style Steam Deck Game Launcher (Desktop + installed Steam games sorted by Last Played).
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
) -> Result<LauncherOutcome> {
    let path_label = net::classify_path(peer);
    let rtt_ms = probe_rtt.as_secs_f32() * 1000.0;

    // Start background cover-art loader (disk cache hits appear instantly; misses stream over UDP!)
    let cover_stop = Arc::new(AtomicBool::new(false));
    let cover_ids: Vec<u32> = catalog
        .apps
        .iter()
        .filter(|a| a.app_id != 0 && a.has_cover)
        .map(|a| a.app_id)
        .collect();
    let cover_rx = net::spawn_cover_fetcher(peer, psk.to_string(), cover_ids, Arc::clone(&cover_stop));

    let texture_creator = app.canvas.texture_creator();
    let mut cover_textures: HashMap<u32, Texture<'_>> = HashMap::new();

    let total_apps = catalog.apps.len();
    let mut selected: usize = initial_selected_app_id
        .and_then(|aid| catalog.apps.iter().position(|a| a.app_id == aid))
        .unwrap_or(0);

    // Scroll the initially selected game card into view (e.g., when returning from a game further down the grid).
    let (init_w, init_h) = app.canvas.output_size().unwrap_or((1280, 800));
    let init_layout = compute_grid_layout(init_w, init_h);
    let init_scroll = if total_apps > 0 {
        let sel_top = init_layout.origin_y
            + (selected / init_layout.cols) as i32 * (init_layout.card_h + init_layout.gap_y);
        let sel_bot = sel_top + init_layout.card_h;
        let visible_bot = init_layout.viewport_bottom - 16;
        let total_rows = total_apps.div_ceil(init_layout.cols).max(1) as i32;
        let content_h =
            init_layout.origin_y + total_rows * (init_layout.card_h + init_layout.gap_y) + 16;
        let max_scroll = (content_h - init_layout.viewport_bottom).max(0) as f32;
        if sel_bot > visible_bot {
            ((sel_bot - visible_bot).max(0) as f32).clamp(0.0, max_scroll)
        } else {
            0.0
        }
    } else {
        0.0
    };
    let mut scroll_y: f32 = init_scroll;
    let mut target_scroll_y: f32 = init_scroll;

    let mut preset_idx = QUALITY_PRESETS
        .iter()
        .position(|&(w, h, f, _)| w == profile.width && h == profile.height && f == profile.fps)
        .unwrap_or(0);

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

    let mut toast: Option<(String, Instant, Duration)> = None;
    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    // Wait for any held face buttons (e.g. LB+RB+A from returning from stream!) to release first
    let mut wait_release = read_merged_controllers(&app.controllers)
        .is_some_and(|g| (g.buttons & (buttons::A | buttons::B | buttons::X | buttons::Y | buttons::LB | buttons::RB)) != 0);

    // Smooth gamepad navigation repeat state
    let mut held_dir: Option<(i32, i32)> = None;
    let mut dir_pressed_at = Instant::now();
    let mut dir_last_step = Instant::now();
    let mut a_armed = !wait_release;
    let mut b_armed = !wait_release;
    let mut x_armed = !wait_release;
    let mut y_armed = !wait_release;
    let mut codec_armed = !wait_release;
    let mut last_click: Option<(usize, Instant)> = None;

    let outcome = loop {
        // Upload any newly decoded cover art textures (non-blocking, up to 3 per frame for silky 60+ fps!)
        for _ in 0..3 {
            match cover_rx.try_recv() {
                Ok(cov) => {
                    if let Some(tex) = upload_cover_texture(&texture_creator, &cov) {
                        cover_textures.insert(cov.app_id, tex);
                    }
                }
                Err(_) => break,
            }
        }

        let (win_w, win_h) = app.canvas.output_size().unwrap_or((1280, 800));
        let layout = compute_grid_layout(win_w, win_h);

        let mut move_delta: Option<(i32, i32)> = None;
        let mut trigger_launch = false;
        let mut trigger_refresh = false;
        let mut trigger_cycle_quality = false;
        let mut trigger_cycle_codec = false;
        let mut trigger_quit = false;

        let events: Vec<Event> = app.event_pump.poll_iter().collect();
        for ev in events {
            match ev {
                Event::Quit { .. } => {
                    trigger_quit = true;
                }
                Event::ControllerDeviceAdded { .. } | Event::ControllerDeviceRemoved { .. } => {
                    app.handle_controller_hotplug(&ev);
                }
                Event::KeyDown {
                    scancode: Some(sc),
                    keymod,
                    ..
                } => match sc {
                    Scancode::Left | Scancode::A => move_delta = Some((-1, 0)),
                    Scancode::Right | Scancode::D => move_delta = Some((1, 0)),
                    Scancode::Up | Scancode::W => move_delta = Some((0, -1)),
                    Scancode::Down | Scancode::S => move_delta = Some((0, 1)),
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
                Event::MouseWheel { y, .. } => {
                    target_scroll_y = (target_scroll_y - (y as f32) * 90.0).max(0.0);
                }
                Event::MouseButtonDown {
                    mouse_btn: MouseButton::Left,
                    x,
                    y,
                    ..
                } if (layout.viewport_top..=layout.viewport_bottom).contains(&y) => {
                    for idx in 0..total_apps {
                        let r = card_rect(idx, &layout, scroll_y);
                        if x >= r.x && x <= r.x + r.w && y >= r.y && y <= r.y + r.h {
                            let is_double = last_click.is_some_and(|(li, lt)| {
                                li == idx && lt.elapsed() < Duration::from_millis(550)
                            });
                            if selected == idx || is_double {
                                selected = idx;
                                trigger_launch = true;
                            } else {
                                selected = idx;
                                last_click = Some((idx, Instant::now()));
                            }
                            break;
                        }
                    }
                }
                _ => {}
            }
        }

        // Poll merged Steam Deck controllers
        if let Some(gp) = read_merged_controllers(&app.controllers) {
            let lb_rb = buttons::LB | buttons::RB;
            if (gp.buttons & (lb_rb | buttons::START | buttons::BACK))
                == (lb_rb | buttons::START | buttons::BACK)
            {
                trigger_quit = true;
            }

            if wait_release {
                if (gp.buttons & (buttons::A | buttons::B | buttons::X | buttons::Y | buttons::LB | buttons::RB)) == 0 {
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

                let cur_dir = if dx != 0 || dy != 0 {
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
            }
        }

        if trigger_quit {
            break LauncherOutcome::Quit;
        }
        if trigger_refresh {
            break LauncherOutcome::Refresh;
        }
        if trigger_cycle_codec && supported_codecs.len() > 1 {
            let cur_i = supported_codecs
                .iter()
                .position(|&c| c == profile.codec)
                .unwrap_or(0);
            profile.codec = supported_codecs[(cur_i + 1) % supported_codecs.len()];
            let desc = match profile.codec {
                VideoCodec::Hevc10 => "HEVC10 (10-BIT OLED ZERO-BANDING)",
                VideoCodec::Hevc => "HEVC (8-BIT ULTRA LOW-LAG)",
                VideoCodec::Av1 => "AV1 (NEXT-GEN COMPRESSION)",
                VideoCodec::H264 => "H264 (LEGACY COMPAT)",
            };
            toast = Some((format!("CODEC: {desc}"), Instant::now(), Duration::from_secs(2)));
        }
        if trigger_cycle_quality {
            preset_idx = (preset_idx + 1) % QUALITY_PRESETS.len();
            let (pw, ph, pfps, plabel) = QUALITY_PRESETS[preset_idx];
            profile.width = pw;
            profile.height = ph;
            profile.fps = pfps;
            toast = Some((
                format!("STREAM QUALITY: {plabel}"),
                Instant::now(),
                Duration::from_secs(2),
            ));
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

            // Ensure selected card is cleanly visible in viewport
            let sel_top = layout.origin_y + (selected / layout.cols) as i32 * (layout.card_h + layout.gap_y);
            let sel_bot = sel_top + layout.card_h;
            let visible_top = layout.viewport_top + 12;
            let visible_bot = layout.viewport_bottom - 16;
            if (sel_top as f32 - target_scroll_y) < visible_top as f32 {
                target_scroll_y = (sel_top - visible_top).max(0) as f32;
            } else if (sel_bot as f32 - target_scroll_y) > visible_bot as f32 {
                target_scroll_y = (sel_bot - visible_bot).max(0) as f32;
            }
        }

        if trigger_launch && total_apps > 0 {
            let chosen = &catalog.apps[selected];
            break LauncherOutcome::Launch {
                app_id: chosen.app_id,
                app_name: chosen.name.clone(),
                profile,
            };
        }

        // Clamp scroll bounds & interpolate smoothly
        let total_rows = total_apps.div_ceil(layout.cols).max(1) as i32;
        let content_h = layout.origin_y + total_rows * (layout.card_h + layout.gap_y) + 16;
        let max_scroll = (content_h - layout.viewport_bottom).max(0) as f32;
        target_scroll_y = target_scroll_y.clamp(0.0, max_scroll);
        scroll_y += (target_scroll_y - scroll_y) * 0.28;
        if (target_scroll_y - scroll_y).abs() < 0.5 {
            scroll_y = target_scroll_y;
        }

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
            let title_color = if is_sel {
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

            // Crisp hairline card border
            if !is_sel {
                app.canvas.set_draw_color(Color::RGBA(255, 255, 255, 34));
                let _ = app.canvas.draw_rect(r);
            }
        }

        // Scrollbar indicator if more than one screen of games
        if max_scroll > 1.0 {
            let track_h = (layout.viewport_bottom - layout.viewport_top - 24).max(40);
            let thumb_h = ((track_h as f32) * (track_h as f32 / (track_h as f32 + max_scroll)))
                .clamp(28.0, track_h as f32) as i32;
            let thumb_y = layout.viewport_top
                + 12
                + ((scroll_y / max_scroll) * (track_h - thumb_h) as f32) as i32;
            app.canvas.set_draw_color(Color::RGBA(255, 255, 255, 26));
            let _ = app.canvas.fill_rect(Rect::new(
                win_w as i32 - 10,
                layout.viewport_top + 12,
                4,
                track_h as u32,
            ));
            app.canvas.set_draw_color(Color::RGBA(56, 189, 248, 190));
            let _ = app
                .canvas
                .fill_rect(Rect::new(win_w as i32 - 10, thumb_y, 4, thumb_h as u32));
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
        draw_text(&mut app.canvas, 40, 22, 3, "DECKSTREAM", Color::RGB(242, 247, 255));
        let host_badge = format!(
            "{}  |  {} GAMES",
            catalog.host_name.to_ascii_uppercase(),
            catalog.apps.len().saturating_sub(1)
        );
        draw_text(&mut app.canvas, 242, 29, 1, &host_badge, Color::RGB(148, 163, 184));

        // Right header pills: Stream profile + Live Path/RTT
        let conn_text = format!("{} {:.1}MS", path_label, rtt_ms);
        let conn_accent = if rtt_ms < 8.0 {
            Color::RGB(72, 232, 152)
        } else if rtt_ms < 30.0 {
            Color::RGB(56, 189, 248)
        } else {
            Color::RGB(251, 191, 36)
        };
        let conn_w = (conn_text.chars().count() as i32) * 6 + 34;
        let conn_x = (win_w as i32 - conn_w - 24).max(400);
        draw_hud_pill(&mut app.canvas, conn_x, 22, 1, &conn_text, conn_accent);

        let prof_text = profile.short_label();
        let prof_w = (prof_text.chars().count() as i32) * 6 + 34;
        let prof_x = (conn_x - prof_w - 12).max(260);
        draw_hud_pill(
            &mut app.canvas,
            prof_x,
            22,
            1,
            &prof_text,
            Color::RGB(167, 139, 250),
        );

        // --- BOTTOM INFO & CONTROLS FOOTER ---
        let foot_h = (win_h as i32 - layout.viewport_bottom).max(40) as u32;
        app.canvas.set_draw_color(Color::RGBA(13, 19, 32, 248));
        let _ = app
            .canvas
            .fill_rect(Rect::new(0, layout.viewport_bottom, win_w, foot_h));
        app.canvas.set_draw_color(Color::RGBA(255, 255, 255, 28));
        let _ = app.canvas.fill_rect(Rect::new(0, layout.viewport_bottom, win_w, 1));

        if let Some(sel_app) = catalog.apps.get(selected) {
            let max_title_w = (win_w as i32 / 2).max(260);
            draw_text_truncated(
                &mut app.canvas,
                28,
                layout.viewport_bottom + 12,
                2,
                &sel_app.name,
                max_title_w,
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
                28,
                layout.viewport_bottom + 34,
                1,
                &status_txt,
                max_title_w,
                if sel_app.is_running {
                    Color::RGB(72, 232, 152)
                } else {
                    Color::RGB(148, 163, 184)
                },
            );
        }

        let hints = "[A] LAUNCH  [Y] QUALITY  [RB] CODEC  [X] REFRESH  [B] QUIT";
        let hints_w = text_width(hints, 1);
        draw_text(
            &mut app.canvas,
            (win_w as i32 - hints_w - 28).max(400),
            layout.viewport_bottom + 24,
            1,
            hints,
            Color::RGB(186, 202, 224),
        );

        // Optional toast pill (e.g. quality preset switch)
        if let Some((ref msg, ts, dur)) = toast {
            if ts.elapsed() < dur {
                let tw = (msg.chars().count() as i32) * 12 + 34;
                let tx = ((win_w as i32 - tw) / 2).max(20);
                draw_hud_pill(
                    &mut app.canvas,
                    tx,
                    layout.viewport_top + 14,
                    2,
                    msg,
                    Color::RGB(56, 189, 248),
                );
            } else {
                toast = None;
            }
        }

        app.canvas.present();
        std::thread::sleep(Duration::from_millis(12));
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
