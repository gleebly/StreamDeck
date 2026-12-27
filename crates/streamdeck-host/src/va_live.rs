//! Live encoder bitrate changes without a keyframe.
//!
//! GStreamer's VA encoders restart the whole coding session (and emit an IDR) whenever their `bitrate`
//! property changes. The driver itself needs none of that: VA-API accepts a new rate-control parameter
//! buffer with any frame and the rate controller simply retargets. GStreamer offers no way to send one,
//! so this module defines `vaCreateBuffer` / `vaEndPicture` in the host executable. The dynamic linker
//! resolves libgstva's calls to these first (see build.rs, which exports them); both forward to libva.
//!
//! If interposition does not take effect for any reason, `set_bitrate` returns false and the caller falls
//! back to the GStreamer property.

use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::sync::{Mutex, OnceLock};

type VaDisplay = *mut c_void;
type CreateBufferFn =
    unsafe extern "C" fn(VaDisplay, c_uint, c_int, c_uint, c_uint, *mut c_void, *mut c_uint) -> c_int;
type RenderPictureFn = unsafe extern "C" fn(VaDisplay, c_uint, *mut c_uint, c_int) -> c_int;
type DestroyBufferFn = unsafe extern "C" fn(VaDisplay, c_uint) -> c_int;
type EndPictureFn = unsafe extern "C" fn(VaDisplay, c_uint) -> c_int;
type QueryVendorStringFn = unsafe extern "C" fn(VaDisplay) -> *const c_char;

const VA_STATUS_SUCCESS: c_int = 0;
const VA_STATUS_ERROR_OPERATION_FAILED: c_int = 1;
// enum VABufferType / VAEncMiscParameterType, va.h
const MISC_PARAMETER_BUFFER: c_int = 27;
const MISC_RATE_CONTROL: u32 = 1;
const MISC_QUALITY_LEVEL: u32 = 6;
/// Mesa reads the quality level as a bitfield: valid(1) | preset "balanced"(1 << 1) | VBAQ(1 << 4).
/// Measured on VCN 4 at 1080p: preset "quality" (21) gains at most 0.07 VMAF but takes 1.4 ms longer per frame.
const MESA_BALANCED_VBAQ: u32 = 19;

/// Has Mesa keep the encoder's clocks up between frames. Measured on VCN 4 at 1080p90: 0.4 ms sooner per frame, 0.3 to
/// 0.9 ms with the GPU busy. The decoder's counterpart did nothing for the Deck.
pub const MESA_DEBUG: (&str, &str) = ("AMD_DEBUG", "lowlatencyenc");

/// Offset of `rc_flags` in a rate-control buffer (type tag, then six u32 fields), and its `disable_bit_stuffing`.
/// Otherwise CBR pads simple pictures up to the target: a menu screen was 99% filler, all of it sent over Wi-Fi.
const RC_FLAGS: std::ops::Range<usize> = 28..32;
const DISABLE_BIT_STUFFING: u32 = 1 << 2;

struct Libva {
    create_buffer: CreateBufferFn,
    render_picture: RenderPictureFn,
    destroy_buffer: DestroyBufferFn,
    end_picture: EndPictureFn,
    query_vendor_string: Option<QueryVendorStringFn>,
}

fn libva() -> Option<&'static Libva> {
    static LIB: OnceLock<Option<Libva>> = OnceLock::new();
    LIB.get_or_init(|| unsafe {
        // An explicit handle: dlsym on it skips the interposed symbols in this executable.
        let h = libc::dlopen(c"libva.so.2".as_ptr(), libc::RTLD_NOW);
        if h.is_null() {
            return None;
        }
        let sym = |name: &std::ffi::CStr| {
            let p = libc::dlsym(h, name.as_ptr());
            (!p.is_null()).then_some(p)
        };
        Some(Libva {
            create_buffer: std::mem::transmute::<*mut c_void, CreateBufferFn>(sym(c"vaCreateBuffer")?),
            render_picture: std::mem::transmute::<*mut c_void, RenderPictureFn>(sym(c"vaRenderPicture")?),
            destroy_buffer: std::mem::transmute::<*mut c_void, DestroyBufferFn>(sym(c"vaDestroyBuffer")?),
            end_picture: std::mem::transmute::<*mut c_void, EndPictureFn>(sym(c"vaEndPicture")?),
            query_vendor_string: sym(c"vaQueryVendorString")
                .map(|p| std::mem::transmute::<*mut c_void, QueryVendorStringFn>(p)),
        })
    })
    .as_ref()
}

/// The encoders in this process: the Deck's, and a browser stream's (by its number).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Encoder {
    #[default]
    Deck,
    Browser(u64),
}

#[derive(Default)]
struct LiveRate {
    owner: Encoder,
    /// The encoder's own rate-control buffer, replayed with a new bitrate.
    template: Vec<u8>,
    dpy: usize,
    context: c_uint,
    /// Overrides every rate GStreamer sends (it re-sends its stale property value with each keyframe).
    kbps: Option<u32>,
    dirty: bool,
}

/// One entry per encoder that has sent a rate-control buffer: VA contexts are per encoder, so a buffer and the
/// picture it belongs to always meet the same entry.
static LIVE: Mutex<Vec<LiveRate>> = Mutex::new(Vec::new());

thread_local! {
    /// The encoder fed by this thread.
    static ENCODER: std::cell::Cell<Encoder> = const { std::cell::Cell::new(Encoder::Deck) };
}

fn live() -> std::sync::MutexGuard<'static, Vec<LiveRate>> {
    LIVE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Names the encoder fed by the calling thread. GStreamer's VA encoders create their rate-control buffers in the
/// thread that pushes the frame, so a pad probe on each encoder's sink pad calls this for every frame: streaming
/// threads come from a pool, and a thread that fed the browser's encoder may feed the Deck's next. Without it one
/// encoder would take another's rate.
pub fn set_thread_encoder(encoder: Encoder) {
    ENCODER.with(|e| e.set(encoder));
}

/// Forget an encoder. Call before starting a new one in its place, and when it is gone.
pub fn forget(encoder: Encoder) {
    live().retain(|l| l.owner != encoder);
}

/// Forget the Deck's previous encoder. Call before starting a new one.
pub fn reset() {
    forget(Encoder::Deck);
}

/// Retargets the Deck's running encoder from its next frame on. Returns false if that is not possible (yet).
pub fn set_bitrate(kbps: u32) -> bool {
    set_bitrate_of(Encoder::Deck, kbps)
}

/// Retargets a running encoder from its next frame on. Returns false if that is not possible (yet): it has not
/// encoded a frame, or interposition did not take effect.
pub fn set_bitrate_of(encoder: Encoder, kbps: u32) -> bool {
    let mut live = live();
    let Some(entry) = live.iter_mut().find(|l| l.owner == encoder) else {
        return false;
    };
    entry.dirty |= entry.kbps != Some(kbps);
    entry.kbps = Some(kbps);
    true
}

/// `VAEncMiscParameterBuffer` is a u32 type tag followed by the payload; the first payload field of both
/// structs patched here (`bits_per_second`, `quality_level`) is a u32.
fn patch_first_field(buf: &mut [u8], value: u32) {
    buf[4..8].copy_from_slice(&value.to_ne_bytes());
}

/// # Safety
/// Same contract as libva's `vaCreateBuffer`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vaCreateBuffer(
    dpy: VaDisplay,
    context: c_uint,
    buf_type: c_int,
    size: c_uint,
    num: c_uint,
    data: *mut c_void,
    buf_id: *mut c_uint,
) -> c_int {
    let Some(va) = libva() else {
        return VA_STATUS_ERROR_OPERATION_FAILED;
    };
    let len = (size as usize).saturating_mul(num as usize);
    if buf_type == MISC_PARAMETER_BUFFER && num == 1 && !data.is_null() && len >= 8 {
        let mut copy = unsafe { std::slice::from_raw_parts(data as *const u8, len) }.to_vec();
        let kind = u32::from_ne_bytes([copy[0], copy[1], copy[2], copy[3]]);
        match kind {
            MISC_RATE_CONTROL => {
                if let Some(field) = copy.get_mut(RC_FLAGS) {
                    let flags = u32::from_ne_bytes([field[0], field[1], field[2], field[3]])
                        | DISABLE_BIT_STUFFING;
                    field.copy_from_slice(&flags.to_ne_bytes());
                }
                let owner = ENCODER.with(std::cell::Cell::get);
                let mut live = live();
                let index = match live.iter().position(|l| l.owner == owner) {
                    Some(i) => i,
                    None => {
                        live.push(LiveRate { owner, ..LiveRate::default() });
                        live.len() - 1
                    }
                };
                let entry = &mut live[index];
                entry.template = copy.clone();
                entry.dpy = dpy as usize;
                entry.context = context;
                if let Some(kbps) = entry.kbps {
                    patch_first_field(&mut copy, kbps.saturating_mul(1000));
                    entry.dirty = false;
                }
            }
            MISC_QUALITY_LEVEL if is_mesa(va, dpy) => {
                patch_first_field(&mut copy, MESA_BALANCED_VBAQ)
            }
            _ => {}
        }
        return unsafe {
            (va.create_buffer)(dpy, context, buf_type, size, num, copy.as_mut_ptr().cast(), buf_id)
        };
    }
    unsafe { (va.create_buffer)(dpy, context, buf_type, size, num, data, buf_id) }
}

/// # Safety
/// Same contract as libva's `vaEndPicture`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vaEndPicture(dpy: VaDisplay, context: c_uint) -> c_int {
    let Some(va) = libva() else { return VA_STATUS_ERROR_OPERATION_FAILED };
    let pending = {
        let mut live = live();
        live.iter_mut()
            .find(|l| l.dirty && l.dpy == dpy as usize && l.context == context)
            .and_then(|l| {
                l.dirty = false;
                let kbps = l.kbps?;
                let mut buf = l.template.clone();
                patch_first_field(&mut buf, kbps.saturating_mul(1000));
                Some(buf)
            })
    };
    let mut created_id: Option<c_uint> = None;
    if let Some(mut buf) = pending {
        let mut id: c_uint = 0;
        let submitted = unsafe {
            let len = buf.len() as c_uint;
            let st = (va.create_buffer)(
                dpy, context, MISC_PARAMETER_BUFFER, len, 1, buf.as_mut_ptr().cast(), &mut id,
            );
            if st == VA_STATUS_SUCCESS {
                created_id = Some(id);
                (va.render_picture)(dpy, context, &mut id, 1) == VA_STATUS_SUCCESS
            } else {
                false
            }
        };
        if !submitted
            && let Some(l) = live().iter_mut().find(|l| l.dpy == dpy as usize && l.context == context)
        {
            l.dirty = true;
        }
    }
    let end_status = unsafe { (va.end_picture)(dpy, context) };
    if let Some(id) = created_id {
        unsafe {
            (va.destroy_buffer)(dpy, id);
        }
    }
    end_status
}

/// The quality bitfield is Mesa-specific; other drivers read the field as a plain 1..N scale.
fn is_mesa(va: &Libva, dpy: VaDisplay) -> bool {
    if let Some(query) = va.query_vendor_string {
        let ptr = unsafe { query(dpy) };
        if !ptr.is_null() {
            let vendor = unsafe { CStr::from_ptr(ptr) }.to_string_lossy();
            return vendor.contains("Mesa") || vendor.contains("Gallium");
        }
    }
    static MESA: OnceLock<bool> = OnceLock::new();
    *MESA.get_or_init(|| {
        std::fs::read_to_string("/sys/class/drm/renderD128/device/vendor")
            .is_ok_and(|v| v.trim() == "0x1002")
    })
}
