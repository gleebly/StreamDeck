//! The OLED dark-glass look shared by the launcher, the PC picker and the status cards: one palette, anti-aliased
//! rounded shapes, continuous SDF focus rings, gradients, toggles, pills and analytical SDF line icons.

use crate::font::{FontCache, measure_text, visual_center_offset};
use sdl2::pixels::{Color, PixelFormatEnum};
use sdl2::rect::{Point, Rect};
use sdl2::render::{BlendMode, Canvas, RenderTarget, Texture, TextureCreator};
use sdl2::video::{Window, WindowContext};
use std::collections::HashMap;
use std::f32::consts::TAU;

pub const BG_BASE: Color = Color::RGB(7, 11, 20);
pub const BG_SURFACE: Color = Color::RGB(14, 19, 29);
pub const BG_ELEVATED: Color = Color::RGB(22, 29, 43);
pub const BG_GLASS: Color = Color::RGBA(20, 27, 41, 222);
pub const BORDER_SUBTLE: Color = Color::RGBA(255, 255, 255, 26);
pub const BORDER_CONTROL: Color = Color::RGB(134, 151, 177);
pub const BORDER_FOCUS: Color = Color::RGB(56, 189, 248);
pub const ACCENT_SKY: Color = Color::RGB(56, 189, 248);
pub const ACCENT_EMERALD: Color = Color::RGB(52, 211, 153);
pub const ACCENT_VIOLET: Color = Color::RGB(167, 139, 250);
pub const ACCENT_AMBER: Color = Color::RGB(251, 191, 36);
pub const ACCENT_CORAL: Color = Color::RGB(251, 113, 133);
pub const TEXT_PRIMARY: Color = Color::RGB(241, 245, 251);
pub const TEXT_SECONDARY: Color = Color::RGB(176, 188, 206);
pub const TEXT_MUTED: Color = Color::RGB(142, 156, 178);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UiMode {
    #[default]
    Auto,
    Handheld,
    Desktop,
    Tv,
}

impl UiMode {
    pub fn from_str_tag(tag: &str) -> Option<Self> {
        [Self::Auto, Self::Handheld, Self::Desktop, Self::Tv]
            .into_iter()
            .find(|mode| mode.tag() == tag)
    }

    pub fn tag(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Handheld => "handheld",
            Self::Desktop => "desktop",
            Self::Tv => "tv",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Handheld => "Handheld",
            Self::Desktop => "Desktop",
            Self::Tv => "TV",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Auto => Self::Handheld,
            Self::Handheld => Self::Desktop,
            Self::Desktop => Self::Tv,
            Self::Tv => Self::Auto,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UiScale {
    pub scale: f32,
    pub safe_margin_x: i32,
    pub safe_margin_y: i32,
    pub mode: UiMode,
}

impl UiScale {
    pub const ONE: Self = Self { scale: 1.0, safe_margin_x: 0, safe_margin_y: 0, mode: UiMode::Auto };

    pub fn compute(win_w: u32, win_h: u32, mode: UiMode) -> Self {
        let interpolate = |value: u32, sizes: [u32; 5]| {
            let scales = [0.85, 1.0, 1.18, 1.48, 2.0];
            for i in 1..sizes.len() {
                if value <= sizes[i] {
                    let t = value.saturating_sub(sizes[i - 1]) as f32 / (sizes[i] - sizes[i - 1]) as f32;
                    return scales[i - 1] + t * (scales[i] - scales[i - 1]);
                }
            }
            2.0
        };
        let base = interpolate(win_w, [960, 1280, 1920, 2560, 3840])
            .min(interpolate(win_h, [640, 800, 1080, 1440, 2160]));
        let (scale, safe_margin_x, safe_margin_y) = match mode {
            UiMode::Auto => (base, 0, 0),
            UiMode::Handheld => (base.clamp(0.9_f32, 1.25), 0, 0),
            UiMode::Desktop => ((0.92 * base).clamp(0.85, 1.85), 0, 0),
            UiMode::Tv => (
                (1.22 * base).clamp(1.15, 2.4),
                (win_w as f32 * 0.035) as i32,
                (win_h as f32 * 0.035) as i32,
            ),
        };
        Self { scale, safe_margin_x, safe_margin_y, mode }
    }

    pub fn px(self, base: i32) -> i32 {
        (base as f32 * self.scale).round() as i32
    }

    pub fn u32_px(self, base: u32) -> u32 {
        (base as f32 * self.scale).round() as u32
    }

    pub fn font_px(self, base: u16) -> u16 {
        (f32::from(base) * self.scale).round() as u16
    }
}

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

fn grow_rect(r: Rect, by: i32) -> Rect {
    Rect::new(
        r.x() - by,
        r.y() - by,
        r.width() + (2 * by) as u32,
        r.height() + (2 * by) as u32,
    )
}

/// Fills `rect` with corners of `radius` whose edges are anti-aliased.
pub fn fill_rounded_rect<R: RenderTarget>(canvas: &mut Canvas<R>, rect: Rect, radius: i32, color: Color) {
    canvas.set_blend_mode(BlendMode::Blend);
    let r = clamp_radius(rect, radius);
    let (x, y, w, h) = (rect.x(), rect.y(), rect.width() as i32, rect.height() as i32);
    if w <= 0 || h <= 0 {
        return;
    }
    canvas.set_draw_color(color);
    if h > 2 * r {
        let _ = canvas.fill_rect(Rect::new(x, y + r, w as u32, (h - 2 * r) as u32));
    }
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

/// Fills `rect` with a smooth vertical gradient (`top` -> `bottom`) and optional rounded top/bottom corners.
pub fn fill_rounded_vertical_gradient<R: RenderTarget>(
    canvas: &mut Canvas<R>,
    rect: Rect,
    radius: i32,
    top: Color,
    bottom: Color,
    round_top: bool,
    round_bottom: bool,
) {
    canvas.set_blend_mode(BlendMode::Blend);
    let (x, y, w, h) = (rect.x(), rect.y(), rect.width() as i32, rect.height() as i32);
    if w <= 0 || h <= 0 {
        return;
    }
    let r = clamp_radius(rect, radius);
    let r_top = if round_top { r } else { 0 };
    let r_bot = if round_bottom { r } else { 0 };
    let insets_top = if r_top > 0 { corner_insets(r_top) } else { Vec::new() };
    let insets_bot = if r_bot > 0 { corner_insets(r_bot) } else { Vec::new() };

    for row in 0..h {
        let t = (row as f32 + 0.5) / h as f32;
        let c = mix(top, bottom, t);
        let (solid, cov) = if row < r_top {
            insets_top[row as usize]
        } else if row >= h - r_bot {
            insets_bot[(h - 1 - row) as usize]
        } else {
            (0, 0.0)
        };
        let span_w = (w - 2 * solid).max(0) as u32;
        if span_w > 0 && c.a > 0 {
            canvas.set_draw_color(c);
            let _ = canvas.fill_rect(Rect::new(x + solid, y + row, span_w, 1));
        }
        if solid > 0 && cov > 0.02 && c.a > 0 {
            canvas.set_draw_color(fade(c, cov));
            let pts = [Point::new(x + solid - 1, y + row), Point::new(x + w - solid, y + row)];
            let _ = canvas.draw_points(pts.as_slice());
        }
    }
}

/// Smooth bottom caption scrim rounded on the bottom corners, ramping opacity with `t^1.6` so titles remain legible
/// over bright cover art without a harsh top edge.
pub fn fill_rounded_scrim<R: RenderTarget>(canvas: &mut Canvas<R>, rect: Rect, radius: i32, bottom_color: Color) {
    canvas.set_blend_mode(BlendMode::Blend);
    let (x, y, w, h) = (rect.x(), rect.y(), rect.width() as i32, rect.height() as i32);
    if w <= 0 || h <= 0 {
        return;
    }
    let r_bot = clamp_radius(rect, radius);
    let insets_bot = if r_bot > 0 { corner_insets(r_bot) } else { Vec::new() };

    for row in 0..h {
        let t = (row as f32 + 0.5) / h as f32;
        let k = t.powf(1.6);
        let c = fade(bottom_color, k);
        if c.a == 0 {
            continue;
        }
        let (solid, cov) = if row >= h - r_bot {
            insets_bot[(h - 1 - row) as usize]
        } else {
            (0, 0.0)
        };
        let span_w = (w - 2 * solid).max(0) as u32;
        if span_w > 0 {
            canvas.set_draw_color(c);
            let _ = canvas.fill_rect(Rect::new(x + solid, y + row, span_w, 1));
        }
        if solid > 0 && cov > 0.02 {
            canvas.set_draw_color(fade(c, cov));
            let pts = [Point::new(x + solid - 1, y + row), Point::new(x + w - solid, y + row)];
            let _ = canvas.draw_points(pts.as_slice());
        }
    }
}

/// A 1 px anti-aliased outline of the rounded rect `fill_rounded_rect` fills.
pub fn draw_rounded_rect<R: RenderTarget>(canvas: &mut Canvas<R>, rect: Rect, radius: i32, color: Color) {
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

/// A single continuous anti-aliased rounded border of width `thickness` pixels (`1.0..=8.0`), centered along `rect`'s
/// outer band inward so straight edges and circular arcs meet seamlessly with zero gaps or double-ring seams.
pub fn draw_rounded_stroke<R: RenderTarget>(
    canvas: &mut Canvas<R>,
    rect: Rect,
    radius: i32,
    thickness: f32,
    color: Color,
) {
    let t = thickness.clamp(1.0, 8.0);
    if t <= 1.05 {
        draw_rounded_rect(canvas, rect, radius, color);
        return;
    }
    canvas.set_blend_mode(BlendMode::Blend);
    let r = clamp_radius(rect, radius);
    let (x, y, w, h) = (rect.x(), rect.y(), rect.width() as i32, rect.height() as i32);
    if w <= 0 || h <= 0 || color.a == 0 {
        return;
    }
    let solid_px = t.floor() as i32;
    let frac = (t - solid_px as f32).clamp(0.0, 1.0);
    let span_r = r.max(t.ceil() as i32).min(w.min(h) / 2);

    // Straight sides: solid core plus optional fractional inner edge row/col.
    let top_w = (w - 2 * span_r).max(0) as u32;
    let side_h = (h - 2 * span_r).max(0) as u32;
    canvas.set_draw_color(color);
    let mut solid_rects = Vec::with_capacity(4);
    if top_w > 0 && solid_px > 0 {
        solid_rects.push(Rect::new(x + span_r, y, top_w, solid_px as u32));
        solid_rects.push(Rect::new(x + span_r, y + h - solid_px, top_w, solid_px as u32));
    }
    if side_h > 0 && solid_px > 0 {
        solid_rects.push(Rect::new(x, y + span_r, solid_px as u32, side_h));
        solid_rects.push(Rect::new(x + w - solid_px, y + span_r, solid_px as u32, side_h));
    }
    if !solid_rects.is_empty() {
        let _ = canvas.fill_rects(&solid_rects);
    }
    if frac > 0.04 {
        canvas.set_draw_color(fade(color, frac));
        let mut edge_rects = Vec::with_capacity(4);
        if top_w > 0 {
            edge_rects.push(Rect::new(x + span_r, y + solid_px, top_w, 1));
            edge_rects.push(Rect::new(x + span_r, y + h - 1 - solid_px, top_w, 1));
        }
        if side_h > 0 {
            edge_rects.push(Rect::new(x + solid_px, y + span_r, 1, side_h));
            edge_rects.push(Rect::new(x + w - 1 - solid_px, y + span_r, 1, side_h));
        }
        if !edge_rects.is_empty() {
            let _ = canvas.fill_rects(&edge_rects);
        }
    }

    // Continuous circular SDF ring across all four corners in 8 alpha buckets.
    let mut buckets: [Vec<Point>; 8] = Default::default();
    let half_t = t * 0.5;
    let ring = (r as f32 - half_t).max(0.0);
    for dy in 0..span_r {
        for dx in 0..span_r {
            let fx = (span_r as f32 - dx as f32 - 0.5) - (span_r - r) as f32;
            let fy = (span_r as f32 - dy as f32 - 0.5) - (span_r - r) as f32;
            let dist = if fx > 0.0 && fy > 0.0 {
                (fx * fx + fy * fy).sqrt()
            } else {
                // Straight overlap area inside the `span_r` corner box when `t > r`.
                fx.max(fy)
            };
            let cov = (half_t + 0.5 - (dist - ring).abs()).clamp(0.0, 1.0);
            if cov <= 0.02 {
                continue;
            }
            let bucket = ((cov * 8.0).ceil() as usize).clamp(1, 8) - 1;
            let (l, tp, rr, b) = (x + dx, y + dy, x + w - 1 - dx, y + h - 1 - dy);
            buckets[bucket].extend([Point::new(l, tp), Point::new(rr, tp), Point::new(l, b), Point::new(rr, b)]);
        }
    }
    for (i, points) in buckets.iter().enumerate() {
        if !points.is_empty() {
            canvas.set_draw_color(fade(color, (i as f32 + 0.5) / 8.0));
            let _ = canvas.draw_points(points.as_slice());
        }
    }
}

/// A filled anti-aliased circle.
pub fn fill_circle<R: RenderTarget>(canvas: &mut Canvas<R>, cx: i32, cy: i32, radius: i32, color: Color) {
    let r = radius.max(1);
    fill_rounded_rect(canvas, Rect::new(cx - r, cy - r, (2 * r) as u32, (2 * r) as u32), r, color);
}

/// `rect` shaded from `top` to `bottom`, in bands of a few pixels so a full-screen gradient stays cheap.
pub fn fill_vertical_gradient<R: RenderTarget>(canvas: &mut Canvas<R>, rect: Rect, top: Color, bottom: Color) {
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
pub fn draw_shadow<R: RenderTarget>(canvas: &mut Canvas<R>, rect: Rect, radius: i32, strength: u8) {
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
pub fn draw_glass_panel<R: RenderTarget>(canvas: &mut Canvas<R>, rect: Rect, radius: i32) {
    fill_rounded_rect(canvas, rect, radius, BG_GLASS);
    draw_rounded_rect(canvas, rect, radius, BORDER_SUBTLE);
}

/// A continuous concentric focus ring: a soft ambient halo and a crisp 2.5 px border outside `rect`.
pub fn draw_focus_ring<R: RenderTarget>(canvas: &mut Canvas<R>, rect: Rect, radius: i32) {
    draw_rounded_stroke(canvas, grow_rect(rect, 5), radius + 5, 4.5, with_alpha(ACCENT_SKY, 34));
    draw_rounded_stroke(canvas, grow_rect(rect, 2), radius + 2, 2.5, BORDER_FOCUS);
}

/// Soft concentric outer halo drawn **behind** a selected poster card's alpha-rounded artwork.
pub fn draw_card_selection_glow<R: RenderTarget>(canvas: &mut Canvas<R>, rect: Rect, radius: i32) {
    draw_rounded_stroke(canvas, grow_rect(rect, 8), radius + 8, 5.0, with_alpha(ACCENT_SKY, 18));
    draw_rounded_stroke(canvas, grow_rect(rect, 5), radius + 5, 5.0, with_alpha(ACCENT_SKY, 44));
}

/// Crisp continuous selection border drawn **on top of** a selected poster card's artwork and scrim.
pub fn draw_card_selection_frame<R: RenderTarget>(canvas: &mut Canvas<R>, rect: Rect, radius: i32) {
    draw_rounded_rect(canvas, rect, radius, Color::RGBA(255, 255, 255, 58));
    draw_rounded_stroke(canvas, grow_rect(rect, 3), radius + 3, 3.0, BORDER_FOCUS);
}

/// Size of the toggle `draw_toggle_switch` draws.
pub const TOGGLE_W: i32 = 46;
pub const TOGGLE_H: i32 = 26;

/// An iOS-style switch with its top-left corner at (`x`, `y`): emerald and knob right when on, bordered dark slate
/// with knob left when off (meeting WCAG 1.4.11 3:1 boundary contrast). `on == None` draws amber with knob centered.
pub fn draw_toggle_switch<R: RenderTarget>(canvas: &mut Canvas<R>, x: i32, y: i32, on: Option<bool>, focused: bool) -> Rect {
    draw_toggle_switch_scaled(canvas, x, y, on, focused, UiScale::ONE)
}

pub fn draw_toggle_switch_scaled<R: RenderTarget>(
    canvas: &mut Canvas<R>, x: i32, y: i32, on: Option<bool>, focused: bool, scale: UiScale,
) -> Rect {
    let width = scale.px(TOGGLE_W);
    let height = scale.px(TOGGLE_H);
    let track = Rect::new(x, y, width as u32, height as u32);
    let (fill, border, knob_x) = match on {
        Some(true) => (ACCENT_EMERALD, None, x + width - height / 2),
        Some(false) => (Color::RGB(46, 56, 74), Some(Color::RGB(122, 138, 162)), x + height / 2),
        None => (with_alpha(ACCENT_AMBER, 175), None, x + width / 2),
    };
    if focused {
        draw_focus_ring(canvas, track, height / 2);
    }
    fill_rounded_rect(canvas, track, height / 2, fill);
    if let Some(bc) = border {
        draw_rounded_rect(canvas, track, height / 2, bc);
    }
    fill_circle(canvas, knob_x, y + height / 2 + 1, height / 2 - scale.px(3), Color::RGBA(0, 0, 0, 70));
    fill_circle(canvas, knob_x, y + height / 2, height / 2 - scale.px(3), TEXT_PRIMARY);
    track
}

/// Text size and padding of a pill.
pub const PILL_PX: u16 = 15;
pub const PILL_H: i32 = 34;
const PILL_PAD_X: i32 = 14;
const PILL_DOT: i32 = 8;

/// Width of the pill `draw_pill` draws for `label`, with or without a status dot.
pub fn pill_width(label: &str, dot: bool) -> i32 {
    pill_width_scaled(label, dot, UiScale::ONE)
}

pub fn pill_width_scaled(label: &str, dot: bool, scale: UiScale) -> i32 {
    let dot_w = if dot { scale.px(PILL_DOT) + scale.px(8) } else { 0 };
    measure_text(label, scale.font_px(PILL_PX), true).0 + 2 * scale.px(PILL_PAD_X) + dot_w
}

/// How a pill is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PillStyle {
    /// Glass, as a status or an idle control.
    Glass,
    /// Filled with the accent, as the chosen tab.
    Active,
    /// Borderless segment inside a recessed segmented control track.
    Segment,
}

/// A rounded glass pill `rect` with an optional status dot in `accent` and a crisp label cut to fit. A focused or
/// hovered pill gets a focus ring (or subtle wash when `style == PillStyle::Segment`).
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
    draw_pill_scaled(canvas, fonts, rect, label, accent, dot, style, focused, UiScale::ONE);
}

#[allow(clippy::too_many_arguments)]
pub fn draw_pill_scaled(
    canvas: &mut Canvas<Window>,
    fonts: &mut FontCache<'_>,
    rect: Rect,
    label: &str,
    accent: Color,
    dot: bool,
    style: PillStyle,
    focused: bool,
    scale: UiScale,
) {
    let pad = scale.px(PILL_PAD_X);
    let dot_size = scale.px(PILL_DOT);
    let font = scale.font_px(PILL_PX);
    let radius = rect.height() as i32 / 2;
    if focused && style != PillStyle::Segment {
        draw_focus_ring(canvas, rect, radius);
    }
    let (fill, text, border) = match style {
        PillStyle::Glass => (
            Color::RGBA(28, 36, 52, 232),
            TEXT_PRIMARY,
            Some(BORDER_CONTROL),
        ),
        PillStyle::Active => (accent, BG_BASE, None),
        PillStyle::Segment if focused => (Color::RGBA(255, 255, 255, 22), TEXT_PRIMARY, None),
        PillStyle::Segment => (Color::RGBA(0, 0, 0, 0), TEXT_SECONDARY, None),
    };
    if fill.a > 0 {
        fill_rounded_rect(canvas, rect, radius, fill);
    }
    if let Some(bc) = border {
        draw_rounded_rect(canvas, rect, radius, bc);
    }
    let mut tx = rect.x() + pad;
    if dot {
        fill_circle(canvas, tx + dot_size / 2, rect.y() + rect.height() as i32 / 2, dot_size / 2, accent);
        tx += dot_size + scale.px(8);
    }
    let max_w = rect.x() + rect.width() as i32 - pad - tx;
    let (_, th) = measure_text(label, font, true);
    let ty = rect.y() + (rect.height() as i32 - th) / 2 + visual_center_offset(font, true);
    fonts.draw_text_truncated(canvas, tx, ty, label, font, true, max_w, text);
}

/// A key cap (`A`, `Y`, `Menu`) and what it does, as the footers show controls.
pub fn key_hint_width(key: &str, label: &str) -> i32 {
    key_hint_width_scaled(key, label, UiScale::ONE)
}

pub fn key_hint_width_scaled(key: &str, label: &str, scale: UiScale) -> i32 {
    key_cap_width(key, scale) + scale.px(6) + measure_text(label, scale.font_px(14), false).0
}

fn key_cap_width(key: &str, scale: UiScale) -> i32 {
    (measure_text(key, scale.font_px(12), true).0 + scale.px(12)).max(scale.px(22))
}

/// Draws a key hint at (`x`, `y`) (22 px tall) and returns its width.
pub fn draw_key_hint(canvas: &mut Canvas<Window>, fonts: &mut FontCache<'_>, x: i32, y: i32, key: &str, label: &str) -> i32 {
    draw_key_hint_scaled(canvas, fonts, x, y, key, label, UiScale::ONE)
}

pub fn draw_key_hint_scaled(
    canvas: &mut Canvas<Window>, fonts: &mut FontCache<'_>, x: i32, y: i32,
    key: &str, label: &str, scale: UiScale,
) -> i32 {
    let cap = Rect::new(x, y, key_cap_width(key, scale) as u32, scale.u32_px(22));
    fill_rounded_rect(canvas, cap, scale.px(11), Color::RGB(40, 50, 68));
    draw_rounded_rect(canvas, cap, scale.px(11), BORDER_CONTROL);
    fonts.draw_text_centered(canvas, cap, key, scale.font_px(12), true, TEXT_PRIMARY);
    let label_px = scale.font_px(14);
    let (_, lh) = measure_text(label, label_px, false);
    fonts.draw_text(
        canvas,
        cap.right() + scale.px(6),
        y + (scale.px(22) - lh) / 2 + visual_center_offset(label_px, false),
        label,
        label_px,
        false,
        TEXT_SECONDARY,
    );
    key_hint_width_scaled(key, label, scale)
}

/// Analytical SDF icons rasterized with 2×2 subpixel supersampling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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
    Resolution,
    Chip,
    Gauge,
    Timer,
    Activity,
    Search,
    Download,
    Fullscreen,
    Sparkles,
}

#[cfg(test)]
pub const ALL_ICONS: [Icon; 20] = [
    Icon::Monitor,
    Icon::Controller,
    Icon::Wifi,
    Icon::Gear,
    Icon::Plus,
    Icon::Refresh,
    Icon::Lock,
    Icon::Check,
    Icon::Close,
    Icon::ArrowLeft,
    Icon::ArrowRight,
    Icon::Resolution,
    Icon::Chip,
    Icon::Gauge,
    Icon::Timer,
    Icon::Activity,
    Icon::Search,
    Icon::Download,
    Icon::Fullscreen,
    Icon::Sparkles,
];

// ============================================================================
// Pure-Rust Analytical SDF Primitives (normalized [-1, 1] coords, +y down)
// ============================================================================

#[inline]
fn smin(a: f32, b: f32, k: f32) -> f32 {
    if k <= 0.0 {
        return a.min(b);
    }
    let h = (k - (a - b).abs()).max(0.0) / k;
    a.min(b) - h * h * k * 0.25
}

#[inline]
fn sd_circle(u: f32, v: f32, cx: f32, cy: f32, r: f32) -> f32 {
    ((u - cx).powi(2) + (v - cy).powi(2)).sqrt() - r
}

#[inline]
fn sd_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let (pax, pay) = (px - ax, py - ay);
    let (bax, bay) = (bx - ax, by - ay);
    let denom = (bax * bax + bay * bay).max(1e-8);
    let h = ((pax * bax + pay * bay) / denom).clamp(0.0, 1.0);
    ((pax - bax * h).powi(2) + (pay - bay * h).powi(2)).sqrt()
}

#[inline]
fn sd_rounded_box(u: f32, v: f32, cx: f32, cy: f32, hw: f32, hh: f32, r: f32) -> f32 {
    let qx = (u - cx).abs() - (hw - r);
    let qy = (v - cy).abs() - (hh - r);
    let out_x = qx.max(0.0);
    let out_y = qy.max(0.0);
    (out_x * out_x + out_y * out_y).sqrt() + qx.max(qy).min(0.0) - r
}

/// Signed distance to a symmetric horizontal trapezoid spanning `x ∈ [x0, x1]`, half-widths `w0` at `x0` and `w1` at `x1`.
#[inline]
fn sd_trapezoid_x(px: f32, py: f32, x0: f32, x1: f32, w0: f32, w1: f32) -> f32 {
    let ay = py.abs();
    let d_side = sd_segment(px, ay, x0, w0, x1, w1);
    let d_left = sd_segment(px, ay, x0, 0.0, x0, w0);
    let d_right = sd_segment(px, ay, x1, 0.0, x1, w1);
    let d_edge = d_side.min(d_left).min(d_right);
    let inside = if px >= x0 && px <= x1 {
        let t = (px - x0) / (x1 - x0).max(1e-6);
        ay <= w0 + (w1 - w0) * t
    } else {
        false
    };
    if inside { -d_edge } else { d_edge }
}

/// Signed distance to a circular arc centered `(cx, cy)`, radius `r`, spanning clockwise screen angles
/// `[start_deg, end_deg]` (0° = right, 90° = down). `start_deg` must be <= `end_deg`.
fn sd_arc(u: f32, v: f32, cx: f32, cy: f32, r: f32, start_deg: f32, end_deg: f32) -> f32 {
    let px = u - cx;
    let py = v - cy;
    let span = end_deg - start_deg;
    let mid_rad = (start_deg + span * 0.5).to_radians();
    let half_rad = (span * 0.5).to_radians();
    // Rotate point so arc midpoint sits along +x.
    let (cm, sm) = (mid_rad.cos(), mid_rad.sin());
    let rx = px * cm + py * sm;
    let ry = (-px * sm + py * cm).abs();
    let (scx, scy) = (half_rad.cos(), half_rad.sin());
    if scy * rx > scx * ry {
        ((rx * rx + ry * ry).sqrt() - r).abs()
    } else {
        ((rx - scx * r).powi(2) + (ry - scy * r).powi(2)).sqrt()
    }
}

/// Exact signed distance to a filled triangle `(a, b, c)`.
fn sd_triangle(px: f32, py: f32, a: (f32, f32), b: (f32, f32), c: (f32, f32)) -> f32 {
    let e0 = (b.0 - a.0, b.1 - a.1);
    let e1 = (c.0 - b.0, c.1 - b.1);
    let e2 = (a.0 - c.0, a.1 - c.1);
    let v0 = (px - a.0, py - a.1);
    let v1 = (px - b.0, py - b.1);
    let v2 = (px - c.0, py - c.1);
    let edge_d = |e: (f32, f32), vp: (f32, f32)| {
        let t = ((vp.0 * e.0 + vp.1 * e.1) / (e.0 * e.0 + e.1 * e.1).max(1e-8)).clamp(0.0, 1.0);
        let qx = vp.0 - e.0 * t;
        let qy = vp.1 - e.1 * t;
        qx * qx + qy * qy
    };
    let s = (e0.0 * e2.1 - e0.1 * e2.0).signum();
    let d0 = edge_d(e0, v0);
    let d1 = edge_d(e1, v1);
    let d2 = edge_d(e2, v2);
    let s0 = s * (v0.0 * e0.1 - v0.1 * e0.0);
    let s1 = s * (v1.0 * e1.1 - v1.1 * e1.0);
    let s2 = s * (v2.0 * e2.1 - v2.1 * e2.0);
    let d = d0.min(d1).min(d2).sqrt();
    if s0.min(s1).min(s2) >= 0.0 { -d } else { d }
}

fn icon_sdf(icon: Icon, u: f32, v: f32, hw: f32) -> f32 {
    match icon {
        Icon::Gear => {
            // Precision 8-tooth hollow cog strictly within [-0.80, 0.80] so edges never clip at small sizes.
            let r = (u * u + v * v).sqrt();
            let theta = v.atan2(u);
            let sector = TAU / 8.0;
            let a = (theta + sector * 0.5).rem_euclid(sector) - sector * 0.5;
            let lx = r * a.cos();
            let ly = (r * a.sin()).abs();
            let d_tooth = sd_trapezoid_x(lx, ly, 0.50, 0.76, 0.135, 0.095) - 0.04;
            let d_body = r - 0.58;
            let d_outer = smin(d_body, d_tooth, 0.035);
            d_outer.max(0.28 - r)
        }
        Icon::Refresh => {
            // 278° clockwise arc leaving a clean upper-right gap, tipped with a crisp filled triangle arrowhead.
            let r_arc = 0.59;
            let d_arc = sd_arc(u, v, 0.0, 0.0, r_arc, 32.0, 308.0) - hw;
            let tip_ang = (-45.0f32).to_radians();
            let (ca, sa) = (tip_ang.cos(), tip_ang.sin());
            let base = (r_arc * ca, r_arc * sa);
            // Clockwise tangent at `tip_ang`: (-sin, cos).
            let fwd = (-sa, ca);
            let out = (ca, sa);
            let apex = (base.0 + fwd.0 * 0.27, base.1 + fwd.1 * 0.27);
            let b_out = (base.0 - fwd.0 * 0.10 + out.0 * 0.23, base.1 - fwd.1 * 0.10 + out.1 * 0.23);
            let b_in = (base.0 - fwd.0 * 0.10 - out.0 * 0.23, base.1 - fwd.1 * 0.10 - out.1 * 0.23);
            d_arc.min(sd_triangle(u, v, apex, b_out, b_in) - 0.015)
        }
        Icon::Monitor => {
            let bezel = sd_rounded_box(u, v, 0.0, -0.14, 0.70, 0.45, 0.10).abs() - hw;
            let neck = sd_segment(u, v, 0.0, 0.31, 0.0, 0.57) - hw;
            let base = sd_segment(u, v, -0.35, 0.59, 0.35, 0.59) - hw;
            bezel.min(neck).min(base)
        }
        Icon::Controller => {
            let shell = sd_rounded_box(u, v, 0.0, 0.02, 0.72, 0.42, 0.34).abs() - hw;
            let dh = sd_segment(u, v, -0.46, 0.02, -0.18, 0.02) - hw * 0.85;
            let dv = sd_segment(u, v, -0.32, -0.12, -0.32, 0.16) - hw * 0.85;
            let b1 = sd_circle(u, v, 0.26, -0.07, (hw * 0.92).max(0.075));
            let b2 = sd_circle(u, v, 0.42, 0.09, (hw * 0.92).max(0.075));
            shell.min(dh).min(dv).min(b1).min(b2)
        }
        Icon::Wifi => {
            let base_y = 0.44;
            let dot = sd_circle(u, v, 0.0, base_y, (hw * 1.15).max(0.095));
            let a1 = sd_arc(u, v, 0.0, base_y, 0.33, 225.0, 315.0) - hw;
            let a2 = sd_arc(u, v, 0.0, base_y, 0.62, 225.0, 315.0) - hw;
            let a3 = sd_arc(u, v, 0.0, base_y, 0.91, 225.0, 315.0) - hw;
            dot.min(a1).min(a2).min(a3)
        }
        Icon::Plus => {
            let h = sd_segment(u, v, -0.58, 0.0, 0.58, 0.0) - hw;
            let vert = sd_segment(u, v, 0.0, -0.58, 0.0, 0.58) - hw;
            h.min(vert)
        }
        Icon::Lock => {
            let body = sd_rounded_box(u, v, 0.0, 0.26, 0.50, 0.38, 0.11).abs() - hw;
            let shackle = sd_arc(u, v, 0.0, -0.10, 0.30, 180.0, 360.0) - hw;
            let left_leg = sd_segment(u, v, -0.30, -0.10, -0.30, -0.10 + 0.02) - hw;
            let right_leg = sd_segment(u, v, 0.30, -0.10, 0.30, -0.10 + 0.02) - hw;
            let hole = sd_circle(u, v, 0.0, 0.21, (hw * 0.95).max(0.075));
            let stem = sd_segment(u, v, 0.0, 0.24, 0.0, 0.39) - hw * 0.85;
            body.min(shackle).min(left_leg).min(right_leg).min(hole).min(stem)
        }
        Icon::Check => {
            let s1 = sd_segment(u, v, -0.58, 0.04, -0.16, 0.44) - hw * 1.1;
            let s2 = sd_segment(u, v, -0.16, 0.44, 0.60, -0.42) - hw * 1.1;
            s1.min(s2)
        }
        Icon::Close => {
            let s1 = sd_segment(u, v, -0.48, -0.48, 0.48, 0.48) - hw * 1.05;
            let s2 = sd_segment(u, v, -0.48, 0.48, 0.48, -0.48) - hw * 1.05;
            s1.min(s2)
        }
        Icon::ArrowLeft => {
            let s1 = sd_segment(u, v, 0.24, -0.48, -0.26, 0.0) - hw * 1.15;
            let s2 = sd_segment(u, v, -0.26, 0.0, 0.24, 0.48) - hw * 1.15;
            s1.min(s2)
        }
        Icon::ArrowRight => {
            let s1 = sd_segment(u, v, -0.24, -0.48, 0.26, 0.0) - hw * 1.15;
            let s2 = sd_segment(u, v, 0.26, 0.0, -0.24, 0.48) - hw * 1.15;
            s1.min(s2)
        }
        Icon::Resolution => {
            let frame = sd_rounded_box(u, v, 0.0, 0.0, 0.72, 0.50, 0.11).abs() - hw;
            let pw = hw * 0.85;
            let tl = sd_segment(u, v, -0.44, -0.02, -0.44, -0.25)
                .min(sd_segment(u, v, -0.44, -0.25, -0.20, -0.25))
                - pw;
            let br = sd_segment(u, v, 0.44, 0.02, 0.44, 0.25)
                .min(sd_segment(u, v, 0.44, 0.25, 0.20, 0.25))
                - pw;
            frame.min(tl).min(br)
        }
        Icon::Chip => {
            let body = sd_rounded_box(u, v, 0.0, 0.0, 0.42, 0.42, 0.10).abs() - hw;
            let core = sd_rounded_box(u, v, 0.0, 0.0, 0.17, 0.17, 0.04);
            let pw = hw * 0.82;
            let mut d = body.min(core);
            for off in [-0.18f32, 0.18] {
                d = d
                    .min(sd_segment(u, v, off, -0.42, off, -0.68) - pw)
                    .min(sd_segment(u, v, off, 0.42, off, 0.68) - pw)
                    .min(sd_segment(u, v, -0.42, off, -0.68, off) - pw)
                    .min(sd_segment(u, v, 0.42, off, 0.68, off) - pw);
            }
            d
        }
        Icon::Gauge => {
            let cy = 0.14;
            let arc_d = sd_arc(u, v, 0.0, cy, 0.60, 140.0, 400.0) - hw;
            let hub = sd_circle(u, v, 0.0, cy, (hw * 1.25).max(0.10));
            let needle = sd_segment(u, v, 0.0, cy, 0.34, cy - 0.32) - hw;
            arc_d.min(hub).min(needle)
        }
        Icon::Timer => {
            let cy = 0.10;
            let ring = sd_circle(u, v, 0.0, cy, 0.56).abs() - hw;
            let stem = sd_segment(u, v, 0.0, -0.46, 0.0, -0.66) - hw * 0.9;
            let crown = sd_segment(u, v, -0.22, -0.66, 0.22, -0.66) - hw * 0.95;
            let h1 = sd_segment(u, v, 0.0, cy, 0.0, cy - 0.31) - hw * 0.95;
            let h2 = sd_segment(u, v, 0.0, cy, 0.25, cy + 0.14) - hw * 0.95;
            ring.min(stem).min(crown).min(h1).min(h2)
        }
        Icon::Activity => {
            let pts = [
                (-0.72f32, 0.05),
                (-0.34, 0.05),
                (-0.15, -0.46),
                (0.14, 0.46),
                (0.34, -0.05),
                (0.72, -0.05),
            ];
            let mut d = f32::MAX;
            for pair in pts.windows(2) {
                d = d.min(sd_segment(u, v, pair[0].0, pair[0].1, pair[1].0, pair[1].1) - hw);
            }
            d
        }
        Icon::Download => {
            let shaft = sd_segment(u, v, 0.0, -0.7, 0.0, 0.25);
            let arrow = sd_segment(u.abs(), v, 0.0, 0.28, 0.35, -0.08);
            let tray = sd_segment(u, v, -0.58, 0.62, 0.58, 0.62)
                .min(sd_segment(u.abs(), v, 0.58, 0.62, 0.58, 0.33));
            shaft.min(arrow).min(tray) - hw
        }
        Icon::Fullscreen => {
            let (x, y) = (u.abs(), v.abs());
            sd_segment(x, y, 0.31, 0.67, 0.67, 0.67)
                .min(sd_segment(x, y, 0.67, 0.31, 0.67, 0.67)) - hw
        }
        Icon::Sparkles => {
            // Four pointed stars with open space between each silhouette.
            let star = |x: f32, y: f32, size: f32| {
                let (x, y) = (x.abs(), y.abs());
                sd_triangle(x, y, (0.0, 0.0), (size, 0.0), (size * 0.25, size * 0.25))
                    .min(sd_triangle(x, y, (0.0, 0.0), (size * 0.25, size * 0.25), (0.0, size)))
            };
            star(u + 0.18, v + 0.08, 0.60).min(star(u - 0.51, v - 0.43, 0.26)) - hw * 0.35
        }
        Icon::Search => {
            let ring = sd_circle(u, v, -0.14, -0.14, 0.42).abs() - hw;
            let handle = sd_segment(u, v, 0.17, 0.17, 0.62, 0.62) - hw * 1.15;
            ring.min(handle)
        }
    }
}

/// Rasterizes `icon` at `size x size` pixels into packed `RGBA8888` white+alpha words (`0xFFFF_FF00 | a`), using
/// 2×2 subpixel supersampling over the analytical SDF.
pub fn rasterize_icon(icon: Icon, size: u32) -> (u32, u32, Vec<u8>) {
    let s = size.max(8);
    let sf = s as f32;
    let px_unit = 2.0 / sf;
    let stroke_px = (sf * 0.095).clamp(1.6, 2.6);
    let hw = (stroke_px * 0.5) * px_unit;
    let aa_width = (px_unit * 0.65).max(1e-4);

    let mut out = Vec::with_capacity((s * s * 4) as usize);
    for py in 0..s {
        for px in 0..s {
            let mut sum = 0.0f32;
            for sy in [0.25f32, 0.75] {
                for sx in [0.25f32, 0.75] {
                    let u = ((px as f32 + sx) / sf) * 2.0 - 1.0;
                    let v = ((py as f32 + sy) / sf) * 2.0 - 1.0;
                    let d = icon_sdf(icon, u, v, hw);
                    sum += (0.5 - d / aa_width).clamp(0.0, 1.0);
                }
            }
            let a = (sum * 0.25 * 255.0).round().clamp(0.0, 255.0) as u8;
            out.extend_from_slice(&(0xFFFF_FF00u32 | u32::from(a)).to_ne_bytes());
        }
    }
    (s, s, out)
}

const MAX_ICON_CACHE: usize = 128;

/// GPU texture cache for analytical SDF icons, mirroring `FontCache`. Textures are pure white with coverage in alpha
/// and tinted at blit time.
pub struct IconCache<'a, T: 'a = WindowContext> {
    creator: &'a TextureCreator<T>,
    entries: HashMap<(Icon, u32), Texture<'a>>,
}

impl<'a, T: 'a> IconCache<'a, T> {
    pub fn new(creator: &'a TextureCreator<T>) -> Self {
        Self { creator, entries: HashMap::new() }
    }

    fn get_or_make(&mut self, icon: Icon, size: u32) -> Option<&mut Texture<'a>> {
        let key = (icon, size.max(8));
        if !self.entries.contains_key(&key) {
            if self.entries.len() >= MAX_ICON_CACHE {
                self.entries.clear();
            }
            let (w, h, pixels) = rasterize_icon(key.0, key.1);
            let mut tex = self.creator.create_texture_static(PixelFormatEnum::RGBA8888, w, h).ok()?;
            tex.update(None, &pixels, w as usize * 4).ok()?;
            tex.set_blend_mode(BlendMode::Blend);
            self.entries.insert(key, tex);
        }
        self.entries.get_mut(&key)
    }

    /// Draws `icon` centered at `(cx, cy)` inside a `size x size` box tinted with `color`.
    pub fn draw<R: RenderTarget<Context = T>>(
        &mut self,
        canvas: &mut Canvas<R>,
        icon: Icon,
        cx: i32,
        cy: i32,
        size: i32,
        color: Color,
    ) {
        let s = size.max(8) as u32;
        let Some(tex) = self.get_or_make(icon, s) else { return };
        tex.set_color_mod(color.r, color.g, color.b);
        tex.set_alpha_mod(color.a);
        let half = (s / 2) as i32;
        let dst = Rect::new(cx - half, cy - half, s, s);
        let _ = canvas.copy(tex, None, Some(dst));
    }
}

/// Draws `icon` in a `size x size` box centered on (`cx`, `cy`) via `icons`.
pub fn draw_icon<R: RenderTarget>(
    canvas: &mut Canvas<R>,
    icons: &mut IconCache<'_, R::Context>,
    icon: Icon,
    cx: i32,
    cy: i32,
    size: i32,
    color: Color,
) {
    icons.draw(canvas, icon, cx, cy, size, color);
}

/// A round icon button: glass, hover wash, or accent when active; continuous ring when focused.
pub fn draw_icon_button<R: RenderTarget>(
    canvas: &mut Canvas<R>,
    icons: &mut IconCache<'_, R::Context>,
    rect: Rect,
    icon: Icon,
    active: bool,
    focused: bool,
) {
    let side = rect.width().min(rect.height());
    let r = side as i32 / 2;
    if focused {
        draw_focus_ring(canvas, rect, r);
    }
    let (fill, ink) = if active {
        (ACCENT_SKY, BG_BASE)
    } else if focused {
        (Color::RGBA(42, 55, 80, 250), TEXT_PRIMARY)
    } else {
        (Color::RGBA(26, 35, 52, 240), TEXT_PRIMARY)
    };
    fill_rounded_rect(canvas, rect, r, fill);
    if !active {
        draw_rounded_rect(canvas, rect, r, BORDER_CONTROL);
    }
    let c = rect.center();
    let icon_size = (side as f32 * 0.50).round() as i32;
    icons.draw(canvas, icon, c.x(), c.y(), icon_size, ink);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_and_control_outlines_meet_aa_contrast() {
        fn luminance(color: Color) -> f64 {
            let linear = |channel| {
                let srgb = f64::from(channel) / 255.0;
                if srgb <= 0.04045 { srgb / 12.92 } else { ((srgb + 0.055) / 1.055).powf(2.4) }
            };
            0.2126 * linear(color.r) + 0.7152 * linear(color.g) + 0.0722 * linear(color.b)
        }
        let contrast = |a, b| {
            let (a, b) = (luminance(a), luminance(b));
            (a.max(b) + 0.05) / (a.min(b) + 0.05)
        };
        for backdrop in [BG_BASE, BG_SURFACE, BG_ELEVATED, BG_GLASS] {
            for text in [TEXT_PRIMARY, TEXT_SECONDARY, TEXT_MUTED] {
                assert!(contrast(text, backdrop) >= 4.5);
            }
            assert!(contrast(BORDER_CONTROL, backdrop) >= 3.0);
        }
        assert!(contrast(BORDER_CONTROL, Color::RGB(56, 70, 98)) >= 3.0);
        for accent in [ACCENT_SKY, ACCENT_EMERALD, ACCENT_AMBER, ACCENT_CORAL] {
            assert!(contrast(BG_BASE, accent) >= 4.5);
        }
    }

    #[test]
    fn viewport_scale_preserves_deck_and_tracks_larger_displays() {
        for (w, h, expected) in [(960, 640, 0.85), (1280, 800, 1.0), (1920, 1080, 1.18),
            (2560, 1440, 1.48), (3840, 2160, 2.0)]
        {
            let scale = UiScale::compute(w, h, UiMode::Auto);
            assert!((scale.scale - expected).abs() < 1e-6);
            assert_eq!((scale.safe_margin_x, scale.safe_margin_y), (0, 0));
        }
        assert_eq!(UiScale::compute(1280, 800, UiMode::Auto), UiScale::ONE);
        let tv = UiScale::compute(3840, 2160, UiMode::Tv);
        assert_eq!((tv.scale, tv.safe_margin_x, tv.safe_margin_y), (2.4, 134, 75));
        assert_eq!(UiScale::compute(3840, 2160, UiMode::Handheld).scale, 1.25);
        assert!((UiScale::compute(3840, 2160, UiMode::Desktop).scale - 1.84).abs() < 1e-6);
    }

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

    #[test]
    fn all_icons_rasterize_smoothly_within_bounds() {
        for icon in ALL_ICONS {
            for size in [14u32, 20, 28, 64] {
                let (w, h, bytes) = rasterize_icon(icon, size);
                assert_eq!((w, h), (size, size));
                let words: Vec<u32> = bytes.as_chunks::<4>().0.iter().map(|c| u32::from_ne_bytes(*c)).collect();
                assert!(words.iter().all(|px| px >> 8 == 0x00FF_FFFF), "{icon:?}@{size}: pure white RGB");
                let solid = words.iter().filter(|&&px| (px & 0xFF) >= 200).count();
                let aa = words.iter().filter(|&&px| (1..255).contains(&(px & 0xFF))).count();
                assert!(solid > 0, "{icon:?}@{size} has no solid pixels");
                assert!(aa > 0, "{icon:?}@{size} has no anti-aliased edge pixels");

                if matches!(icon, Icon::Gear | Icon::Refresh) {
                    // Check the outer 1 px ring stays completely transparent so icons never clip.
                    for py in 0..size {
                        for px in 0..size {
                            if px == 0 || py == 0 || px == size - 1 || py == size - 1 {
                                let a = words[(py * size + px) as usize] & 0xFF;
                                assert_eq!(a, 0, "{icon:?}@{size} clipped at ({px},{py}) with alpha={a}");
                            }
                        }
                    }
                }
                if icon == Icon::Gear {
                    let c = (size / 2) as usize;
                    assert_eq!(words[c * size as usize + c] & 0xFF, 0, "Gear@{size} center must be hollow");
                }
            }
        }
    }

    #[test]
    fn rounded_stroke_and_gradient_draw_cleanly_on_surface() {
        let surface = sdl2::surface::Surface::new(160, 120, PixelFormatEnum::RGBA8888).expect("surface");
        let mut canvas = surface.into_canvas().expect("software canvas");
        let creator = canvas.texture_creator();
        let mut icons = IconCache::new(&creator);
        canvas.set_draw_color(BG_BASE);
        canvas.clear();
        let r = Rect::new(20, 20, 100, 80);
        draw_shadow(&mut canvas, r, 14, 180);
        draw_card_selection_glow(&mut canvas, r, 14);
        fill_rounded_vertical_gradient(&mut canvas, r, 14, ACCENT_SKY, BG_SURFACE, true, true);
        fill_rounded_scrim(&mut canvas, Rect::new(20, 60, 100, 40), 14, Color::RGBA(6, 9, 15, 240));
        draw_card_selection_frame(&mut canvas, r, 14);
        draw_focus_ring(&mut canvas, Rect::new(130, 20, 20, 20), 10);
        draw_icon_button(&mut canvas, &mut icons, Rect::new(122, 56, 32, 32), Icon::Gear, false, true);
        draw_toggle_switch(&mut canvas, 30, 30, Some(false), false);
    }
}
