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

#[derive(Default)]
struct LiveRate {
    /// The encoder's own rate-control buffer, replayed with a new bitrate. Empty until the first frame.
    template: Vec<u8>,
    dpy: usize,
    context: c_uint,
    /// Overrides every rate GStreamer sends (it re-sends its stale property value with each keyframe).
    kbps: Option<u32>,
    dirty: bool,
}

static LIVE: Mutex<LiveRate> = Mutex::new(LiveRate {
    template: Vec::new(),
    dpy: 0,
    context: 0,
    kbps: None,
    dirty: false,
});

thread_local! {
    /// Set on the threads that feed an encoder other than the Deck's (the browser's): its rate stays its own.
    static FOREIGN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the encoder fed by the calling thread is left out of live retargeting (`true`: the browser's) or is the one
/// `set_bitrate` retargets (`false`: the Deck's). GStreamer's VA encoders create their rate-control buffers in the
/// thread that pushes the frame, so a pad probe on each encoder's sink pad sets this for every frame: streaming threads
/// come from a pool, and a thread that fed the browser's encoder may feed the Deck's next. Without it a second encoder
/// in the process would become the one `set_bitrate` retargets, or take the Deck's rate.
pub fn set_thread_foreign(foreign: bool) {
    FOREIGN.with(|f| f.set(foreign));
}

/// Forget the previous encoder. Call before starting a new one.
pub fn reset() {
    *LIVE.lock().unwrap_or_else(|e| e.into_inner()) = LiveRate::default();
}

/// Retargets the running encoder from its next frame on. Returns false if that is not possible (yet).
pub fn set_bitrate(kbps: u32) -> bool {
    let mut live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    if live.template.is_empty() {
        return false;
    }
    live.dirty |= live.kbps != Some(kbps);
    live.kbps = Some(kbps);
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
                if FOREIGN.with(std::cell::Cell::get) {
                    return unsafe {
                        (va.create_buffer)(dpy, context, buf_type, size, num, copy.as_mut_ptr().cast(), buf_id)
                    };
                }
                let mut live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
                live.template = copy.clone();
                live.dpy = dpy as usize;
                live.context = context;
                if let Some(kbps) = live.kbps {
                    patch_first_field(&mut copy, kbps.saturating_mul(1000));
                    live.dirty = false;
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
        let mut live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
        match live.kbps {
            Some(kbps) if live.dirty && live.dpy == dpy as usize && live.context == context => {
                live.dirty = false;
                let mut buf = live.template.clone();
                patch_first_field(&mut buf, kbps.saturating_mul(1000));
                Some(buf)
            }
            _ => None,
        }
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
        if !submitted {
            let mut live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
            if live.dpy == dpy as usize && live.context == context {
                live.dirty = true;
            }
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
