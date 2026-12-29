//! Draws decoded video through SDL's own OpenGL context.
//!
//! SDL's YUV textures are 8-bit and bilinear. That throws away the 10-bit stream's smooth gradients and turns
//! a 1080p stream on the 800p panel soft or shimmery. This samples the decoder's planes directly: Lanczos
//! scaling for luma, bicubic for (left-sited) chroma, and dithering only at the very end.
//!
//! Where EGL allows it the decoder's surface is sampled in place ([`GlVideo::import`]); otherwise the planes are
//! uploaded from memory ([`GlVideo::upload`]).

use anyhow::{Context as _, Result, anyhow, bail};
use glow::HasContext;
use sdl2::rect::Rect;
use sdl2::render::WindowCanvas;
use std::num::NonZeroU32;

/// One decoded 4:2:0 picture with interleaved chroma: NV12, or P010 (10 bits in the high end of 16).
pub struct Planes<'a> {
    pub width: u32,
    pub height: u32,
    pub ten_bit: bool,
    pub y: &'a [u8],
    pub y_stride: usize,
    pub uv: &'a [u8],
    pub uv_stride: usize,
}

/// A decoded picture that is still a GPU surface.
#[cfg(target_os = "linux")]
pub struct DmaPicture {
    pub width: u32,
    pub height: u32,
    pub ten_bit: bool,
    /// DRM format modifier: how the surface is tiled.
    pub modifier: u64,
    /// Luma, then interleaved chroma.
    pub planes: [DmaPlane; 2],
}

#[cfg(target_os = "linux")]
pub struct DmaPlane {
    pub fd: i32,
    pub offset: usize,
    pub stride: usize,
}

const LANCZOS_LOBES: f64 = 3.0;

const VERTEX: &str = "#version 330
void main() {
    vec2 p = vec2((gl_VertexID << 1) & 2, gl_VertexID & 2);
    gl_Position = vec4(p * 2.0 - 1.0, 0.0, 1.0);
}";

/// Source luma -> output width, still at source height.
const SCALE_X: &str = "#version 330
uniform sampler2D luma;
uniform sampler2D kernel;
uniform int taps;
out vec4 color;
void main() {
    ivec2 p = ivec2(gl_FragCoord.xy);
    int last = textureSize(luma, 0).x - 1;
    int first = int(texelFetch(kernel, ivec2(0, p.x), 0).r);
    float sum = 0.0;
    for (int i = 0; i < taps; i++)
        sum += texelFetch(kernel, ivec2(i + 1, p.x), 0).r * texelFetch(luma, ivec2(clamp(first + i, 0, last), p.y), 0).r;
    color = vec4(sum);
}";

/// Vertical luma pass, chroma, colour matrix and dithering.
const COMPOSE: &str = "#version 330
uniform sampler2D luma;      // output width, source height
uniform sampler2D kernel;
uniform sampler2D chroma;
uniform int taps;
uniform ivec2 origin;        // top-left of the picture in the window, y down
uniform int window_height;
uniform vec2 luma_per_pixel;
uniform vec3 black;          // code values of black luma / neutral chroma, then
uniform vec2 range;          // the luma and chroma spans, all as raw texture values
uniform float noise_phase;
out vec4 color;

vec4 cubic(float f) {        // Catmull-Rom
    vec4 w = vec4(-0.5, 1.5, -1.5, 0.5) * f * f * f + vec4(1.0, -2.5, 2.0, -0.5) * f * f
           + vec4(-0.5, 0.0, 0.5, 0.0) * f;
    w.y += 1.0;
    return w;
}

void main() {
    ivec2 p = ivec2(int(gl_FragCoord.x), window_height - 1 - int(gl_FragCoord.y)) - origin;

    int last = textureSize(luma, 0).y - 1;
    int first = int(texelFetch(kernel, ivec2(0, p.y), 0).r);
    float y = 0.0;
    for (int i = 0; i < taps; i++)
        y += texelFetch(kernel, ivec2(i + 1, p.y), 0).r * texelFetch(luma, ivec2(p.x, clamp(first + i, 0, last)), 0).r;

    // Chroma sample (i, j) sits on luma column 2i, between luma rows 2j and 2j+1.
    vec2 at = (vec2(p) + 0.5) * luma_per_pixel - 0.5;
    at = vec2(at.x, at.y - 0.5) * 0.5;
    ivec2 base = ivec2(floor(at));
    vec4 wx = cubic(fract(at.x)), wy = cubic(fract(at.y));
    ivec2 edge = textureSize(chroma, 0) - 1;
    vec2 c = vec2(0.0);
    for (int j = 0; j < 4; j++)
        for (int i = 0; i < 4; i++)
            c += wx[i] * wy[j] * texelFetch(chroma, clamp(base + ivec2(i - 1, j - 1), ivec2(0), edge), 0).rg;

    y = (y - black.x) / range.x;
    // Rounding in the neutral chroma code must not tint (and so light up) pure black on an OLED.
    c = (c - black.yz) / range.y * clamp(y * 255.0, 0.0, 1.0);
    vec3 rgb = vec3(y + 1.5748 * c.y, y - 0.187324 * c.x - 0.468124 * c.y, y + 1.8556 * c.x);

    vec2 n = vec2(p) + 5.588238 * noise_phase;
    float noise = fract(52.9829189 * fract(dot(n, vec2(0.06711056, 0.00583715))));
    color = vec4(floor(clamp(rgb, 0.0, 1.0) * 255.0 + 0.998 * noise + 0.001) / 255.0, 1.0);
}";

struct Source {
    luma: glow::Texture,
    chroma: glow::Texture,
    size: (u32, u32),
    ten_bit: bool,
    /// The textures are windows onto decoder surfaces, not storage of their own.
    imported: bool,
}

struct Scaler {
    from: (u32, u32),
    to: (u32, u32),
    kernel_x: (glow::Texture, i32),
    kernel_y: (glow::Texture, i32),
    /// Luma after the horizontal pass.
    half: glow::Texture,
}

/// Must be dropped before the canvas whose context it uses.
struct ScaleXUniforms {
    luma: Option<glow::UniformLocation>,
    kernel: Option<glow::UniformLocation>,
    taps: Option<glow::UniformLocation>,
}

struct ComposeUniforms {
    luma: Option<glow::UniformLocation>,
    kernel: Option<glow::UniformLocation>,
    chroma: Option<glow::UniformLocation>,
    taps: Option<glow::UniformLocation>,
    origin: Option<glow::UniformLocation>,
    window_height: Option<glow::UniformLocation>,
    luma_per_pixel: Option<glow::UniformLocation>,
    black: Option<glow::UniformLocation>,
    range: Option<glow::UniformLocation>,
    noise_phase: Option<glow::UniformLocation>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Sharpness {
    #[default]
    Off,
    Subtle,
    Crisp,
}

impl Sharpness {
    pub const ALL: [Self; 3] = [Self::Off, Self::Subtle, Self::Crisp];

    pub fn from_tag(tag: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| mode.tag() == tag)
    }

    pub fn tag(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Subtle => "subtle",
            Self::Crisp => "crisp",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Subtle => "Subtle",
            Self::Crisp => "Crisp",
        }
    }

    pub fn strength(&self) -> f64 {
        match self {
            Self::Off => 0.0,
            Self::Subtle => 0.15,
            Self::Crisp => 0.28,
        }
    }
}

pub struct GlVideo {
    gl: glow::Context,
    #[cfg(target_os = "linux")]
    egl: Option<egl::Importer>,
    scale_x: glow::Program,
    scale_x_u: ScaleXUniforms,
    compose: glow::Program,
    compose_u: ComposeUniforms,
    vao: glow::VertexArray,
    fbo: glow::Framebuffer,
    source: Option<Source>,
    scaler: Option<Scaler>,
    sharpness: Sharpness,
    half_is_stale: bool,
    frame: u32,
}

/// Row per output pixel: the first source index, then the weights.
fn lanczos_kernel(from: u32, to: u32) -> (Vec<f32>, usize) {
    build_lanczos_kernel(from, to, 0.0)
}

fn lanczos_kernel_with_sharpness(from: u32, to: u32, strength: f64) -> (Vec<f32>, usize) {
    if strength <= 0.0 {
        lanczos_kernel(from, to)
    } else {
        build_lanczos_kernel(from, to, strength)
    }
}

fn build_lanczos_kernel(from: u32, to: u32, strength: f64) -> (Vec<f32>, usize) {
    let scale = from as f64 / to as f64;
    let stretch = scale.max(1.0);
    let support = LANCZOS_LOBES * stretch;
    let taps = (support * 2.0).floor() as usize + 1;
    let sinc = |x: f64| if x.abs() < 1e-9 { 1.0 } else { (std::f64::consts::PI * x).sin() / (std::f64::consts::PI * x) };
    let mut rows = Vec::with_capacity(to as usize * (taps + 1));
    for x in 0..to {
        let center = (x as f64 + 0.5) * scale - 0.5;
        let first = (center - support).ceil();
        let mut weights: Vec<f64> = (0..taps)
            .map(|i| {
                let d = (first + i as f64 - center) / stretch;
                if d.abs() < LANCZOS_LOBES { sinc(d) * sinc(d / LANCZOS_LOBES) } else { 0.0 }
            })
            .collect();
        if strength > 0.0 {
            // Normalize the blur to the Lanczos DC gain before subtracting it.
            let gaussian: Vec<_> = (0..taps)
                .map(|i| {
                    let d = (first + i as f64 - center) / stretch;
                    if d.abs() < LANCZOS_LOBES { (-2.0 * d * d).exp() } else { 0.0 }
                })
                .collect();
            let gain = weights.iter().sum::<f64>() / gaussian.iter().sum::<f64>();
            for (weight, blur) in weights.iter_mut().zip(gaussian) {
                *weight = (1.0 + strength) * *weight - strength * blur * gain;
            }
        }
        let sum: f64 = weights.iter().sum();
        rows.push(first as f32);
        rows.extend(weights.iter().map(|w| (w / sum) as f32));
    }
    (rows, taps)
}

impl GlVideo {
    pub fn set_sharpness(&mut self, sharpness: Sharpness) {
        if self.sharpness != sharpness {
            self.sharpness = sharpness;
            if let Some(old) = self.scaler.take() {
                // The SDL renderer owns this context and settings change on its thread.
                unsafe {
                    for texture in [old.kernel_x.0, old.kernel_y.0, old.half] {
                        self.gl.delete_texture(texture);
                    }
                }
            }
        }
    }

    /// Fails if SDL is not drawing with desktop OpenGL 3.3+; the caller then keeps using SDL textures.
    pub fn new(canvas: &WindowCanvas) -> Result<Self> {
        let renderer = canvas.info().name;
        if renderer != "opengl" {
            bail!("SDL renderer is '{renderer}', not opengl");
        }
        let video = canvas.window().subsystem().clone();
        let gl = unsafe { glow::Context::from_loader_function(|name| video.gl_get_proc_address(name).cast()) };
        let v = gl.version();
        if v.is_embedded || (v.major, v.minor) < (3, 3) {
            bail!("OpenGL {}.{} is too old", v.major, v.minor);
        }
        unsafe {
            let scale_x = link(&gl, SCALE_X)?;
            let compose = match link(&gl, COMPOSE) {
                Ok(p) => p,
                Err(e) => {
                    gl.delete_program(scale_x);
                    return Err(e);
                }
            };
            let vao = match gl.create_vertex_array() {
                Ok(v) => v,
                Err(e) => {
                    gl.delete_program(scale_x);
                    gl.delete_program(compose);
                    return Err(anyhow!(e));
                }
            };
            let fbo = match gl.create_framebuffer() {
                Ok(f) => f,
                Err(e) => {
                    gl.delete_vertex_array(vao);
                    gl.delete_program(scale_x);
                    gl.delete_program(compose);
                    return Err(anyhow!(e));
                }
            };
            let scale_x_u = ScaleXUniforms {
                luma: gl.get_uniform_location(scale_x, "luma"),
                kernel: gl.get_uniform_location(scale_x, "kernel"),
                taps: gl.get_uniform_location(scale_x, "taps"),
            };
            let compose_u = ComposeUniforms {
                luma: gl.get_uniform_location(compose, "luma"),
                kernel: gl.get_uniform_location(compose, "kernel"),
                chroma: gl.get_uniform_location(compose, "chroma"),
                taps: gl.get_uniform_location(compose, "taps"),
                origin: gl.get_uniform_location(compose, "origin"),
                window_height: gl.get_uniform_location(compose, "window_height"),
                luma_per_pixel: gl.get_uniform_location(compose, "luma_per_pixel"),
                black: gl.get_uniform_location(compose, "black"),
                range: gl.get_uniform_location(compose, "range"),
                noise_phase: gl.get_uniform_location(compose, "noise_phase"),
            };
            log::info!(
                "OpenGL video renderer active: {}",
                gl.get_parameter_string(glow::RENDERER)
            );
            Ok(Self {
                #[cfg(target_os = "linux")]
                egl: egl::Importer::load(&video),
                gl,
                scale_x,
                scale_x_u,
                compose,
                compose_u,
                vao,
                fbo,
                source: None,
                scaler: None,
                sharpness: Sharpness::Off,
                half_is_stale: true,
                frame: 0,
            })
        }
    }

    pub fn size(&self) -> Option<(u32, u32)> {
        self.source.as_ref().map(|s| s.size)
    }

    /// Releases the current video source textures (and any pinned DMA-BUF EGLImage references) between sessions.
    pub fn clear_source(&mut self, canvas: &WindowCanvas) {
        if let Some(old) = self.source.take() {
            let _guard = TextureGuard::new(&self.gl, canvas);
            unsafe {
                self.gl.delete_texture(old.luma);
                self.gl.delete_texture(old.chroma);
            }
            self.half_is_stale = true;
        }
    }

    pub fn upload(&mut self, canvas: &WindowCanvas, p: &Planes) -> Result<()> {
        let sample = if p.ten_bit { 2 } else { 1 };
        let (w, h) = (p.width as usize, p.height as usize);
        let fits = |plane: &[u8], stride: usize, rows: usize| {
            stride >= w * sample && stride.is_multiple_of(sample * 2) && plane.len() >= stride * (rows - 1) + w * sample
        };
        if w < 2 || h < 2 || w % 2 != 0 || h % 2 != 0 || !fits(p.y, p.y_stride, h) || !fits(p.uv, p.uv_stride, h / 2) {
            bail!("Unusable picture layout {w}x{h}, strides {}/{}", p.y_stride, p.uv_stride);
        }
        // Only the active unit's 2D texture and the unpack layout change here; the guards put both back.
        let _guard = TextureGuard::new(&self.gl, canvas);
        let _unpack = UnpackGuard::new(&self.gl);
        let gl = &self.gl;
        // SAFETY: SDL's context is current on this thread, the guards put back the state SDL caches, and every
        // slice handed to GL was checked above to hold `w`x`h` samples at its stride.
        unsafe {
            let reusable = |s: &Source| !s.imported && s.size == (p.width, p.height) && s.ten_bit == p.ten_bit;
            // Errors are only read back when the textures change: `glGetError` waits for the GL thread.
            let changed = !self.source.as_ref().is_some_and(reusable);
            if changed {
                drain_errors(gl);
                if let Some(old) = self.source.take() {
                    gl.delete_texture(old.luma);
                    gl.delete_texture(old.chroma);
                }
                let (one, two) = if p.ten_bit {
                    (glow::R16, glow::RG16)
                } else {
                    (glow::R8, glow::RG8)
                };
                let luma = texture(gl, one, p.width, p.height)?;
                let chroma = match texture(gl, two, p.width / 2, p.height / 2) {
                    Ok(c) => c,
                    Err(e) => {
                        gl.delete_texture(luma);
                        return Err(e);
                    }
                };
                self.source = Some(Source {
                    luma,
                    chroma,
                    size: (p.width, p.height),
                    ten_bit: p.ten_bit,
                    imported: false,
                });
            }
            let src = self.source.as_ref().context("no source textures")?;
            let kind = if p.ten_bit { glow::UNSIGNED_SHORT } else { glow::UNSIGNED_BYTE };
            let planes = [
                (src.luma, glow::RED, w, h, p.y, p.y_stride / sample),
                (src.chroma, glow::RG, w / 2, h / 2, p.uv, p.uv_stride / sample / 2),
            ];
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
            for (tex, format, w, h, data, row) in planes {
                gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, row as i32);
                let data = glow::PixelUnpackData::Slice(Some(data));
                gl.tex_sub_image_2d(glow::TEXTURE_2D, 0, 0, 0, w as i32, h as i32, format, kind, data);
            }
            if changed {
                let err = gl.get_error();
                if err != glow::NO_ERROR {
                    bail!("OpenGL upload error {err:#x}");
                }
            }
        }
        self.half_is_stale = true;
        self.frame = self.frame.wrapping_add(1);
        Ok(())
    }

    /// Whether [`import`](Self::import) can work at all in this context.
    pub fn can_import(&self) -> bool {
        #[cfg(target_os = "linux")]
        return self.egl.is_some();
        #[cfg(not(target_os = "linux"))]
        false
    }

    /// Samples a decoder surface in place. The caller keeps the frame alive until the next one is imported.
    #[cfg(target_os = "linux")]
    pub fn import(&mut self, canvas: &WindowCanvas, p: &DmaPicture) -> Result<()> {
        if p.width < 2 || p.height < 2 || !p.width.is_multiple_of(2) || !p.height.is_multiple_of(2)
        {
            bail!("Unusable DMABuf dimensions {}x{}", p.width, p.height);
        }
        // Importing only rebinds the active unit's 2D texture, which the guard puts back.
        let _guard = TextureGuard::new(&self.gl, canvas);
        let gl = &self.gl;
        let egl = self.egl.as_ref().context("No DMABuf import in this context")?;
        // SAFETY: SDL's context is current on this thread, the guard puts back the state SDL caches, and the
        // caller keeps the planes' file descriptors open for the duration of the call.
        unsafe {
            // Errors are only read back for a new size or format: `glGetError` waits for the GL thread.
            let changed = self.source.as_ref().is_none_or(|s| {
                !s.imported || s.size != (p.width, p.height) || s.ten_bit != p.ten_bit
            });
            if changed {
                drain_errors(gl);
            }
            let mut fresh = None;
            let (luma, chroma) = match self.source.as_ref().filter(|s| s.imported) {
                Some(s) => (s.luma, s.chroma),
                None => {
                    let luma = texture(gl, glow::R8, 1, 1)?;
                    let chroma = match texture(gl, glow::RG8, 1, 1) {
                        Ok(c) => c,
                        Err(e) => {
                            gl.delete_texture(luma);
                            return Err(e);
                        }
                    };
                    fresh = Some((luma, chroma));
                    (luma, chroma)
                }
            };
            let formats = if p.ten_bit {
                [*b"R16 ", *b"GR32"]
            } else {
                [*b"R8  ", *b"GR88"]
            };
            let sizes = [(p.width, p.height), (p.width / 2, p.height / 2)];
            let res: Result<()> = (|| {
                for (i, tex) in [luma, chroma].into_iter().enumerate() {
                    gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                    egl.attach(
                        sizes[i],
                        u32::from_le_bytes(formats[i]),
                        &p.planes[i],
                        p.modifier,
                    )?;
                }
                if changed {
                    let err = gl.get_error();
                    if err != glow::NO_ERROR {
                        bail!("OpenGL import error {err:#x}");
                    }
                }
                Ok(())
            })();
            if let Err(e) = res {
                if let Some((l, c)) = fresh {
                    gl.delete_texture(l);
                    gl.delete_texture(c);
                }
                return Err(e);
            }
            if let Some((l, c)) = fresh {
                if let Some(old) = self.source.take() {
                    gl.delete_texture(old.luma);
                    gl.delete_texture(old.chroma);
                }
                self.source = Some(Source {
                    luma: l,
                    chroma: c,
                    size: (p.width, p.height),
                    ten_bit: p.ten_bit,
                    imported: true,
                });
            } else if let Some(src) = self.source.as_mut() {
                src.size = (p.width, p.height);
                src.ten_bit = p.ten_bit;
            }
        }
        self.half_is_stale = true;
        self.frame = self.frame.wrapping_add(1);
        Ok(())
    }

    /// Draws the latest picture into `dst` (window pixels, y down).
    pub fn draw(&mut self, canvas: &WindowCanvas, dst: Rect) -> Result<()> {
        let Some(src) = &self.source else { return Ok(()) };
        let (_, window_height) = canvas.output_size().map_err(|e| anyhow!(e))?;
        let to = (dst.width(), dst.height());
        // Minimized or degenerate tiny window: skip drawing cleanly instead of overflowing kernel sizes.
        if to.0 < 8 || to.1 < 8 || src.size.0 < 2 || src.size.1 < 2 {
            return Ok(());
        }
        let guard = StateGuard::new(&self.gl, canvas);
        let gl = &self.gl;
        // SAFETY: SDL's context is current on this thread, the guard puts back the state SDL caches, and every
        // object used here was created in this context and is still alive.
        unsafe {
            let screen = guard.framebuffer;
            // Setting up checks itself once; every other frame skips `glGetError`, which waits for the GL thread.
            let rebuilt = self.scaler.as_ref().is_none_or(|s| s.from != src.size || s.to != to);
            if rebuilt {
                // Only the kernel uploads touch the unpack layout, so steady frames never query it.
                let _unpack = UnpackGuard::new(gl);
                drain_errors(gl);
                if let Some(old) = self.scaler.take() {
                    for t in [old.kernel_x.0, old.kernel_y.0, old.half] {
                        gl.delete_texture(t);
                    }
                }
                let kernel_x = kernel_texture(gl, src.size.0, to.0, self.sharpness)?;
                let kernel_y = match kernel_texture(gl, src.size.1, to.1, self.sharpness) {
                    Ok(k) => k,
                    Err(e) => {
                        gl.delete_texture(kernel_x.0);
                        return Err(e);
                    }
                };
                let half = match texture(gl, glow::R16F, to.0, src.size.1) {
                    Ok(h) => h,
                    Err(e) => {
                        gl.delete_texture(kernel_x.0);
                        gl.delete_texture(kernel_y.0);
                        return Err(e);
                    }
                };
                // The half-scaled picture stays attached for as long as this scaler lives.
                gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(self.fbo));
                gl.framebuffer_texture_2d(glow::DRAW_FRAMEBUFFER, glow::COLOR_ATTACHMENT0, glow::TEXTURE_2D, Some(half), 0);
                let status = gl.check_framebuffer_status(glow::DRAW_FRAMEBUFFER);
                if status != glow::FRAMEBUFFER_COMPLETE {
                    gl.framebuffer_texture_2d(glow::DRAW_FRAMEBUFFER, glow::COLOR_ATTACHMENT0, glow::TEXTURE_2D, None, 0);
                    gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, screen);
                    for t in [kernel_x.0, kernel_y.0, half] {
                        gl.delete_texture(t);
                    }
                    bail!("Scaling framebuffer incomplete ({status:#x})");
                }
                gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, screen);
                self.scaler = Some(Scaler {
                    from: src.size,
                    to,
                    kernel_x,
                    kernel_y,
                    half,
                });
                self.half_is_stale = true;
                log::info!("Video {}x{} -> {}x{} on screen", src.size.0, src.size.1, to.0, to.1);
            }
            let scaler = self.scaler.as_ref().context("no scaler")?;
            gl.bind_vertex_array(Some(self.vao));
            for cap in [glow::BLEND, glow::SCISSOR_TEST, glow::CULL_FACE, glow::DEPTH_TEST] {
                gl.disable(cap);
            }

            if self.half_is_stale {
                gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(self.fbo));
                gl.viewport(0, 0, to.0 as i32, src.size.1 as i32);
                gl.use_program(Some(self.scale_x));
                bind(gl, 0, src.luma, self.scale_x_u.luma.as_ref());
                bind(gl, 1, scaler.kernel_x.0, self.scale_x_u.kernel.as_ref());
                gl.uniform_1_i32(self.scale_x_u.taps.as_ref(), scaler.kernel_x.1);
                gl.draw_arrays(glow::TRIANGLES, 0, 3);
                gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, screen);
                self.half_is_stale = false;
            }

            gl.viewport(dst.x(), window_height as i32 - dst.y() - to.1 as i32, to.0 as i32, to.1 as i32);
            gl.use_program(Some(self.compose));
            bind(gl, 0, scaler.half, self.compose_u.luma.as_ref());
            bind(gl, 1, scaler.kernel_y.0, self.compose_u.kernel.as_ref());
            bind(gl, 2, src.chroma, self.compose_u.chroma.as_ref());
            gl.uniform_1_i32(self.compose_u.taps.as_ref(), scaler.kernel_y.1);
            gl.uniform_2_i32(self.compose_u.origin.as_ref(), dst.x(), dst.y());
            gl.uniform_1_i32(self.compose_u.window_height.as_ref(), window_height as i32);
            gl.uniform_2_f32(
                self.compose_u.luma_per_pixel.as_ref(),
                src.size.0 as f32 / to.0 as f32,
                src.size.1 as f32 / to.1 as f32,
            );
            // Mesa's RGB -> P010 scales the 8-bit levels by 1023/255, so black/neutral/white land on
            // 64/514/943 rather than the textbook 64/512/940.
            let (black, neutral, luma, chroma, unit) = if src.ten_bit {
                (64.0, 514.0, 219.0 * 1023.0 / 255.0, 224.0 * 1023.0 / 255.0, 64.0 / 65535.0)
            } else {
                (16.0, 128.0, 219.0, 224.0, 1.0 / 255.0)
            };
            gl.uniform_3_f32(
                self.compose_u.black.as_ref(),
                black * unit,
                neutral * unit,
                neutral * unit,
            );
            gl.uniform_2_f32(self.compose_u.range.as_ref(), luma * unit, chroma * unit);
            gl.uniform_1_f32(
                self.compose_u.noise_phase.as_ref(),
                (self.frame % 64) as f32,
            );
            gl.draw_arrays(glow::TRIANGLES, 0, 3);
            if rebuilt {
                let err = gl.get_error();
                if err != glow::NO_ERROR {
                    bail!("OpenGL draw error {err:#x}");
                }
            }
        }
        Ok(())
    }
}

impl Drop for GlVideo {
    fn drop(&mut self) {
        let gl = &self.gl;
        unsafe {
            gl.delete_program(self.scale_x);
            gl.delete_program(self.compose);
            gl.delete_vertex_array(self.vao);
            gl.delete_framebuffer(self.fbo);
            if let Some(s) = self.source.take() {
                gl.delete_texture(s.luma);
                gl.delete_texture(s.chroma);
            }
            if let Some(s) = self.scaler.take() {
                for t in [s.kernel_x.0, s.kernel_y.0, s.half] {
                    gl.delete_texture(t);
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod egl {
    use super::DmaPlane;
    use anyhow::{Result, bail};
    use std::ffi::{CStr, c_char, c_int, c_void};

    type Display = *mut c_void;
    type Image = *mut c_void;

    const EXTENSIONS: c_int = 0x3055;
    const LINUX_DMA_BUF: u32 = 0x3270;
    const TEXTURE_2D: u32 = 0x0DE1;
    const MODIFIER_UNKNOWN: u64 = 0x00ff_ffff_ffff_ffff;

    pub struct Importer {
        lib: *mut c_void,
        display: Display,
        create: CreateImage,
        destroy: DestroyImage,
        target_texture: TargetTexture,
    }

    impl Drop for Importer {
        fn drop(&mut self) {
            if !self.lib.is_null() {
                unsafe {
                    libc::dlclose(self.lib);
                }
            }
        }
    }

    type CreateImage =
        unsafe extern "C" fn(Display, *mut c_void, u32, *mut c_void, *const i32) -> Image;
    type DestroyImage = unsafe extern "C" fn(Display, Image) -> u32;
    type TargetTexture = unsafe extern "C" fn(u32, Image);

    impl Importer {
        /// `None` when SDL's context is not an EGL one (e.g. GLX) or the driver cannot import tiled surfaces.
        pub fn load(video: &sdl2::VideoSubsystem) -> Option<Self> {
            unsafe {
                let lib = libc::dlopen(c"libEGL.so.1".as_ptr(), libc::RTLD_NOW);
                if lib.is_null() {
                    return None;
                }
                let result = (|| -> Option<Self> {
                    let sym = |name: &CStr| {
                        Some(libc::dlsym(lib, name.as_ptr())).filter(|p| !p.is_null())
                    };
                    type CurrentDisplay = unsafe extern "C" fn() -> Display;
                    type QueryString = unsafe extern "C" fn(Display, c_int) -> *const c_char;
                    type GetProc = unsafe extern "C" fn(*const c_char) -> *mut c_void;
                    let current: CurrentDisplay =
                        std::mem::transmute(sym(c"eglGetCurrentDisplay")?);
                    let query: QueryString = std::mem::transmute(sym(c"eglQueryString")?);
                    let get_proc: GetProc = std::mem::transmute(sym(c"eglGetProcAddress")?);

                    let display = current();
                    if display.is_null() {
                        return None;
                    }
                    let names = query(display, EXTENSIONS);
                    if names.is_null() {
                        return None;
                    }
                    let names = CStr::from_ptr(names).to_string_lossy();
                    if !names
                        .split(' ')
                        .any(|e| e == "EGL_EXT_image_dma_buf_import_modifiers")
                        || !video.gl_extension_supported("GL_OES_EGL_image")
                    {
                        return None;
                    }
                    let proc = |name: &CStr| Some(get_proc(name.as_ptr())).filter(|p| !p.is_null());
                    Some(Self {
                        lib,
                        display,
                        create: std::mem::transmute::<*mut c_void, CreateImage>(proc(
                            c"eglCreateImageKHR",
                        )?),
                        destroy: std::mem::transmute::<*mut c_void, DestroyImage>(proc(
                            c"eglDestroyImageKHR",
                        )?),
                        target_texture: std::mem::transmute::<*mut c_void, TargetTexture>(proc(
                            c"glEGLImageTargetTexture2DOES",
                        )?),
                    })
                })();
                if result.is_none() {
                    libc::dlclose(lib);
                }
                result
            }
        }

        /// Makes the bound 2D texture a view of `plane`.
        pub unsafe fn attach(&self, size: (u32, u32), fourcc: u32, plane: &DmaPlane, modifier: u64) -> Result<()> {
            // Up to 8 key/value pairs and EGL_NONE, on the stack: this runs twice a frame.
            let mut list = [0i32; 17];
            let mut len = 0;
            let mut push = |key: i32, value: i32| {
                list[len] = key;
                list[len + 1] = value;
                len += 2;
            };
            push(0x3057, size.0 as i32); // EGL_WIDTH
            push(0x3056, size.1 as i32); // EGL_HEIGHT
            push(0x3271, fourcc as i32); // EGL_LINUX_DRM_FOURCC_EXT
            push(0x3272, plane.fd); // EGL_DMA_BUF_PLANE0_FD_EXT
            push(0x3273, plane.offset as i32); // EGL_DMA_BUF_PLANE0_OFFSET_EXT
            push(0x3274, plane.stride as i32); // EGL_DMA_BUF_PLANE0_PITCH_EXT
            if modifier != MODIFIER_UNKNOWN {
                push(0x3443, modifier as u32 as i32); // EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT
                push(0x3444, (modifier >> 32) as i32); // EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT
            }
            list[len] = 0x3038; // EGL_NONE
            // SAFETY: `list` is EGL_NONE-terminated and outlives the call; `display` and the entry points were
            // loaded for the display SDL's current context uses; the caller has the target texture bound.
            unsafe {
                let none = std::ptr::null_mut();
                let image = (self.create)(self.display, none, LINUX_DMA_BUF, none, list.as_ptr());
                if image.is_null() {
                    bail!("eglCreateImage failed for {size:?}, stride {}, modifier {modifier:#x}", plane.stride);
                }
                (self.target_texture)(TEXTURE_2D, image);
                // The texture keeps the surface referenced.
                (self.destroy)(self.display, image);
            }
            Ok(())
        }
    }
}

unsafe fn link(gl: &glow::Context, fragment: &str) -> Result<glow::Program> {
    unsafe {
        let program = gl.create_program().map_err(|e| anyhow!(e))?;
        for (kind, text) in [
            (glow::VERTEX_SHADER, VERTEX),
            (glow::FRAGMENT_SHADER, fragment),
        ] {
            let shader = match gl.create_shader(kind) {
                Ok(s) => s,
                Err(e) => {
                    gl.delete_program(program);
                    return Err(anyhow!(e));
                }
            };
            gl.shader_source(shader, text);
            gl.compile_shader(shader);
            if !gl.get_shader_compile_status(shader) {
                let log = gl.get_shader_info_log(shader);
                gl.delete_shader(shader);
                gl.delete_program(program);
                bail!("Shader compile: {log}");
            }
            gl.attach_shader(program, shader);
            gl.delete_shader(shader);
        }
        gl.link_program(program);
        if !gl.get_program_link_status(program) {
            let log = gl.get_program_info_log(program);
            gl.delete_program(program);
            bail!("Shader link: {log}");
        }
        Ok(program)
    }
}

unsafe fn texture(gl: &glow::Context, format: u32, w: u32, h: u32) -> Result<glow::Texture> {
    unsafe {
        let tex = gl.create_texture().map_err(|e| anyhow!(e))?;
        gl.bind_texture(glow::TEXTURE_2D, Some(tex));
        let (layout, kind) = match format {
            glow::RG8 | glow::RG16 => (glow::RG, glow::UNSIGNED_BYTE),
            _ => (glow::RED, glow::UNSIGNED_BYTE),
        };
        let none = glow::PixelUnpackData::Slice(None);
        gl.tex_image_2d(glow::TEXTURE_2D, 0, format as i32, w as i32, h as i32, 0, layout, kind, none);
        for (key, value) in [
            (glow::TEXTURE_MIN_FILTER, glow::NEAREST),
            (glow::TEXTURE_MAG_FILTER, glow::NEAREST),
            (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
            (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
        ] {
            gl.tex_parameter_i32(glow::TEXTURE_2D, key, value as i32);
        }
        Ok(tex)
    }
}

unsafe fn kernel_texture(gl: &glow::Context, from: u32, to: u32, sharpness: Sharpness) -> Result<(glow::Texture, i32)> {
    let (rows, taps) = lanczos_kernel_with_sharpness(from, to, sharpness.strength());
    let bytes: Vec<u8> = rows.iter().flat_map(|f| f.to_ne_bytes()).collect();
    unsafe {
        let tex = texture(gl, glow::R32F, taps as u32 + 1, to)?;
        gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
        gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
        let data = glow::PixelUnpackData::Slice(Some(&bytes));
        gl.tex_sub_image_2d(glow::TEXTURE_2D, 0, 0, 0, taps as i32 + 1, to as i32, glow::RED, glow::FLOAT, data);
        Ok((tex, taps as i32))
    }
}

unsafe fn bind(gl: &glow::Context, unit: u32, tex: glow::Texture, sampler: Option<&glow::UniformLocation>) {
    unsafe {
        gl.active_texture(glow::TEXTURE0 + unit);
        gl.bind_texture(glow::TEXTURE_2D, Some(tex));
        gl.uniform_1_i32(sampler, unit as i32);
    }
}

/// Errors SDL left behind must not be blamed on our calls. Only for setup: `glGetError` waits for the GL thread.
unsafe fn drain_errors(gl: &glow::Context) {
    // SAFETY: the caller has `gl`'s context current; reading the error flag has no other effect.
    unsafe {
        for _ in 0..8 {
            if gl.get_error() == glow::NO_ERROR {
                break;
            }
        }
    }
}

/// SDL caches what it last set in this context, so everything changed here is put back on drop.
struct StateGuard<'a> {
    gl: &'a glow::Context,
    program: i32,
    vao: i32,
    framebuffer: Option<glow::Framebuffer>,
    viewport: [i32; 4],
    active_texture: i32,
    textures: [i32; 3],
    caps: [(u32, bool); 4],
}

impl<'a> StateGuard<'a> {
    fn new(gl: &'a glow::Context, canvas: &WindowCanvas) -> Self {
        // SAFETY: `gl` was loaded from SDL's context, which `canvas` keeps current on this thread.
        unsafe {
            sdl2::sys::SDL_RenderFlush(canvas.raw());
            let active_texture = gl.get_parameter_i32(glow::ACTIVE_TEXTURE);
            let textures = std::array::from_fn(|i| {
                gl.active_texture(glow::TEXTURE0 + i as u32);
                gl.get_parameter_i32(glow::TEXTURE_BINDING_2D)
            });
            let mut viewport = [0; 4];
            gl.get_parameter_i32_slice(glow::VIEWPORT, &mut viewport);
            gl.active_texture(glow::TEXTURE0);
            Self {
                program: gl.get_parameter_i32(glow::CURRENT_PROGRAM),
                vao: gl.get_parameter_i32(glow::VERTEX_ARRAY_BINDING),
                framebuffer: gl.get_parameter_framebuffer(glow::DRAW_FRAMEBUFFER_BINDING),
                viewport,
                active_texture,
                textures,
                caps: [glow::BLEND, glow::SCISSOR_TEST, glow::CULL_FACE, glow::DEPTH_TEST]
                    .map(|c| (c, gl.is_enabled(c))),
                gl,
            }
        }
    }
}

impl Drop for StateGuard<'_> {
    fn drop(&mut self) {
        let gl = self.gl;
        let id = |v: i32| NonZeroU32::new(v as u32);
        // SAFETY: the context is still current (the guard lives inside one call on SDL's thread) and every value
        // put back was read from this context when the guard was made.
        unsafe {
            gl.use_program(id(self.program).map(glow::NativeProgram));
            gl.bind_vertex_array(id(self.vao).map(glow::NativeVertexArray));
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, self.framebuffer);
            let [x, y, w, h] = self.viewport;
            gl.viewport(x, y, w, h);
            for (i, &t) in self.textures.iter().enumerate() {
                gl.active_texture(glow::TEXTURE0 + i as u32);
                gl.bind_texture(glow::TEXTURE_2D, id(t).map(glow::NativeTexture));
            }
            gl.active_texture(self.active_texture as u32);
            for (cap, on) in self.caps {
                if on { gl.enable(cap) } else { gl.disable(cap) }
            }
        }
    }
}

/// For calls that only rebind the 2D texture of the active unit: one query instead of [`StateGuard`]'s dozen.
struct TextureGuard<'a> {
    gl: &'a glow::Context,
    texture: i32,
}

impl<'a> TextureGuard<'a> {
    fn new(gl: &'a glow::Context, canvas: &WindowCanvas) -> Self {
        // SAFETY: `gl` was loaded from SDL's context, which `canvas` keeps current on this thread.
        unsafe {
            sdl2::sys::SDL_RenderFlush(canvas.raw());
            Self {
                texture: gl.get_parameter_i32(glow::TEXTURE_BINDING_2D),
                gl,
            }
        }
    }
}

impl Drop for TextureGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: the context is still current (the guard lives inside one call on SDL's thread) and the active
        // unit is the one the binding was read from, since nothing guarded by this changes it.
        unsafe {
            let id = NonZeroU32::new(self.texture as u32).map(glow::NativeTexture);
            self.gl.bind_texture(glow::TEXTURE_2D, id);
        }
    }
}

/// Puts back the pixel unpack layout SDL uses for its own texture uploads.
struct UnpackGuard<'a> {
    gl: &'a glow::Context,
    unpack: [i32; 2],
}

impl<'a> UnpackGuard<'a> {
    fn new(gl: &'a glow::Context) -> Self {
        // SAFETY: the caller has `gl`'s context current; reading pixel store state has no other effect.
        let unpack = unsafe { [glow::UNPACK_ALIGNMENT, glow::UNPACK_ROW_LENGTH].map(|k| gl.get_parameter_i32(k)) };
        Self { gl, unpack }
    }
}

impl Drop for UnpackGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: the context is still current (the guard lives inside one call on SDL's thread).
        unsafe {
            self.gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, self.unpack[0]);
            self.gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, self.unpack[1]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sdl2::pixels::{Color, PixelFormatEnum};

    const W: u32 = 1920;
    const H: u32 = 1080;

    /// Same arithmetic as the host's GPU: 8-bit studio levels scaled to 10 bits, MSB-aligned.
    fn p010(v: f64, offset: f64, span: f64) -> u16 {
        (((offset + v * span) * 1023.0 / 255.0).round() as u16) << 6
    }

    fn picture(rgb: impl Fn(u32, u32) -> [f64; 3]) -> (Vec<u8>, Vec<u8>) {
        let (mut y, mut uv) = (Vec::new(), Vec::new());
        let luma = |c: [f64; 3]| 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2];
        for j in 0..H {
            for i in 0..W {
                y.extend(p010(luma(rgb(i, j)), 16.0, 219.0).to_le_bytes());
            }
        }
        for j in (0..H).step_by(2) {
            for i in (0..W).step_by(2) {
                let c = rgb(i, j);
                uv.extend(p010((c[2] - luma(c)) / 1.8556, 128.0, 224.0).to_le_bytes());
                uv.extend(p010((c[0] - luma(c)) / 1.5748, 128.0, 224.0).to_le_bytes());
            }
        }
        (y, uv)
    }

    /// Draws a 1080p picture on a Deck-sized window and returns its RGB pixels.
    fn show(app: &mut (GlVideo, WindowCanvas), rgb: impl Fn(u32, u32) -> [f64; 3]) -> Vec<[u8; 3]> {
        let (y, uv) = picture(rgb);
        let stride = W as usize * 2;
        let planes =
            Planes { width: W, height: H, ten_bit: true, y: &y, y_stride: stride, uv: &uv, uv_stride: stride };
        let (video, canvas) = app;
        canvas.set_draw_color(Color::RGB(0, 0, 0));
        canvas.clear();
        video.upload(canvas, &planes).unwrap();
        video.draw(canvas, Rect::new(0, 40, 1280, 720)).unwrap();
        // SDL must still be able to draw its HUD on top.
        canvas.set_draw_color(Color::RGB(10, 200, 30));
        canvas.fill_rect(Rect::new(0, 0, 20, 20)).unwrap();
        let px = canvas.read_pixels(None, PixelFormatEnum::RGB24).unwrap();
        canvas.present();
        px.as_chunks::<3>().0.to_vec()
    }

    fn mean(px: &[[u8; 3]], x: u32, y: u32, size: u32) -> [f64; 3] {
        let mut sum = [0.0; 3];
        for j in y..y + size {
            for i in x..x + size {
                for c in 0..3 {
                    sum[c] += px[(j * 1280 + i) as usize][c] as f64;
                }
            }
        }
        sum.map(|s| s / (size * size) as f64)
    }

    /// Needs a GPU: `SDL_VIDEODRIVER=offscreen cargo test -p streamdeck-client -- --ignored gpu`
    #[test]
    #[ignore]
    fn gpu_renders_exact_levels_and_geometry() {
        let sdl = sdl2::init().unwrap();
        sdl2::hint::set("SDL_RENDER_DRIVER", "opengl");
        let window = sdl.video().unwrap().window("test", 1280, 800).build().unwrap();
        let canvas = window.into_canvas().build().unwrap();
        let video = GlVideo::new(&canvas).unwrap();
        let mut app = (video, canvas);

        let black = show(&mut app, |_, _| [0.0; 3]);
        assert!(black[1280 * 40..].iter().all(|p| *p == [0; 3]), "black must stay exactly black");
        assert_eq!(black[5 * 1280 + 5], [10, 200, 30], "SDL drawing after video");

        let white = show(&mut app, |_, _| [1.0; 3]);
        assert!(white[1280 * 41..1280 * 759].iter().all(|p| p.iter().all(|&c| c >= 254)));
        assert_eq!(white[1280 * 39 + 600], [0; 3], "letterbox above");
        assert_eq!(white[1280 * 760 + 600], [0; 3], "letterbox below");

        // Levels between two 8-bit codes must survive as dither, i.e. on average.
        for level in [2.5, 10.25, 60.0, 127.5, 200.75] {
            let got = mean(&show(&mut app, |_, _| [level / 255.0; 3]), 400, 300, 128);
            assert!(got.iter().all(|g| (g - level).abs() < 0.35), "grey {level} shown as {got:?}");
        }
        for color in [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0], [0.8, 0.4, 0.2]] {
            let got = mean(&show(&mut app, |_, _| color), 400, 300, 64);
            assert!((0..3).all(|c| (got[c] - color[c] * 255.0).abs() < 1.2), "{color:?} shown as {got:?}");
        }

        // Orientation and alignment: a white top-left quadrant, edges exactly half way.
        let quad = show(&mut app, |x, y| [f64::from(u8::from(x < W / 2 && y < H / 2)); 3]);
        assert!(mean(&quad, 600, 360, 32)[1] > 250.0 && mean(&quad, 660, 360, 32)[1] < 5.0);
        assert!(mean(&quad, 600, 440, 32)[1] < 5.0);
        let row = &quad[200 * 1280..201 * 1280];
        assert!((i32::from(row[639][1]) + i32::from(row[640][1]) - 255).abs() <= 3, "edge off centre");

        // Detail finer than the panel must average out instead of shimmering.
        let stripes = show(&mut app, |x, _| [f64::from(x % 2); 3]);
        let flat = &stripes[300 * 1280 + 300..300 * 1280 + 900];
        assert!(flat.iter().all(|p| (90..=165).contains(&p[1])), "aliasing: {:?}", &flat[..8]);
    }

    #[test]
    fn kernel_is_identity_at_native_size_and_always_sums_to_one() {
        let (rows, taps) = lanczos_kernel(1280, 1280);
        for (x, row) in rows.chunks_exact(taps + 1).enumerate() {
            let hit = row[1..].iter().position(|w| (w - 1.0).abs() < 1e-6).unwrap();
            assert_eq!(row[0] as i32 + hit as i32, x as i32);
        }
        for (from, to) in [(1920, 1280), (1080, 720), (1280, 1920), (2560, 1280)] {
            let (rows, taps) = lanczos_kernel(from, to);
            assert_eq!(rows.len(), to as usize * (taps + 1));
            assert!(rows.chunks_exact(taps + 1).all(|r| (r[1..].iter().sum::<f32>() - 1.0).abs() < 1e-5));
        }
    }
    #[test]
    fn sharpening_preserves_dc_and_increases_center_weight() {
        for (from, to) in [(1280, 1280), (1280, 1920), (1920, 1280), (3840, 1280)] {
            let (off, taps) = lanczos_kernel(from, to);
            assert_eq!(lanczos_kernel_with_sharpness(from, to, Sharpness::Off.strength()), (off.clone(), taps));
            let (subtle, subtle_taps) = lanczos_kernel_with_sharpness(from, to, Sharpness::Subtle.strength());
            let (crisp, crisp_taps) = lanczos_kernel_with_sharpness(from, to, Sharpness::Crisp.strength());
            assert_eq!((subtle_taps, crisp_taps), (taps, taps));
            for ((off, subtle), crisp) in off.chunks_exact(taps + 1)
                .zip(subtle.chunks_exact(taps + 1))
                .zip(crisp.chunks_exact(taps + 1))
            {
                let peak = |row: &[f32]| row[1..].iter().copied().fold(0.0, f32::max);
                assert!(peak(off) < peak(subtle) && peak(subtle) < peak(crisp));
                assert!(peak(crisp) < 1.15);
                assert!(crisp[1..].iter().all(|&weight| weight > -0.25));
                for row in [off, subtle, crisp] {
                    assert!((row[1..].iter().sum::<f32>() - 1.0).abs() < 1e-6);
                }
            }
        }
    }

}
