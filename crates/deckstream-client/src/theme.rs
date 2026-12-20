//! The OLED dark-glass look shared by the launcher, the PC picker and the status cards: one palette, anti-aliased
//! rounded shapes, gradients, toggles, pills and simple line icons, all drawn with plain SDL2 primitives.

use crate::font::{FontCache, measure_text};
use sdl2::pixels::Color;
use sdl2::rect::{Point, Rect};
use sdl2::render::{BlendMode, Canvas};
use sdl2::video::Window;

pub const BG_BASE: Color = Color::RGB(6, 9, 15);
pub const BG_SURFACE: Color = Color::RGB(14, 19, 29);
pub const BG_ELEVATED: Color = Color::RGB(22, 29, 43);
pub const BG_GLASS: Color = Color::RGBA(20, 27, 41, 222);
pub const BORDER_SUBTLE: Color = Color::RGBA(255, 255, 255, 26);
pub const BORDER_FOCUS: Color = Color::RGB(96, 205, 255);
pub const ACCENT_SKY: Color = Color::RGB(56, 189, 248);
pub const ACCENT_EMERALD: Color = Color::RGB(52, 211, 153);
pub const ACCENT_VIOLET: Color = Color::RGB(167, 139, 250);
pub const ACCENT_AMBER: Color = Color::RGB(251, 191, 36);
pub const ACCENT_CORAL: Color = Color::RGB(251, 113, 133);
pub const TEXT_PRIMARY: Color = Color::RGB(241, 245, 251);
pub const TEXT_SECONDARY: Color = Color::RGB(176, 188, 206);
pub const TEXT_MUTED: Color = Color::RGB(118, 132, 153);

/// `c` with alpha `a`.
pub const fn with_alpha(c: Color, a: u8) -> Color {
    Color::RGBA(c.r, c.g, c.b, a)
}

/// `c` with its alpha scaled by `k` (0..=1).
fn fade(c: Color, k: f32) -> Color {
    with_alpha(c, (f32::from(c.a) * k.clamp(0.0, 1.0)).round() as u8)
}

/// Linear mix of `a` and `b` at `t` (0 = `a`, 1 = `b`), alpha included.
pub fn mix(a: Color, b: Color, t: f32) -> Color {
    let t = t.clamp(0.0, 1.0);
    let l = |x: u8, y: u8| (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round() as u8;
    Color::RGBA(l(a.r, b.r), l(a.g, b.g), l(a.b, b.b), l(a.a, b.a))
}

/// For each of the `radius` rows of a rounded corner, top row first: how far in from the side the solid fill starts,
/// and the coverage (0..=1) of the one partly covered pixel just outside it.
pub fn corner_insets(radius: i32) -> Vec<(i32, f32)> {
    let r = radius.max(0);
    (0..r)
        .map(|row| {
            // Distance of the row's center from the circle's center, which sits `r` rows down.
            let dy = r as f32 - row as f32 - 0.5;
            let inset = r as f32 - (r as f32 * r as f32 - dy * dy).max(0.0).sqrt();
            let solid = inset.ceil() as i32;
            (solid, solid as f32 - inset)
        })
        .collect()
}

/// The largest radius `rect` can take: half its shorter side.
fn clamp_radius(rect: Rect, radius: i32) -> i32 {
    radius.max(0).min(rect.width().min(rect.height()) as i32 / 2)
}

/// Fills `rect` with corners of `radius` whose edges are anti-aliased.
pub fn fill_rounded_rect(canvas: &mut Canvas<Window>, rect: Rect, radius: i32, color: Color) {
    canvas.set_blend_mode(BlendMode::Blend);
    let r = clamp_radius(rect, radius);
    let (x, y, w, h) = (rect.x(), rect.y(), rect.width() as i32, rect.height() as i32);
    canvas.set_draw_color(color);
    let _ = canvas.fill_rect(Rect::new(x, y + r, w as u32, (h - 2 * r).max(0) as u32));
    if r == 0 {
        return;
    }
    let insets = corner_insets(r);
    let mut spans = Vec::with_capacity(2 * insets.len());
    for (row, &(solid, _)) in insets.iter().enumerate() {
        let span_w = (w - 2 * solid).max(0) as u32;
        if span_w > 0 {
            spans.push(Rect::new(x + solid, y + row as i32, span_w, 1));
            spans.push(Rect::new(x + solid, y + h - 1 - row as i32, span_w, 1));
        }
    }
    let _ = canvas.fill_rects(&spans);
    // The edge pixels, in a few alpha steps so they batch.
    for step in 1..=4u8 {
        let lo = f32::from(step - 1) / 4.0;
        let hi = f32::from(step) / 4.0;
        let points: Vec<Point> = insets
            .iter()
            .enumerate()
            .filter(|(_, (solid, cov))| *cov > lo && *cov <= hi && *solid > 0)
            .flat_map(|(row, &(solid, _))| {
                let (top, bottom) = (y + row as i32, y + h - 1 - row as i32);
                let (left, right) = (x + solid - 1, x + w - solid);
                [Point::new(left, top), Point::new(right, top), Point::new(left, bottom), Point::new(right, bottom)]
            })
            .collect();
        if !points.is_empty() {
            canvas.set_draw_color(fade(color, (lo + hi) / 2.0));
            let _ = canvas.draw_points(points.as_slice());
        }
    }
}

/// Paints what lies outside `rect`'s rounded corners in `bg`, so square artwork drawn into `rect` gets the same
/// anti-aliased corners as `fill_rounded_rect`.
pub fn mask_corners(canvas: &mut Canvas<Window>, rect: Rect, radius: i32, bg: Color) {
    canvas.set_blend_mode(BlendMode::Blend);
    let r = clamp_radius(rect, radius);
    let (x, y, w, h) = (rect.x(), rect.y(), rect.width() as i32, rect.height() as i32);
    let insets = corner_insets(r);
    let mut solid = Vec::with_capacity(4 * insets.len());
    for (row, &(inset, _)) in insets.iter().enumerate() {
        // The fully outside part of each corner row: everything left of the partly covered pixel.
        let outside = (inset - 1).max(0) as u32;
        if outside > 0 {
            let (top, bottom) = (y + row as i32, y + h - 1 - row as i32);
            solid.extend([
                Rect::new(x, top, outside, 1),
                Rect::new(x + w - outside as i32, top, outside, 1),
                Rect::new(x, bottom, outside, 1),
                Rect::new(x + w - outside as i32, bottom, outside, 1),
            ]);
        }
    }
    canvas.set_draw_color(bg);
    let _ = canvas.fill_rects(&solid);
    for step in 1..=4u8 {
        let lo = f32::from(step - 1) / 4.0;
        let hi = f32::from(step) / 4.0;
        // The edge pixel is `cov` inside the shape, so `1 - cov` of it shows the background.
        let points: Vec<Point> = insets
            .iter()
            .enumerate()
            .filter(|(_, (inset, cov))| *inset > 0 && 1.0 - *cov > lo && 1.0 - *cov <= hi)
            .flat_map(|(row, &(inset, _))| {
                let (top, bottom) = (y + row as i32, y + h - 1 - row as i32);
                let (left, right) = (x + inset - 1, x + w - inset);
                [Point::new(left, top), Point::new(right, top), Point::new(left, bottom), Point::new(right, bottom)]
            })
            .collect();
        if !points.is_empty() {
            canvas.set_draw_color(fade(bg, (lo + hi) / 2.0));
            let _ = canvas.draw_points(points.as_slice());
        }
    }
}

/// A 1 px anti-aliased outline of the rounded rect `fill_rounded_rect` fills.
pub fn draw_rounded_rect(canvas: &mut Canvas<Window>, rect: Rect, radius: i32, color: Color) {
    canvas.set_blend_mode(BlendMode::Blend);
    let r = clamp_radius(rect, radius);
    let (x, y, w, h) = (rect.x(), rect.y(), rect.width() as i32, rect.height() as i32);
    if w <= 0 || h <= 0 {
        return;
    }
    canvas.set_draw_color(color);
    let _ = canvas.fill_rects(&[
        Rect::new(x + r, y, (w - 2 * r).max(1) as u32, 1),
        Rect::new(x + r, y + h - 1, (w - 2 * r).max(1) as u32, 1),
        Rect::new(x, y + r, 1, (h - 2 * r).max(1) as u32),
        Rect::new(x + w - 1, y + r, 1, (h - 2 * r).max(1) as u32),
    ]);
    if r == 0 {
        return;
    }
    // Each corner pixel's coverage of a 1 px ring on the circle of radius r - 0.5, in four alpha steps.
    let mut buckets: [Vec<Point>; 4] = Default::default();
    let ring = r as f32 - 0.5;
    for dy in 0..r {
        for dx in 0..r {
            let fx = r as f32 - dx as f32 - 0.5;
            let fy = r as f32 - dy as f32 - 0.5;
            let cov = 1.0 - ((fx * fx + fy * fy).sqrt() - ring).abs();
            if cov <= 0.0 {
                continue;
            }
            let bucket = ((cov * 4.0).ceil() as usize).clamp(1, 4) - 1;
            let (l, t, rr, b) = (x + dx, y + dy, x + w - 1 - dx, y + h - 1 - dy);
            buckets[bucket].extend([Point::new(l, t), Point::new(rr, t), Point::new(l, b), Point::new(rr, b)]);
        }
    }
    for (i, points) in buckets.iter().enumerate() {
        if !points.is_empty() {
            canvas.set_draw_color(fade(color, (i as f32 + 0.5) / 4.0));
            let _ = canvas.draw_points(points.as_slice());
        }
    }
}

/// A filled anti-aliased circle.
pub fn fill_circle(canvas: &mut Canvas<Window>, cx: i32, cy: i32, radius: i32, color: Color) {
    let r = radius.max(1);
    fill_rounded_rect(canvas, Rect::new(cx - r, cy - r, (2 * r) as u32, (2 * r) as u32), r, color);
}

/// `rect` shaded from `top` to `bottom`, in bands of a few pixels so a full-screen gradient stays cheap.
pub fn fill_vertical_gradient(canvas: &mut Canvas<Window>, rect: Rect, top: Color, bottom: Color) {
    canvas.set_blend_mode(BlendMode::Blend);
    let h = rect.height() as i32;
    if h <= 0 {
        return;
    }
    let band = (h / 96).max(1);
    let mut y = 0;
    while y < h {
        let t = (y as f32 + band as f32 / 2.0) / h as f32;
        canvas.set_draw_color(mix(top, bottom, t));
        let _ = canvas.fill_rect(Rect::new(rect.x(), rect.y() + y, rect.width(), band.min(h - y) as u32));
        y += band;
    }
}

/// A soft drop shadow under `rect`: a few widening translucent rounded layers.
pub fn draw_shadow(canvas: &mut Canvas<Window>, rect: Rect, radius: i32, strength: u8) {
    for (spread, alpha) in [(10, strength / 6), (6, strength / 4), (3, strength / 3)] {
        let r = Rect::new(
            rect.x() - spread + 2,
            rect.y() - spread + 6,
            rect.width() + (2 * spread) as u32,
            rect.height() + (2 * spread) as u32,
        );
        fill_rounded_rect(canvas, r, radius + spread, Color::RGBA(0, 0, 0, alpha));
    }
}

/// A rounded frosted-glass panel with a hairline border.
pub fn draw_glass_panel(canvas: &mut Canvas<Window>, rect: Rect, radius: i32) {
    fill_rounded_rect(canvas, rect, radius, BG_GLASS);
    draw_rounded_rect(canvas, rect, radius, BORDER_SUBTLE);
}

/// A focus ring: a soft halo and a crisp 2 px border just outside `rect`.
pub fn draw_focus_ring(canvas: &mut Canvas<Window>, rect: Rect, radius: i32) {
    let grow = |r: Rect, by: i32| Rect::new(r.x() - by, r.y() - by, r.width() + (2 * by) as u32, r.height() + (2 * by) as u32);
    fill_rounded_rect(canvas, grow(rect, 7), radius + 7, with_alpha(BORDER_FOCUS, 34));
    draw_rounded_rect(canvas, grow(rect, 3), radius + 3, BORDER_FOCUS);
    draw_rounded_rect(canvas, grow(rect, 2), radius + 2, BORDER_FOCUS);
}

/// Size of the toggle `draw_toggle_switch` draws.
pub const TOGGLE_W: i32 = 46;
pub const TOGGLE_H: i32 = 26;

/// An iOS-style switch with its top-left corner at (`x`, `y`): emerald and knob right when on, grey and knob left
/// when off. `on == None` (not known yet) draws it amber with the knob centered.
pub fn draw_toggle_switch(canvas: &mut Canvas<Window>, x: i32, y: i32, on: Option<bool>, focused: bool) -> Rect {
    let track = Rect::new(x, y, TOGGLE_W as u32, TOGGLE_H as u32);
    let (fill, knob_x) = match on {
        Some(true) => (ACCENT_EMERALD, x + TOGGLE_W - TOGGLE_H / 2),
        Some(false) => (Color::RGB(58, 67, 84), x + TOGGLE_H / 2),
        None => (with_alpha(ACCENT_AMBER, 150), x + TOGGLE_W / 2),
    };
    if focused {
        draw_focus_ring(canvas, track, TOGGLE_H / 2);
    }
    fill_rounded_rect(canvas, track, TOGGLE_H / 2, fill);
    fill_circle(canvas, knob_x, y + TOGGLE_H / 2 + 1, TOGGLE_H / 2 - 3, Color::RGBA(0, 0, 0, 70));
    fill_circle(canvas, knob_x, y + TOGGLE_H / 2, TOGGLE_H / 2 - 3, TEXT_PRIMARY);
    track
}

/// Text size and padding of a pill.
pub const PILL_PX: u16 = 15;
pub const PILL_H: i32 = 34;
const PILL_PAD_X: i32 = 14;
const PILL_DOT: i32 = 8;

/// Width of the pill `draw_pill` draws for `label`, with or without a status dot.
pub fn pill_width(label: &str, dot: bool) -> i32 {
    let dot_w = if dot { PILL_DOT + 8 } else { 0 };
    measure_text(label, PILL_PX, true).0 + 2 * PILL_PAD_X + dot_w
}

/// How a pill is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PillStyle {
    /// Glass, as a status or an idle control.
    Glass,
    /// Filled with the accent, as the chosen tab.
    Active,
}

/// A rounded glass pill `rect` with an optional status dot in `accent` and a crisp label cut to fit. A focused or
/// hovered pill gets a focus ring.
#[allow(clippy::too_many_arguments)]
pub fn draw_pill(
    canvas: &mut Canvas<Window>,
    fonts: &mut FontCache<'_>,
    rect: Rect,
    label: &str,
    accent: Color,
    dot: bool,
    style: PillStyle,
    focused: bool,
) {
    let radius = rect.height() as i32 / 2;
    if focused {
        draw_focus_ring(canvas, rect, radius);
    }
    let (fill, text) = match style {
        PillStyle::Glass => (Color::RGBA(28, 36, 52, 225), TEXT_PRIMARY),
        PillStyle::Active => (accent, BG_BASE),
    };
    fill_rounded_rect(canvas, rect, radius, fill);
    if style == PillStyle::Glass {
        draw_rounded_rect(canvas, rect, radius, BORDER_SUBTLE);
    }
    let mut tx = rect.x() + PILL_PAD_X;
    if dot {
        fill_circle(canvas, tx + PILL_DOT / 2, rect.y() + rect.height() as i32 / 2, PILL_DOT / 2, accent);
        tx += PILL_DOT + 8;
    }
    let max_w = rect.x() + rect.width() as i32 - PILL_PAD_X - tx;
    let (_, th) = measure_text(label, PILL_PX, true);
    let ty = rect.y() + (rect.height() as i32 - th) / 2;
    fonts.draw_text_truncated(canvas, tx, ty, label, PILL_PX, true, max_w, text);
}

/// A key cap (`A`, `Y`, `Menu`) and what it does, as the footers show controls.
pub fn key_hint_width(key: &str, label: &str) -> i32 {
    key_cap_width(key) + 6 + measure_text(label, 14, false).0
}

fn key_cap_width(key: &str) -> i32 {
    (measure_text(key, 12, true).0 + 12).max(22)
}

/// Draws a key hint at (`x`, `y`) (22 px tall) and returns its width.
pub fn draw_key_hint(canvas: &mut Canvas<Window>, fonts: &mut FontCache<'_>, x: i32, y: i32, key: &str, label: &str) -> i32 {
    let cap = Rect::new(x, y, key_cap_width(key) as u32, 22);
    fill_rounded_rect(canvas, cap, 11, Color::RGB(46, 56, 75));
    fonts.draw_text_centered(canvas, cap, key, 12, true, TEXT_PRIMARY);
    let (_, lh) = measure_text(label, 14, false);
    fonts.draw_text(canvas, cap.right() + 6, y + (22 - lh) / 2, label, 14, false, TEXT_SECONDARY);
    key_hint_width(key, label)
}

/// Simple geometric line icons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    Monitor,
    Controller,
    Wifi,
    Gear,
    Plus,
    Refresh,
    Lock,
    Check,
    Close,
    ArrowLeft,
    ArrowRight,
}

/// A line `thickness` px wide from `a` to `b`.
fn thick_line(canvas: &mut Canvas<Window>, a: (f32, f32), b: (f32, f32), thickness: i32) {
    let half = thickness / 2;
    for ox in -half..=half {
        for oy in -half..=half {
            if ox * ox + oy * oy <= half * half + 1 {
                let _ = canvas.draw_line(
                    Point::new(a.0.round() as i32 + ox, a.1.round() as i32 + oy),
                    Point::new(b.0.round() as i32 + ox, b.1.round() as i32 + oy),
                );
            }
        }
    }
}

/// An arc of radius `r` around (`cx`, `cy`) from `start` to `end` degrees (0 = right, counter-clockwise on screen).
fn arc(canvas: &mut Canvas<Window>, cx: f32, cy: f32, r: f32, start: f32, end: f32, thickness: i32) {
    let steps = ((end - start).abs() / 6.0).ceil().max(2.0) as i32;
    let at = |deg: f32| {
        let rad = deg.to_radians();
        (cx + r * rad.cos(), cy - r * rad.sin())
    };
    let mut prev = at(start);
    for i in 1..=steps {
        let next = at(start + (end - start) * i as f32 / steps as f32);
        thick_line(canvas, prev, next, thickness);
        prev = next;
    }
}

/// Draws `icon` in a `size` x `size` box centered on (`cx`, `cy`).
pub fn draw_icon(canvas: &mut Canvas<Window>, icon: Icon, cx: i32, cy: i32, size: i32, color: Color) {
    canvas.set_blend_mode(BlendMode::Blend);
    canvas.set_draw_color(color);
    let s = size.max(8) as f32;
    let (x, y) = (cx as f32, cy as f32);
    let t = (size / 10).max(2);
    match icon {
        Icon::Monitor => {
            let (w, h) = (s * 0.9, s * 0.58);
            let screen = Rect::new((x - w / 2.0) as i32, (y - s * 0.42) as i32, w as u32, h as u32);
            for i in 0..t {
                let r = Rect::new(screen.x() + i, screen.y() + i, screen.width() - 2 * i as u32, screen.height() - 2 * i as u32);
                draw_rounded_rect(canvas, r, 3, color);
            }
            canvas.set_draw_color(color);
            let stand_top = screen.bottom() as f32;
            thick_line(canvas, (x, stand_top), (x, stand_top + s * 0.16), t);
            thick_line(canvas, (x - s * 0.22, stand_top + s * 0.2), (x + s * 0.22, stand_top + s * 0.2), t);
        }
        Icon::Controller => {
            let body = Rect::new((x - s * 0.46) as i32, (y - s * 0.24) as i32, (s * 0.92) as u32, (s * 0.5) as u32);
            fill_rounded_rect(canvas, body, (s * 0.22) as i32, color);
            let hole = Color::RGBA(0, 0, 0, 200);
            canvas.set_draw_color(hole);
            let arm = (s * 0.1).max(2.0) as i32;
            let (dx, dy) = ((x - s * 0.22) as i32, y as i32);
            let _ = canvas.fill_rect(Rect::new(dx - arm, dy - 1, (2 * arm) as u32, 3));
            let _ = canvas.fill_rect(Rect::new(dx - 1, dy - arm, 3, (2 * arm) as u32));
            fill_circle(canvas, (x + s * 0.18) as i32, (y - s * 0.04) as i32, (s * 0.05).max(1.5) as i32, hole);
            fill_circle(canvas, (x + s * 0.28) as i32, (y + s * 0.08) as i32, (s * 0.05).max(1.5) as i32, hole);
        }
        Icon::Wifi => {
            let base = y + s * 0.32;
            for (i, r) in [0.18f32, 0.36, 0.54].iter().enumerate() {
                arc(canvas, x, base, s * r, 45.0, 135.0, t.min(2 + i as i32 / 2));
            }
            fill_circle(canvas, x as i32, base as i32, (s * 0.07).max(2.0) as i32, color);
        }
        Icon::Gear => {
            let outer = s * 0.34;
            for k in 0..8 {
                let a = (k as f32 * 45.0).to_radians();
                let (c, sn) = (a.cos(), a.sin());
                thick_line(canvas, (x + c * outer, y - sn * outer), (x + c * s * 0.47, y - sn * s * 0.47), t + 2);
            }
            arc(canvas, x, y, outer, 0.0, 360.0, t + 1);
            arc(canvas, x, y, s * 0.13, 0.0, 360.0, t);
        }
        Icon::Plus => {
            thick_line(canvas, (x - s * 0.36, y), (x + s * 0.36, y), t + 1);
            thick_line(canvas, (x, y - s * 0.36), (x, y + s * 0.36), t + 1);
        }
        Icon::Refresh => {
            let r = s * 0.36;
            arc(canvas, x, y, r, 60.0, 330.0, t);
            // Arrowhead at the arc's start (60 degrees), pointing along the turn.
            let a = 60f32.to_radians();
            let tip = (x + r * a.cos(), y - r * a.sin());
            thick_line(canvas, tip, (tip.0 + s * 0.2, tip.1 - s * 0.02), t);
            thick_line(canvas, tip, (tip.0 + s * 0.04, tip.1 + s * 0.2), t);
        }
        Icon::Lock => {
            let body = Rect::new((x - s * 0.32) as i32, (y - s * 0.04) as i32, (s * 0.64) as u32, (s * 0.46) as u32);
            fill_rounded_rect(canvas, body, (s * 0.08) as i32, color);
            canvas.set_draw_color(color);
            arc(canvas, x, y - s * 0.04, s * 0.2, 0.0, 180.0, t);
        }
        Icon::Check => {
            thick_line(canvas, (x - s * 0.34, y), (x - s * 0.1, y + s * 0.26), t + 1);
            thick_line(canvas, (x - s * 0.1, y + s * 0.26), (x + s * 0.36, y - s * 0.26), t + 1);
        }
        Icon::Close => {
            thick_line(canvas, (x - s * 0.3, y - s * 0.3), (x + s * 0.3, y + s * 0.3), t + 1);
            thick_line(canvas, (x - s * 0.3, y + s * 0.3), (x + s * 0.3, y - s * 0.3), t + 1);
        }
        Icon::ArrowLeft => {
            thick_line(canvas, (x + s * 0.14, y - s * 0.3), (x - s * 0.16, y), t + 1);
            thick_line(canvas, (x - s * 0.16, y), (x + s * 0.14, y + s * 0.3), t + 1);
        }
        Icon::ArrowRight => {
            thick_line(canvas, (x - s * 0.14, y - s * 0.3), (x + s * 0.16, y), t + 1);
            thick_line(canvas, (x + s * 0.16, y), (x - s * 0.14, y + s * 0.3), t + 1);
        }
    }
}

/// A round icon button: glass, or the accent when active; a ring when focused.
pub fn draw_icon_button(canvas: &mut Canvas<Window>, rect: Rect, icon: Icon, active: bool, focused: bool) {
    let r = rect.width().min(rect.height()) as i32 / 2;
    if focused {
        draw_focus_ring(canvas, rect, r);
    }
    let (fill, ink) = if active { (ACCENT_SKY, BG_BASE) } else { (Color::RGBA(28, 36, 52, 225), TEXT_PRIMARY) };
    fill_rounded_rect(canvas, rect, r, fill);
    if !active {
        draw_rounded_rect(canvas, rect, r, BORDER_SUBTLE);
    }
    let c = rect.center();
    draw_icon(canvas, icon, c.x(), c.y(), (r as f32 * 1.1) as i32, ink);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corners_curve_inward_smoothly() {
        for r in [1, 4, 12, 24, 60] {
            let insets = corner_insets(r);
            assert_eq!(insets.len(), r as usize);
            // The top row is indented most, the inset never grows going down, and the last row is (nearly) flush.
            for pair in insets.windows(2) {
                assert!(pair[0].0 >= pair[1].0, "r={r}: {insets:?}");
            }
            assert!(insets[0].0 <= r && insets[r as usize - 1].0 <= 1, "r={r}: {insets:?}");
            assert!(insets.iter().all(|&(_, cov)| (0.0..1.0).contains(&cov)), "r={r}");
        }
        assert!(corner_insets(0).is_empty());
        // Partly covered edge pixels exist: the corner is anti-aliased, not stair-stepped.
        assert!(corner_insets(16).iter().any(|&(_, cov)| cov > 0.05 && cov < 0.95));
    }

    #[test]
    fn mixing_reaches_both_ends() {
        let (a, b) = (Color::RGBA(0, 10, 200, 255), Color::RGBA(200, 110, 0, 0));
        assert_eq!(mix(a, b, 0.0), a);
        assert_eq!(mix(a, b, 1.0), b);
        assert_eq!(mix(a, b, 0.5), Color::RGBA(100, 60, 100, 128));
        assert_eq!(mix(a, b, 7.0), b, "clamped");
    }

    #[test]
    fn pills_grow_with_their_label_and_dot() {
        assert!(pill_width("Running", false) > pill_width("All", false));
        assert_eq!(pill_width("All", true), pill_width("All", false) + PILL_DOT + 8);
        assert!(key_hint_width("Menu", "Settings") > key_hint_width("A", "Play"));
    }
}
