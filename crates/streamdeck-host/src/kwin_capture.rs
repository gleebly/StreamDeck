use anyhow::{Result, bail};
use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::ptr;
use std::time::{Duration, Instant};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

#[repr(C)]
struct WlDisplay {
    _private: [u8; 0],
}
#[repr(C)]
struct WlProxy {
    _private: [u8; 0],
}

#[repr(C)]
struct WlMessage {
    name: *const c_char,
    signature: *const c_char,
    types: *const *const WlInterface,
}

#[repr(C)]
struct WlInterface {
    name: *const c_char,
    version: c_int,
    method_count: c_int,
    methods: *const WlMessage,
    event_count: c_int,
    events: *const WlMessage,
}

// SAFETY: WlInterface / WlMessage contain only static immutable protocol metadata pointers.
unsafe impl Sync for WlInterface {}
unsafe impl Sync for WlMessage {}

#[link(name = "wayland-client")]
unsafe extern "C" {
    static wl_registry_interface: WlInterface;
    static wl_output_interface: WlInterface;

    fn wl_display_connect(name: *const c_char) -> *mut WlDisplay;
    fn wl_display_disconnect(display: *mut WlDisplay);
    static wl_callback_interface: WlInterface;
    #[cfg(test)]
    fn wl_display_connect_to_fd(fd: c_int) -> *mut WlDisplay;
    fn wl_display_dispatch_pending(display: *mut WlDisplay) -> c_int;
    fn wl_display_flush(display: *mut WlDisplay) -> c_int;
    fn wl_display_get_fd(display: *mut WlDisplay) -> c_int;
    fn wl_display_read_events(display: *mut WlDisplay) -> c_int;
    fn wl_display_prepare_read(display: *mut WlDisplay) -> c_int;
    fn wl_display_cancel_read(display: *mut WlDisplay);
    fn wl_display_get_error(display: *mut WlDisplay) -> c_int;

    fn wl_proxy_marshal_constructor(
        proxy: *mut WlProxy,
        opcode: u32,
        interface: *const WlInterface,
        ...
    ) -> *mut WlProxy;
    fn wl_proxy_marshal_constructor_versioned(
        proxy: *mut WlProxy,
        opcode: u32,
        interface: *const WlInterface,
        version: u32,
        ...
    ) -> *mut WlProxy;
    fn wl_proxy_marshal(proxy: *mut WlProxy, opcode: u32, ...);
    fn wl_proxy_add_listener(
        proxy: *mut WlProxy,
        implementation: *const *const c_void,
        data: *mut c_void,
    ) -> c_int;
    fn wl_proxy_destroy(proxy: *mut WlProxy);
}

unsafe extern "C" fn sync_done(data: *mut c_void, _: *mut WlProxy, _: u32) {
    // SAFETY: roundtrip keeps this flag alive until it destroys the callback.
    unsafe { *data.cast::<bool>() = true };
}

static SYNC_LISTENER: SyncFnTable<1> = SyncFnTable([sync_done as *const c_void]);

/// Like wl_display_roundtrip, with one absolute deadline shared by all phases of a query.
/// SAFETY: the caller exclusively drives this display and holds no borrows of listener data.
unsafe fn roundtrip(dpy: *mut WlDisplay, deadline: Instant) -> bool {
    unsafe {
        // wl_display.sync (opcode 0) orders this callback after preceding requests.
        let callback = wl_proxy_marshal_constructor(dpy.cast(), 0, &wl_callback_interface, ptr::null::<c_void>());
        if callback.is_null() {
            return false;
        }
        let mut done = false;
        let installed = wl_proxy_add_listener(callback, SYNC_LISTENER.0.as_ptr(), (&raw mut done).cast()) == 0;
        let fd = wl_display_get_fd(dpy);
        while installed && Instant::now() < deadline {
            if wl_display_dispatch_pending(dpy) < 0 || done {
                break;
            }
            if wl_display_prepare_read(dpy) != 0 {
                continue;
            }
            // Every prepared read must be consumed or cancelled, including on timeout and EINTR.
            let mut events = libc::POLLIN;
            if wl_display_flush(dpy) < 0 {
                if std::io::Error::last_os_error().kind() != std::io::ErrorKind::WouldBlock {
                    wl_display_cancel_read(dpy);
                    break;
                }
                events |= libc::POLLOUT;
            }
            let mut pfd = libc::pollfd { fd, events, revents: 0 };
            let remaining = deadline.saturating_duration_since(Instant::now());
            let timeout = remaining.as_millis().min(c_int::MAX as u128) as c_int;
            let ready = libc::poll(&mut pfd, 1, timeout);
            if ready > 0 && pfd.revents & libc::POLLIN != 0 {
                if wl_display_read_events(dpy) < 0 {
                    break;
                }
            } else {
                let interrupted = ready < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted;
                wl_display_cancel_read(dpy);
                if !interrupted && (ready <= 0 || pfd.revents & libc::POLLOUT == 0) {
                    break;
                }
            }
        }
        wl_proxy_destroy(callback);
        done
    }
}

// Static Wayland protocol descriptors for `zkde_screencast_unstable_v1` and `kde_output_order_v1`.
static STREAM_REQUESTS: [WlMessage; 1] = [WlMessage {
    name: c"close".as_ptr(),
    signature: c"".as_ptr(),
    types: ptr::null(),
}];
static STREAM_EVENTS: [WlMessage; 4] = [
    WlMessage {
        name: c"closed".as_ptr(),
        signature: c"".as_ptr(),
        types: ptr::null(),
    },
    WlMessage {
        name: c"created".as_ptr(),
        signature: c"u".as_ptr(),
        types: ptr::null(),
    },
    WlMessage {
        name: c"failed".as_ptr(),
        signature: c"s".as_ptr(),
        types: ptr::null(),
    },
    WlMessage {
        name: c"serial".as_ptr(),
        signature: c"uu".as_ptr(),
        types: ptr::null(),
    },
];
static ZKDE_SCREENCAST_STREAM_INTERFACE: WlInterface = WlInterface {
    name: c"zkde_screencast_stream_unstable_v1".as_ptr(),
    version: 6,
    method_count: 1,
    methods: STREAM_REQUESTS.as_ptr(),
    event_count: 4,
    events: STREAM_EVENTS.as_ptr(),
};

// Type arrays of requests, one entry per argument: the interface of each new_id or object, null for the rest.
// Built at runtime, because `wl_output_interface` is an extern static.
struct SyncTypes<const N: usize>([*const WlInterface; N]);
// SAFETY: the pointers name immutable protocol descriptors that outlive every proxy using them.
unsafe impl<const N: usize> Sync for SyncTypes<N> {}

struct SyncFnTable<const N: usize>([*const c_void; N]);
unsafe impl<const N: usize> Sync for SyncFnTable<N> {}

static ORDER_REQUESTS: [WlMessage; 1] = [WlMessage {
    name: c"destroy".as_ptr(),
    signature: c"".as_ptr(),
    types: ptr::null(),
}];
static ORDER_EVENTS: [WlMessage; 2] = [
    WlMessage {
        name: c"output".as_ptr(),
        signature: c"s".as_ptr(),
        types: ptr::null(),
    },
    WlMessage {
        name: c"done".as_ptr(),
        signature: c"".as_ptr(),
        types: ptr::null(),
    },
];
static KDE_OUTPUT_ORDER_INTERFACE: WlInterface = WlInterface {
    name: c"kde_output_order_v1".as_ptr(),
    version: 1,
    method_count: 1,
    methods: ORDER_REQUESTS.as_ptr(),
    event_count: 2,
    events: ORDER_EVENTS.as_ptr(),
};

struct OutputEntry {
    proxy: *mut WlProxy,
    name: String,
    /// Current mode: pixel size before rotation, and refresh in mHz.
    mode: Option<(u32, u32, u32)>,
    sideways: bool,
}

struct CaptureState {
    outputs: Vec<*mut OutputEntry>,
    ordered_names: Vec<String>,
    sc_mgr: *mut WlProxy,
    /// The version `sc_mgr` was bound at: `stream_virtual_output` needs 2.
    sc_version: u32,
    sc_iface: Box<WlInterface>,
    _sc_msgs: Box<[WlMessage; 4]>,
    _sc_types: Box<SyncTypes<3>>,
    _sc_window_types: Box<SyncTypes<3>>,
    _sc_virtual_types: Box<SyncTypes<6>>,
    order_mgr: *mut WlProxy,
    node_id: Option<u32>,
    error: Option<String>,
    closed: bool,
}

/// Destroys every proxy, disconnects, then frees `state`.
///
/// # Safety
/// `state` comes from `Box::into_raw` and is not used again by the caller; no other reference to it is live.
unsafe fn cleanup_wayland(
    state_ptr: *mut CaptureState,
    reg: *mut WlProxy,
    stream: *mut WlProxy,
    dpy: *mut WlDisplay,
) {
    unsafe {
        // No dispatch runs below, so no listener can create a second reference while this one lives.
        let state = &mut *state_ptr;
        if !stream.is_null() {
            wl_proxy_marshal(stream, 0); // close
            wl_proxy_destroy(stream);
        }
        if !state.order_mgr.is_null() {
            wl_proxy_marshal(state.order_mgr, 0);
            wl_proxy_destroy(state.order_mgr);
            state.order_mgr = ptr::null_mut();
        }
        if !state.sc_mgr.is_null() {
            wl_proxy_marshal(state.sc_mgr, 2); // destroy
            wl_proxy_destroy(state.sc_mgr);
            state.sc_mgr = ptr::null_mut();
        }
        for raw in state.outputs.drain(..) {
            let entry = Box::from_raw(raw);
            wl_proxy_destroy(entry.proxy);
        }
        if !reg.is_null() {
            wl_proxy_destroy(reg);
        }
        wl_display_flush(dpy);
        wl_display_disconnect(dpy);
        // Every proxy that had `state` as listener data is gone, so no callback can reach it after this.
        drop(Box::from_raw(state_ptr));
    }
}

unsafe extern "C" fn out_geometry(
    data: *mut c_void,
    _o: *mut WlProxy,
    _x: i32,
    _y: i32,
    _pw: i32,
    _ph: i32,
    _sub: i32,
    _make: *const c_char,
    _model: *const c_char,
    transform: i32,
) {
    if !data.is_null() {
        // wl_output transforms 1, 3, 5 and 7 are the quarter turns.
        unsafe { &mut *(data as *mut OutputEntry) }.sideways = transform & 1 == 1;
    }
}
unsafe extern "C" fn out_mode(data: *mut c_void, _o: *mut WlProxy, flags: u32, w: i32, h: i32, mhz: i32) {
    const CURRENT: u32 = 1;
    if !data.is_null() && flags & CURRENT != 0 && w > 0 && h > 0 {
        unsafe { &mut *(data as *mut OutputEntry) }.mode = Some((w as u32, h as u32, mhz.max(0) as u32));
    }
}
unsafe extern "C" fn out_done(_d: *mut c_void, _o: *mut WlProxy) {}
unsafe extern "C" fn out_scale(_d: *mut c_void, _o: *mut WlProxy, _f: i32) {}
unsafe extern "C" fn out_name(data: *mut c_void, _o: *mut WlProxy, name: *const c_char) {
    if !data.is_null() && !name.is_null() {
        let entry = unsafe { &mut *(data as *mut OutputEntry) };
        entry.name = unsafe { CStr::from_ptr(name) }.to_string_lossy().into_owned();
    }
}
unsafe extern "C" fn out_desc(_d: *mut c_void, _o: *mut WlProxy, _desc: *const c_char) {}

static OUT_LISTENER: SyncFnTable<6> = SyncFnTable([
    out_geometry as *const c_void,
    out_mode as *const c_void,
    out_done as *const c_void,
    out_scale as *const c_void,
    out_name as *const c_void,
    out_desc as *const c_void,
]);

/// Listener data: the `Vec<String>` that collects the names, main output first.
unsafe extern "C" fn order_output(data: *mut c_void, _p: *mut WlProxy, name: *const c_char) {
    if !data.is_null() && !name.is_null() {
        let names = unsafe { &mut *(data as *mut Vec<String>) };
        let s = unsafe { CStr::from_ptr(name) }.to_string_lossy().into_owned();
        if !names.contains(&s) {
            names.push(s);
        }
    }
}
unsafe extern "C" fn order_done(_data: *mut c_void, _p: *mut WlProxy) {}
static ORDER_LISTENER: SyncFnTable<2> =
    SyncFnTable([order_output as *const c_void, order_done as *const c_void]);

unsafe extern "C" fn sc_closed(data: *mut c_void, _p: *mut WlProxy) {
    if !data.is_null() {
        let st = unsafe { &mut *(data as *mut CaptureState) };
        st.closed = true;
    }
}
unsafe extern "C" fn sc_created(data: *mut c_void, _p: *mut WlProxy, node: u32) {
    if !data.is_null() {
        let st = unsafe { &mut *(data as *mut CaptureState) };
        st.node_id = Some(node);
    }
}
unsafe extern "C" fn sc_failed(data: *mut c_void, _p: *mut WlProxy, err: *const c_char) {
    if !data.is_null() {
        let st = unsafe { &mut *(data as *mut CaptureState) };
        let msg = if err.is_null() {
            "unknown KWin screencast failure".to_string()
        } else {
            unsafe { CStr::from_ptr(err) }.to_string_lossy().into_owned()
        };
        st.error = Some(msg);
    }
}
unsafe extern "C" fn sc_serial(_data: *mut c_void, _p: *mut WlProxy, _hi: u32, _lo: u32) {}

static STREAM_LISTENER: SyncFnTable<4> = SyncFnTable([
    sc_closed as *const c_void,
    sc_created as *const c_void,
    sc_failed as *const c_void,
    sc_serial as *const c_void,
]);

unsafe extern "C" fn reg_global(
    data: *mut c_void,
    reg: *mut WlProxy,
    name: u32,
    iface: *const c_char,
    ver: u32,
) {
    if data.is_null() || iface.is_null() {
        return;
    }
    let st = unsafe { &mut *(data as *mut CaptureState) };
    let iface_str = unsafe { CStr::from_ptr(iface) }.to_string_lossy();
    match iface_str.as_ref() {
        "wl_output" => {
            let bind_ver = ver.min(4);
            let proxy = unsafe {
                wl_proxy_marshal_constructor_versioned(
                    reg,
                    0, // wl_registry::bind
                    &wl_output_interface,
                    bind_ver,
                    name,
                    wl_output_interface.name,
                    bind_ver,
                    ptr::null::<c_void>(),
                )
            };
            if !proxy.is_null() {
                let raw = Box::into_raw(Box::new(OutputEntry {
                    proxy,
                    name: String::new(),
                    mode: None,
                    sideways: false,
                }));
                unsafe {
                    wl_proxy_add_listener(proxy, OUT_LISTENER.0.as_ptr(), raw as *mut c_void);
                }
                st.outputs.push(raw);
            }
        }
        "zkde_screencast_unstable_v1" if st.sc_mgr.is_null() => {
            let bind_ver = ver.min(6);
            let sc_iface_ptr = st.sc_iface.as_ref() as *const WlInterface;
            let proxy = unsafe {
                wl_proxy_marshal_constructor_versioned(
                    reg,
                    0,
                    sc_iface_ptr,
                    bind_ver,
                    name,
                    (*sc_iface_ptr).name,
                    bind_ver,
                    ptr::null::<c_void>(),
                )
            };
            st.sc_mgr = proxy;
            st.sc_version = bind_ver;
        }
        "kde_output_order_v1" if st.order_mgr.is_null() => {
            let proxy = unsafe {
                wl_proxy_marshal_constructor_versioned(
                    reg,
                    0,
                    &KDE_OUTPUT_ORDER_INTERFACE,
                    1,
                    name,
                    KDE_OUTPUT_ORDER_INTERFACE.name,
                    1u32,
                    ptr::null::<c_void>(),
                )
            };
            if !proxy.is_null() {
                // SAFETY: `ordered_names` lives in the boxed state, which outlives this proxy (`cleanup_wayland`
                // destroys it first), and is only touched between dispatches otherwise. The pointer comes from `data`,
                // the state's own raw pointer, not from this callback's short-lived `&mut`.
                // `st` is not used again, so nothing invalidates that pointer.
                unsafe {
                    let state = data as *mut CaptureState;
                    let names = &raw mut (*state).ordered_names;
                    wl_proxy_add_listener(proxy, ORDER_LISTENER.0.as_ptr(), names as *mut c_void);
                    (*state).order_mgr = proxy;
                }
            }
        }
        _ => {}
    }
}

unsafe extern "C" fn reg_remove(_data: *mut c_void, _reg: *mut WlProxy, _name: u32) {}
static REG_LISTENER: SyncFnTable<2> =
    SyncFnTable([reg_global as *const c_void, reg_remove as *const c_void]);

/// What a KWin capture shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureTarget {
    /// The monitor called `name`, else KWin's main one. `except` is never picked: a virtual output of ours that is
    /// about to go, while it is still the main one.
    Monitor { name: Option<String>, except: Option<String> },
    /// A new virtual output of this size in pixels, which KWin keeps exactly as long as the capture is open. KWin
    /// gives it a name of its own, derived from `name`.
    Virtual { name: String, width: u32, height: u32 },
    /// A single compositor window identified by KWin's UUID (e.g. `{8812e412-...}`).
    Window { uuid: String, title: String },
}

/// Holds an active zero-popup KWin Wayland PipeWire screencast stream open in the background.
pub struct KwinCapture {
    pub node_id: u32,
    /// The captured output, as KWin names it (for a virtual output: the name it gave it).
    pub output_name: String,
    /// Size of the captured picture in pixels.
    pub size: Option<(u32, u32)>,
    /// The capture made its own virtual output, which goes away with it.
    pub virtual_output: bool,
    stop_flag: Arc<AtomicBool>,
    closed_flag: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl KwinCapture {
    pub(crate) fn close_token(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.closed_flag)
    }

    /// Returns true if KWin closed this screencast stream (e.g. monitor sleep/DPMS/replug)
    /// so the host can seamlessly reopen a fresh PipeWire node.
    pub fn is_closed(&self) -> bool {
        self.closed_flag.load(Ordering::Relaxed)
    }
}

impl Drop for KwinCapture {
    fn drop(&mut self) {
        self.closed_flag.store(true, Ordering::Release);
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// An output's name, and its pixel size and refresh in mHz if known.
type NamedOutput = (String, Option<(u32, u32, u32)>);

/// An output's current mode as the picture shows it: width and height swapped for a quarter turn.
fn oriented_mode(out: &OutputEntry) -> Option<(u32, u32, u32)> {
    out.mode.map(|(w, h, mhz)| if out.sideways { (h, w, mhz) } else { (w, h, mhz) })
}

/// A waking physical connector may be announced before the virtual output.
fn pick_new_output(names: &[&str], asked: &str) -> Option<usize> {
    names.iter().position(|&name| {
        !asked.is_empty() && (name == asked || name.strip_prefix("Virtual-") == Some(asked))
    }).or_else(|| {
        names.iter().position(|name| {
            name.split_once('-').is_some_and(|(kind, id)| {
                kind.eq_ignore_ascii_case("virtual") && !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())
            })
        })
    })
}

/// Waits until the startup deadline for the new virtual output and its name. Entries past
/// `known` in `outputs` are the ones bound since the request. Round trips dispatch the registry, so each new global
/// is bound, and then its name event.
///
/// # Safety
/// `state` is live and is the listener data of `dpy`'s proxies; the caller holds no reference to it across this call.
unsafe fn wait_for_new_output(
    dpy: *mut WlDisplay,
    state: *mut CaptureState,
    known: usize,
    asked: &str,
    deadline: Instant,
) -> Option<NamedOutput> {
    loop {
        // SAFETY: the references made here end with this block, before the next dispatch.
        let found = unsafe {
            let fresh: Vec<&OutputEntry> = (*state).outputs.iter().skip(known).map(|&p| &*p).collect();
            let names: Vec<&str> = fresh.iter().map(|o| o.name.as_str()).collect();
            pick_new_output(&names, asked).and_then(|i| fresh.get(i)).map(|o| (o.name.clone(), oriented_mode(o)))
        };
        // SAFETY: as above; a plain read of two fields.
        let gone = unsafe { (*state).closed || (*state).error.is_some() };
        if found.is_some() || gone || Instant::now() >= deadline {
            return found;
        }
        // SAFETY: `dpy` is connected; this thread is its only user, so the round trip's dispatch is the only one.
        if !unsafe { roundtrip(dpy, deadline) } {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Opens a direct KWin PipeWire screencast stream of the primary/main monitor (or `--monitor <NAME>`)
/// via `kde_output_order_v1` + `zkde_screencast_unstable_v1` — with **ZERO confirmation dialogs**!
pub fn open_kwin_primary_screencast(preferred_monitor: Option<&str>) -> Result<KwinCapture> {
    open_kwin_screencast(&CaptureTarget::Monitor { name: preferred_monitor.map(str::to_owned), except: None })
}

/// Opens a KWin screencast of `target` without any dialog: a monitor (`stream_output`) or a new virtual output of
/// its own (`stream_virtual_output`, protocol version 2 and later).
pub fn open_kwin_screencast(target: &CaptureTarget) -> Result<KwinCapture> {
    let target = target.clone();
    let virtual_output = matches!(target, CaptureTarget::Virtual { .. });
    let (tx, rx) = std::sync::mpsc::sync_channel::<Result<(u32, NamedOutput)>>(1);
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop_flag);
    let closed_flag = Arc::new(AtomicBool::new(false));
    let closed_bg = Arc::clone(&closed_flag);

    let handle = std::thread::Builder::new()
        .name("ds-kwin-wl".into())
        .spawn(move || {
            let dpy = unsafe { wl_display_connect(ptr::null()) };
            if dpy.is_null() {
                let _ = tx.send(Err(anyhow::anyhow!(
                    "wl_display_connect failed (is Wayland running?)"
                )));
                return;
            }

            let sc_types = Box::new(SyncTypes([
                &ZKDE_SCREENCAST_STREAM_INTERFACE as *const WlInterface,
                unsafe { &wl_output_interface as *const WlInterface },
                ptr::null(),
            ]));
            // stream_window(new_id stream, string uuid, uint pointer)
            let sc_window_types = Box::new(SyncTypes([
                &ZKDE_SCREENCAST_STREAM_INTERFACE as *const WlInterface,
                ptr::null(),
                ptr::null(),
            ]));
            // stream_virtual_output(new_id stream, string name, int width, int height, fixed scale, uint pointer)
            let sc_virtual_types = Box::new(SyncTypes([
                &ZKDE_SCREENCAST_STREAM_INTERFACE as *const WlInterface,
                ptr::null(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
            ]));
            let sc_msgs = Box::new([
                WlMessage {
                    name: c"stream_output".as_ptr(),
                    signature: c"nou".as_ptr(),
                    types: sc_types.0.as_ptr(),
                },
                WlMessage {
                    name: c"stream_window".as_ptr(),
                    signature: c"nsu".as_ptr(),
                    types: sc_window_types.0.as_ptr(),
                },
                WlMessage {
                    name: c"destroy".as_ptr(),
                    signature: c"".as_ptr(),
                    types: ptr::null(),
                },
                WlMessage {
                    name: c"stream_virtual_output".as_ptr(),
                    signature: c"2nsiifu".as_ptr(),
                    types: sc_virtual_types.0.as_ptr(),
                },
            ]);
            let sc_iface = Box::new(WlInterface {
                name: c"zkde_screencast_unstable_v1".as_ptr(),
                version: 6,
                method_count: 4,
                methods: sc_msgs.as_ptr(),
                event_count: 0,
                events: ptr::null(),
            });

            // Listener data for every proxy below. Only ever reached through this raw pointer, never a long-lived
            // `&`/`&mut`, so the `&mut` that each libwayland callback makes is the only reference while it runs.
            // Freed by `cleanup_wayland`, after the proxies are destroyed.
            let state: *mut CaptureState = Box::into_raw(Box::new(CaptureState {
                outputs: Vec::new(),
                ordered_names: Vec::new(),
                sc_mgr: ptr::null_mut(),
                sc_version: 0,
                sc_iface,
                _sc_msgs: sc_msgs,
                _sc_types: sc_types,
                _sc_window_types: sc_window_types,
                _sc_virtual_types: sc_virtual_types,
                order_mgr: ptr::null_mut(),
                node_id: None,
                error: None,
                closed: false,
            }));
            let state_ptr = state as *mut c_void;

            // wl_display::get_registry (opcode 1)
            let reg = unsafe {
                wl_proxy_marshal_constructor(
                    dpy as *mut WlProxy,
                    1,
                    &wl_registry_interface,
                    ptr::null::<c_void>(),
                )
            };
            if reg.is_null() {
                // SAFETY: no proxy was given `state`; it is freed once, here.
                unsafe {
                    wl_display_disconnect(dpy);
                    drop(Box::from_raw(state));
                }
                let _ = tx.send(Err(anyhow::anyhow!("wl_display_get_registry failed")));
                return;
            }

            let deadline = Instant::now() + Duration::from_secs(3);
            let roundtrip_ok = unsafe {
                wl_proxy_add_listener(reg, REG_LISTENER.0.as_ptr(), state_ptr);
                roundtrip(dpy, deadline) && roundtrip(dpy, deadline)
            };
            if !roundtrip_ok {
                let err = unsafe { wl_display_get_error(dpy) };
                unsafe { cleanup_wayland(state, reg, ptr::null_mut(), dpy) };
                let _ = tx.send(Err(anyhow::anyhow!(
                    "Wayland registry sync failed or timed out (error {err})"
                )));
                return;
            }

            // SAFETY (all reads of `(*state)` on this thread): `state` is live until `cleanup_wayland`, and no
            // reference to it outlives the statement that makes it, so none spans a libwayland dispatch.
            if unsafe { (*state).sc_mgr.is_null() } {
                unsafe { cleanup_wayland(state, reg, ptr::null_mut(), dpy) };
                let _ = tx.send(Err(anyhow::anyhow!(
                    "zkde_screencast_unstable_v1 not exposed by Wayland compositor"
                )));
                return;
            }

            // The stream, and for a monitor its name and mode. A virtual output's name is only known once KWin has
            // announced the output: `outputs_before` marks where its entry will be.
            let mut outputs_before = 0;
            let requested: Result<(*mut WlProxy, Option<NamedOutput>)> = match &target {
                CaptureTarget::Monitor { name, except } => {
                    // The preferred monitor if it is there, else KWin's primary/main monitor (first in
                    // `kde_output_order_v1`), else any but `except`.
                    let allowed = |n: &str| except.as_deref() != Some(n);
                    let main_name = unsafe { (*state).ordered_names.iter().find(|n| allowed(n)).cloned() };

                    // The borrows end with this block, before the next dispatch.
                    let chosen = unsafe {
                        let outputs: Vec<&OutputEntry> = (*state).outputs.iter().map(|&p| &*p).collect();
                        let named = |want: Option<&str>| want.and_then(|w| outputs.iter().find(|o| o.name == w));
                        named(name.as_deref())
                            .or_else(|| named(main_name.as_deref()))
                            .or_else(|| outputs.iter().find(|o| allowed(&o.name)))
                            .map(|out| (out.name.clone(), out.proxy, oriented_mode(out)))
                    };
                    match chosen {
                        None => Err(anyhow::anyhow!("No Wayland outputs found")),
                        Some((chosen_name, chosen_proxy, chosen_mode)) => {
                            // Request stream_output(new_id, wl_output, pointer=2 [embedded cursor])
                            let stream = unsafe {
                                wl_proxy_marshal_constructor(
                                    (*state).sc_mgr,
                                    0,
                                    &ZKDE_SCREENCAST_STREAM_INTERFACE,
                                    ptr::null::<c_void>(),
                                    chosen_proxy,
                                    2u32 as c_uint,
                                )
                            };
                            if stream.is_null() {
                                Err(anyhow::anyhow!("zkde_screencast stream_output returned null"))
                            } else {
                                Ok((stream, Some((chosen_name, chosen_mode))))
                            }
                        }
                    }
                }
                CaptureTarget::Virtual { name, width, height } => {
                    let version = unsafe { (*state).sc_version };
                    let size = i32::try_from(*width).ok().zip(i32::try_from(*height).ok());
                    match (CString::new(name.as_str()), size) {
                        _ if version < 2 => Err(anyhow::anyhow!(
                            "KWin's screencast protocol is version {version}; virtual outputs need version 2"
                        )),
                        (Err(_), _) => Err(anyhow::anyhow!("virtual output name {name:?} contains a NUL byte")),
                        (_, None) => Err(anyhow::anyhow!("virtual output size {width}x{height} is out of range")),
                        (Ok(cname), Some((w, h))) => {
                            outputs_before = unsafe { (*state).outputs.len() };
                            // Scale is a wl_fixed_t (24.8 fixed point): 256 is 1.0. Pointer 2 embeds the cursor in
                            // the picture, as for a monitor.
                            // SAFETY: `sc_mgr` is a live proxy bound at version 2 or later, whose interface lists
                            // opcode 3 with signature `2nsiifu`; the variadic arguments follow it (new_id
                            // placeholder, C string alive until the call returns, two ints, fixed, uint).
                            let stream = unsafe {
                                wl_proxy_marshal_constructor(
                                    (*state).sc_mgr,
                                    3,
                                    &ZKDE_SCREENCAST_STREAM_INTERFACE,
                                    ptr::null::<c_void>(),
                                    cname.as_ptr(),
                                    w as c_int,
                                    h as c_int,
                                    256 as c_int,
                                    2u32 as c_uint,
                                )
                            };
                            if stream.is_null() {
                                Err(anyhow::anyhow!("zkde_screencast stream_virtual_output returned null"))
                            } else {
                                Ok((stream, None))
                            }
                        }
                    }
                }
                CaptureTarget::Window { uuid, title } => match CString::new(uuid.as_str()) {
                    Err(_) => Err(anyhow::anyhow!("window UUID {uuid:?} contains a NUL byte")),
                    Ok(cuuid) => {
                        // SAFETY: `sc_mgr` is a live proxy whose interface lists opcode 1 (`stream_window`) with
                        // signature `nsu`; arguments are new_id placeholder, live C string, and cursor mode (2 =
                        // embedded cursor).
                        let stream = unsafe {
                            wl_proxy_marshal_constructor(
                                (*state).sc_mgr,
                                1,
                                &ZKDE_SCREENCAST_STREAM_INTERFACE,
                                ptr::null::<c_void>(),
                                cuuid.as_ptr(),
                                2u32 as c_uint,
                            )
                        };
                        if stream.is_null() {
                            Err(anyhow::anyhow!("zkde_screencast stream_window returned null"))
                        } else {
                            Ok((stream, Some((title.clone(), None))))
                        }
                    }
                },
            };
            let (stream, monitor) = match requested {
                Ok(requested) => requested,
                Err(e) => {
                    unsafe { cleanup_wayland(state, reg, ptr::null_mut(), dpy) };
                    let _ = tx.send(Err(e));
                    return;
                }
            };
            unsafe {
                wl_proxy_add_listener(stream, STREAM_LISTENER.0.as_ptr(), state_ptr);
                wl_display_flush(dpy);
            }

            // Wait up to 2s via poll() for KWin's async PipeWire node creation (returns in ~2-15ms normally!)
            let fd = unsafe { wl_display_get_fd(dpy) };
            let node_deadline = deadline.min(Instant::now() + Duration::from_secs(2));
            let settled = |st: *mut CaptureState| unsafe {
                (*st).node_id.is_some() || (*st).error.is_some() || (*st).closed
            };
            while Instant::now() < node_deadline {
                if settled(state) {
                    break;
                }
                unsafe {
                    let mut prep_err = false;
                    while wl_display_prepare_read(dpy) != 0 {
                        if wl_display_dispatch_pending(dpy) < 0 {
                            let err = wl_display_get_error(dpy);
                            (*state).error = Some(format!("Wayland dispatch error {err}"));
                            (*state).closed = true;
                            prep_err = true;
                            break;
                        }
                    }
                    if prep_err {
                        break;
                    }
                    if settled(state) {
                        wl_display_cancel_read(dpy);
                        break;
                    }
                    if wl_display_flush(dpy) < 0
                        && std::io::Error::last_os_error().raw_os_error() != Some(libc::EAGAIN)
                    {
                        wl_display_cancel_read(dpy);
                        let err = wl_display_get_error(dpy);
                        (*state).error = Some(format!("Wayland flush error {err}"));
                        (*state).closed = true;
                        break;
                    }
                    let mut pfd = libc::pollfd {
                        fd,
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    let pr = libc::poll(&mut pfd, 1, 25);
                    if pr > 0 {
                        if wl_display_read_events(dpy) < 0 || wl_display_dispatch_pending(dpy) < 0 {
                            let err = wl_display_get_error(dpy);
                            (*state).error = Some(format!("Wayland protocol error {err}"));
                            (*state).closed = true;
                            break;
                        }
                    } else {
                        wl_display_cancel_read(dpy);
                    }
                }
            }

            let Some(node_id) = (unsafe { (*state).node_id }) else {
                let msg = unsafe { (*state).error.clone() }
                    .unwrap_or_else(|| "KWin did not emit screencast PipeWire node_id".to_string());
                unsafe { cleanup_wayland(state, reg, stream, dpy) };
                let _ = tx.send(Err(anyhow::anyhow!("{msg}")));
                return;
            };

            // A monitor is known already; a virtual output once KWin has announced it. Its size is the one asked
            // for until its mode arrives.
            let output = match (monitor, &target) {
                (Some(known), _) => Some(known),
                (None, CaptureTarget::Virtual { name, width, height }) => {
                    // SAFETY: `state` is live and no reference to it is held here.
                    unsafe { wait_for_new_output(dpy, state, outputs_before, name, deadline) }
                        .map(|(output, mode)| (output, mode.or(Some((*width, *height, 0)))))
                }
                (None, CaptureTarget::Monitor { .. } | CaptureTarget::Window { .. }) => None,
            };
            let Some((output_name, mode)) = output else {
                // Closing the stream takes the virtual output away again.
                unsafe { cleanup_wayland(state, reg, stream, dpy) };
                let _ = tx.send(Err(anyhow::anyhow!("KWin announced no new output for the virtual display")));
                return;
            };
            let _ = tx.send(Ok((node_id, (output_name, mode))));

            // Keep the Wayland connection alive so KWin keeps the PipeWire node active!
            while !stop_bg.load(Ordering::Relaxed) && !unsafe { (*state).closed } {
                unsafe {
                    let mut prep_err = false;
                    while wl_display_prepare_read(dpy) != 0 {
                        if wl_display_dispatch_pending(dpy) < 0 {
                            (*state).closed = true;
                            prep_err = true;
                            break;
                        }
                    }
                    if prep_err {
                        break;
                    }
                    if (*state).closed {
                        wl_display_cancel_read(dpy);
                        break;
                    }
                    if wl_display_flush(dpy) < 0
                        && std::io::Error::last_os_error().raw_os_error() != Some(libc::EAGAIN)
                    {
                        wl_display_cancel_read(dpy);
                        (*state).closed = true;
                        break;
                    }
                    let mut pfd = libc::pollfd {
                        fd,
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    let pr = libc::poll(&mut pfd, 1, 100);
                    if pr > 0 {
                        if wl_display_read_events(dpy) < 0 || wl_display_dispatch_pending(dpy) < 0 {
                            (*state).closed = true;
                            break;
                        }
                    } else {
                        wl_display_cancel_read(dpy);
                    }
                }
            }
            closed_bg.store(true, Ordering::Relaxed);

            unsafe { cleanup_wayland(state, reg, stream, dpy) };
        })?;

    match rx.recv() {
        Ok(Ok((node_id, (output_name, mode)))) => {
            log::info!(
                "Zero-popup KWin ScreenCast active on {} '{output_name}' (PipeWire node_id={node_id}, {})",
                if virtual_output { "virtual output" } else { "monitor" },
                mode.map_or("unknown mode".into(), |(w, h, mhz)| match mhz {
                    0 => format!("{w}x{h}"),
                    _ => format!("{w}x{h}@{:.0}Hz", mhz as f32 / 1000.0),
                })
            );
            Ok(KwinCapture {
                node_id,
                output_name,
                size: mode.map(|(w, h, _)| (w, h)),
                virtual_output,
                stop_flag,
                closed_flag,
                handle: Some(handle),
            })
        }
        Ok(Err(e)) => {
            stop_flag.store(true, Ordering::Relaxed);
            let _ = handle.join();
            Err(e)
        }
        Err(_) => {
            stop_flag.store(true, Ordering::Relaxed);
            let _ = handle.join();
            bail!("KWin Wayland thread exited unexpectedly")
        }
    }
}

// Where each monitor lies on the desktop, from `zxdg_output_manager_v1`: wl_output reports a position, but its size
// only in pixels, which is not the size on the desktop under fractional scaling.
static XDG_OUTPUT_REQUESTS: [WlMessage; 1] = [WlMessage {
    name: c"destroy".as_ptr(),
    signature: c"".as_ptr(),
    types: ptr::null(),
}];
static XDG_OUTPUT_EVENTS: [WlMessage; 5] = [
    WlMessage {
        name: c"logical_position".as_ptr(),
        signature: c"ii".as_ptr(),
        types: ptr::null(),
    },
    WlMessage {
        name: c"logical_size".as_ptr(),
        signature: c"ii".as_ptr(),
        types: ptr::null(),
    },
    WlMessage {
        name: c"done".as_ptr(),
        signature: c"".as_ptr(),
        types: ptr::null(),
    },
    WlMessage {
        name: c"name".as_ptr(),
        signature: c"2s".as_ptr(),
        types: ptr::null(),
    },
    WlMessage {
        name: c"description".as_ptr(),
        signature: c"2s".as_ptr(),
        types: ptr::null(),
    },
];
static ZXDG_OUTPUT_INTERFACE: WlInterface = WlInterface {
    name: c"zxdg_output_v1".as_ptr(),
    version: 3,
    method_count: 1,
    methods: XDG_OUTPUT_REQUESTS.as_ptr(),
    event_count: 5,
    events: XDG_OUTPUT_EVENTS.as_ptr(),
};

#[derive(Default)]
struct XdgRect {
    pos: Option<(i32, i32)>,
    size: Option<(i32, i32)>,
}

unsafe extern "C" fn xdg_position(data: *mut c_void, _o: *mut WlProxy, x: i32, y: i32) {
    if !data.is_null() {
        unsafe { &mut *(data as *mut XdgRect) }.pos = Some((x, y));
    }
}
unsafe extern "C" fn xdg_size(data: *mut c_void, _o: *mut WlProxy, w: i32, h: i32) {
    if !data.is_null() {
        unsafe { &mut *(data as *mut XdgRect) }.size = Some((w, h));
    }
}
unsafe extern "C" fn xdg_done(_d: *mut c_void, _o: *mut WlProxy) {}
unsafe extern "C" fn xdg_text(_d: *mut c_void, _o: *mut WlProxy, _s: *const c_char) {}

static XDG_LISTENER: SyncFnTable<5> = SyncFnTable([
    xdg_position as *const c_void,
    xdg_size as *const c_void,
    xdg_done as *const c_void,
    xdg_text as *const c_void,
    xdg_text as *const c_void,
]);

struct LayoutState {
    outputs: Vec<*mut OutputEntry>,
    xdg_mgr: *mut WlProxy,
    xdg_mgr_iface: *const WlInterface,
}

unsafe extern "C" fn layout_global(data: *mut c_void, reg: *mut WlProxy, name: u32, iface: *const c_char, ver: u32) {
    if data.is_null() || iface.is_null() {
        return;
    }
    let st = unsafe { &mut *(data as *mut LayoutState) };
    match unsafe { CStr::from_ptr(iface) }.to_bytes() {
        b"wl_output" => {
            let bind_ver = ver.min(4);
            let proxy = unsafe {
                wl_proxy_marshal_constructor_versioned(
                    reg,
                    0,
                    &wl_output_interface,
                    bind_ver,
                    name,
                    wl_output_interface.name,
                    bind_ver,
                    ptr::null::<c_void>(),
                )
            };
            if !proxy.is_null() {
                let raw =
                    Box::into_raw(Box::new(OutputEntry { proxy, name: String::new(), mode: None, sideways: false }));
                unsafe { wl_proxy_add_listener(proxy, OUT_LISTENER.0.as_ptr(), raw as *mut c_void) };
                st.outputs.push(raw);
            }
        }
        b"zxdg_output_manager_v1" if st.xdg_mgr.is_null() => {
            let bind_ver = ver.min(3);
            st.xdg_mgr = unsafe {
                wl_proxy_marshal_constructor_versioned(
                    reg,
                    0,
                    st.xdg_mgr_iface,
                    bind_ver,
                    name,
                    (*st.xdg_mgr_iface).name,
                    bind_ver,
                    ptr::null::<c_void>(),
                )
            };
        }
        _ => {}
    }
}

static LAYOUT_REG_LISTENER: SyncFnTable<2> =
    SyncFnTable([layout_global as *const c_void, reg_remove as *const c_void]);

/// The box around all monitors, each given as x, y, width, height.
fn bounding_box(rects: &[[i32; 4]]) -> Option<[i32; 4]> {
    let left = rects.iter().map(|r| r[0]).min()?;
    let top = rects.iter().map(|r| r[1]).min()?;
    let right = rects.iter().map(|r| r[0] + r[2]).max()?;
    let bottom = rects.iter().map(|r| r[1] + r[3]).max()?;
    Some([left, top, right - left, bottom - top])
}

/// All outputs and their logical rects `(name, [x, y, w, h])` from `zxdg_output_manager_v1`.
fn query_xdg_outputs() -> Option<Vec<(String, [i32; 4])>> {
    let deadline = Instant::now() + Duration::from_secs(2);
    let dpy = unsafe { wl_display_connect(ptr::null()) };
    if dpy.is_null() {
        return None;
    }
    let mgr_types = Box::new(SyncTypes([
        &ZXDG_OUTPUT_INTERFACE as *const WlInterface,
        unsafe { &wl_output_interface as *const WlInterface },
        ptr::null(),
    ]));
    let mgr_msgs = Box::new([
        WlMessage { name: c"destroy".as_ptr(), signature: c"".as_ptr(), types: ptr::null() },
        WlMessage { name: c"get_xdg_output".as_ptr(), signature: c"no".as_ptr(), types: mgr_types.0.as_ptr() },
    ]);
    let mgr_iface = Box::new(WlInterface {
        name: c"zxdg_output_manager_v1".as_ptr(),
        version: 3,
        method_count: 2,
        methods: mgr_msgs.as_ptr(),
        event_count: 0,
        events: ptr::null(),
    });
    // Listener data for the registry, and each `XdgRect` for its xdg_output: only ever reached through these raw
    // pointers outside the callbacks, so the `&mut` a libwayland callback makes is the only reference while it
    // runs. Each is freed after the proxies that carry it are destroyed.
    let state: *mut LayoutState = Box::into_raw(Box::new(LayoutState {
        outputs: Vec::new(),
        xdg_mgr: ptr::null_mut(),
        xdg_mgr_iface: mgr_iface.as_ref(),
    }));
    let mut rects: Vec<*mut XdgRect> = Vec::new();
    let mut xdg_outputs = Vec::new();
    let mut found = None;
    // SAFETY: `state` and every `rects` entry stay allocated until the end of this block, after the proxies that
    // name them as listener data are destroyed and the display is disconnected. References made through them
    // (`(*state).outputs`, the names in `placed`) end before the next dispatch.
    unsafe {
        let reg = wl_proxy_marshal_constructor(dpy as *mut WlProxy, 1, &wl_registry_interface, ptr::null::<c_void>());
        if !reg.is_null() {
            wl_proxy_add_listener(reg, LAYOUT_REG_LISTENER.0.as_ptr(), state as *mut c_void);
            // The first round trip binds the globals, the second brings the monitors' names.
            if roundtrip(dpy, deadline) && roundtrip(dpy, deadline) && !(*state).xdg_mgr.is_null() {
                let outputs = (*state).outputs.clone();
                for &out in &outputs {
                    let rect = Box::into_raw(Box::<XdgRect>::default());
                    rects.push(rect);
                    let xdg = wl_proxy_marshal_constructor(
                        (*state).xdg_mgr,
                        1,
                        &ZXDG_OUTPUT_INTERFACE,
                        ptr::null::<c_void>(),
                        (*out).proxy,
                    );
                    if !xdg.is_null() {
                        wl_proxy_add_listener(xdg, XDG_LISTENER.0.as_ptr(), rect as *mut c_void);
                        xdg_outputs.push(xdg);
                    }
                }
                if roundtrip(dpy, deadline) {
                    let placed: Vec<(String, [i32; 4])> = outputs
                        .iter()
                        .zip(&rects)
                        .filter_map(|(&out, &r)| {
                            let ((x, y), (w, h)) = ((*r).pos?, (*r).size?);
                            Some(((*out).name.clone(), [x, y, w, h]))
                        })
                        .collect();
                    if !placed.is_empty() {
                        found = Some(placed);
                    }
                }
            }
            for xdg in xdg_outputs {
                wl_proxy_marshal(xdg, 0); // destroy
                wl_proxy_destroy(xdg);
            }
            // Their xdg_outputs are destroyed: no event can be written into a rect any more.
            for rect in rects {
                drop(Box::from_raw(rect));
            }
            if !(*state).xdg_mgr.is_null() {
                wl_proxy_marshal((*state).xdg_mgr, 0); // destroy
                wl_proxy_destroy((*state).xdg_mgr);
            }
            for raw in (*state).outputs.drain(..) {
                wl_proxy_destroy(Box::from_raw(raw).proxy);
            }
            wl_proxy_destroy(reg);
        }
        wl_display_flush(dpy);
        wl_display_disconnect(dpy);
        drop(Box::from_raw(state));
    }
    // `state` pointed into these; they go last.
    drop((mgr_iface, mgr_msgs, mgr_types));
    found
}

/// Where the monitor called `output_name` lies on the desktop, and the box around all monitors: x, y, width and
/// height in the compositor's logical pixels. `None` without a compositor that says so.
pub fn desktop_layout(output_name: &str) -> Option<([i32; 4], [i32; 4])> {
    let placed = query_xdg_outputs()?;
    let all: Vec<[i32; 4]> = placed.iter().map(|(_, r)| *r).collect();
    let bounds = bounding_box(&all)?;
    placed
        .iter()
        .find(|(name, _)| name == output_name)
        .map(|(_, monitor)| (*monitor, bounds))
}

/// The bounding box around all outputs on the desktop (`[x, y, width, height]` in logical pixels).
pub fn desktop_bounds() -> Option<[i32; 4]> {
    let placed = query_xdg_outputs()?;
    let all: Vec<[i32; 4]> = placed.iter().map(|(_, r)| *r).collect();
    bounding_box(&all)
}

/// The outputs KWin has now, by name, and its output order (main output first). A monitor in standby is still listed;
/// one switched off at its power button usually is not.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OutputList {
    pub names: Vec<String>,
    pub order: Vec<String>,
}

struct ListState {
    outputs: Vec<*mut OutputEntry>,
    order: Vec<String>,
    order_mgr: *mut WlProxy,
}

unsafe extern "C" fn list_global(data: *mut c_void, reg: *mut WlProxy, name: u32, iface: *const c_char, ver: u32) {
    if data.is_null() || iface.is_null() {
        return;
    }
    let st = unsafe { &mut *(data as *mut ListState) };
    match unsafe { CStr::from_ptr(iface) }.to_bytes() {
        b"wl_output" => {
            let bind_ver = ver.min(4);
            // SAFETY: `reg` is the live registry this global came from; the arguments follow wl_registry::bind.
            let proxy = unsafe {
                wl_proxy_marshal_constructor_versioned(
                    reg,
                    0,
                    &wl_output_interface,
                    bind_ver,
                    name,
                    wl_output_interface.name,
                    bind_ver,
                    ptr::null::<c_void>(),
                )
            };
            if !proxy.is_null() {
                let raw =
                    Box::into_raw(Box::new(OutputEntry { proxy, name: String::new(), mode: None, sideways: false }));
                // SAFETY: the entry is freed only after this proxy is destroyed (`list_outputs`).
                unsafe { wl_proxy_add_listener(proxy, OUT_LISTENER.0.as_ptr(), raw as *mut c_void) };
                st.outputs.push(raw);
            }
        }
        b"kde_output_order_v1" if st.order_mgr.is_null() => {
            // SAFETY: as for wl_output; `order` lives in the boxed state, which outlives the proxy. Its pointer comes
            // from `data`, the state's own raw pointer.
            unsafe {
                let proxy = wl_proxy_marshal_constructor_versioned(
                    reg,
                    0,
                    &KDE_OUTPUT_ORDER_INTERFACE,
                    1,
                    name,
                    KDE_OUTPUT_ORDER_INTERFACE.name,
                    1u32,
                    ptr::null::<c_void>(),
                );
                // `st` is not used again, so nothing invalidates that pointer.
                if !proxy.is_null() {
                    let state = data as *mut ListState;
                    let order = &raw mut (*state).order;
                    wl_proxy_add_listener(proxy, ORDER_LISTENER.0.as_ptr(), order as *mut c_void);
                    (*state).order_mgr = proxy;
                }
            }
        }
        _ => {}
    }
}

static LIST_REG_LISTENER: SyncFnTable<2> = SyncFnTable([list_global as *const c_void, reg_remove as *const c_void]);

/// Asks KWin which outputs it has: a connection of its own and two round trips, a few milliseconds. `None` without a
/// compositor that answers.
pub fn list_outputs() -> Option<OutputList> {
    // SAFETY: a null name connects to $WAYLAND_DISPLAY; the result is checked before use.
    let deadline = Instant::now() + Duration::from_secs(2);
    let dpy = unsafe { wl_display_connect(ptr::null()) };
    if dpy.is_null() {
        return None;
    }
    // Listener data for the registry and the output order: only reached through this raw pointer outside the
    // callbacks, so the `&mut` a libwayland callback makes is the only reference while it runs.
    let state: *mut ListState =
        Box::into_raw(Box::new(ListState { outputs: Vec::new(), order: Vec::new(), order_mgr: ptr::null_mut() }));
    let mut found = None;
    // SAFETY: `state` stays allocated until the end of this block, after every proxy that names it (or a field of it,
    // or an entry it owns) as listener data is destroyed. References through it end before the next dispatch.
    unsafe {
        let reg = wl_proxy_marshal_constructor(dpy as *mut WlProxy, 1, &wl_registry_interface, ptr::null::<c_void>());
        if !reg.is_null() {
            wl_proxy_add_listener(reg, LIST_REG_LISTENER.0.as_ptr(), state as *mut c_void);
            // The first round trip binds the globals, the second brings the names and the order. An output whose name
            // has not come (yet) makes the whole list unknown: a shorter list would look like a monitor switched off.
            if roundtrip(dpy, deadline) && roundtrip(dpy, deadline) {
                let names: Vec<String> = (*state).outputs.iter().map(|&o| (*o).name.clone()).collect();
                if names.iter().all(|n| !n.is_empty()) {
                    found = Some(OutputList { names, order: (*state).order.clone() });
                }
            }
            if !(*state).order_mgr.is_null() {
                wl_proxy_marshal((*state).order_mgr, 0); // destroy
                wl_proxy_destroy((*state).order_mgr);
            }
            for raw in (*state).outputs.drain(..) {
                wl_proxy_destroy(Box::from_raw(raw).proxy);
            }
            wl_proxy_destroy(reg);
        }
        wl_display_flush(dpy);
        wl_display_disconnect(dpy);
        drop(Box::from_raw(state));
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropping_virtual_capture_cancels_queued_primary_switch() {
        let capture = KwinCapture {
            node_id: 1,
            output_name: "Virtual-StreamDeck".into(),
            size: None,
            virtual_output: true,
            stop_flag: Arc::new(AtomicBool::new(false)),
            closed_flag: Arc::new(AtomicBool::new(false)),
            handle: None,
        };
        let mut primary = crate::display::PrimaryState::default();
        let job = primary.begin(&capture).unwrap();
        drop(capture);
        job.run(|_| panic!("closed capture became primary")).unwrap();
    }

    #[test]
    fn wayland_sync_completes_on_callback_done() {
        use std::io::{Read, Write};
        use std::os::fd::IntoRawFd;
        use std::os::unix::net::UnixStream;
        let (client, mut server) = UnixStream::pair().unwrap();
        let responder = std::thread::spawn(move || {
            // wl_display.sync carries a new callback id. Reply with wl_callback.done(serial).
            let mut request = [0; 12];
            server.read_exact(&mut request).unwrap();
            let mut reply = [0; 12];
            reply[..4].copy_from_slice(&request[8..]);
            reply[4..8].copy_from_slice(&(12u32 << 16).to_ne_bytes());
            server.write_all(&reply).unwrap();
            server
        });
        unsafe {
            let dpy = wl_display_connect_to_fd(client.into_raw_fd());
            assert!(!dpy.is_null());
            let synced = roundtrip(dpy, Instant::now() + Duration::from_secs(1));
            wl_display_disconnect(dpy);
            responder.join().unwrap();
            assert!(synced);
        }
    }

    #[test]
    fn silent_wayland_socket_times_out_and_releases_prepared_read() {
        use std::os::fd::IntoRawFd;
        use std::os::unix::net::UnixStream;
        let (client, _silent_server) = UnixStream::pair().unwrap();
        unsafe {
            let dpy = wl_display_connect_to_fd(client.into_raw_fd());
            assert!(!dpy.is_null());
            let start = Instant::now();
            assert!(!roundtrip(dpy, start + Duration::from_millis(50)));
            assert!(start.elapsed() >= Duration::from_millis(40));
            assert!(start.elapsed() < Duration::from_secs(1));
            assert_eq!(wl_display_prepare_read(dpy), 0);
            wl_display_cancel_read(dpy);
            wl_display_disconnect(dpy);
        }
    }

    #[test]
    fn the_desktop_is_the_box_around_all_monitors() {
        let three = [[0, 0, 1920, 1080], [1920, 0, 1920, 1080], [3840, 0, 1920, 1080]];
        assert_eq!(bounding_box(&three), Some([0, 0, 5760, 1080]));
        let stacked = [[-1707, -960, 1707, 960], [0, 0, 2560, 1440]];
        assert_eq!(bounding_box(&stacked), Some([-1707, -960, 4267, 2400]));
        assert_eq!(bounding_box(&[]), None);
    }

    /// Asks the running compositor; prints what it says.
    #[test]
    #[ignore]
    fn this_desktop() {
        let name = std::env::var("STREAMDECK_MONITOR").unwrap_or_else(|_| "DP-2".into());
        println!("{name}: {:?}", desktop_layout(&name));
    }

    #[test]
    fn the_new_output_is_the_one_named_after_the_request() {
        assert_eq!(pick_new_output(&[], "StreamDeck"), None);
        assert_eq!(pick_new_output(&[""], "StreamDeck"), None, "its name has not arrived yet");
        assert_eq!(pick_new_output(&["Virtual-StreamDeck"], "StreamDeck"), Some(0));
        // A monitor plugged in at the same moment does not win over ours, wherever it comes.
        assert_eq!(pick_new_output(&["HDMI-A-1", "", "Virtual-StreamDeck"], "StreamDeck"), Some(2));
        assert_eq!(pick_new_output(&["HDMI-A-1", ""], "StreamDeck"), None);
        assert_eq!(pick_new_output(&["Virtual-StreamDeck", "DP-1"], "StreamDeck"), Some(0));
        assert_eq!(pick_new_output(&["DP-1", "Virtual-1"], "StreamDeck"), Some(1));
        assert_eq!(pick_new_output(&["Virtual-1", "DP-1"], "StreamDeck"), Some(0));
        assert_eq!(pick_new_output(&["", "Virtual-1"], "StreamDeck"), Some(1));
    }

    /// Asks the running compositor which outputs it has; prints them.
    #[test]
    #[ignore]
    fn these_outputs() {
        println!("{:?}", list_outputs());
    }

    /// Makes a virtual output on the running desktop for a moment: it appears as a new monitor, so run it only by
    /// hand, with nobody streaming.
    #[test]
    #[ignore = "adds a monitor to the live desktop"]
    fn virtual_output_comes_and_goes() {
        let target = CaptureTarget::Virtual { name: "StreamDeckTest".into(), width: 1280, height: 800 };
        let capture = open_kwin_screencast(&target).expect("KWin made no virtual output");
        let name = capture.output_name.clone();
        println!("virtual output {name:?}: PipeWire node {}, size {:?}", capture.node_id, capture.size);
        assert!(capture.node_id > 0);
        assert!(capture.virtual_output);
        assert!(!name.is_empty());
        assert_eq!(capture.size, Some((1280, 800)));
        let (monitor, _) = desktop_layout(&name).expect("the virtual output is not on the desktop");
        assert_eq!((monitor[2], monitor[3]), (1280, 800), "{monitor:?}");
        let listed = list_outputs().expect("no output list");
        println!("outputs {:?}, order {:?}", listed.names, listed.order);
        assert!(listed.names.contains(&name) && listed.order.contains(&name), "{listed:?}");
        drop(capture);
        // KWin removes it once the stream is closed; give it a moment to tell.
        let start = std::time::Instant::now();
        while desktop_layout(&name).is_some() || list_outputs().is_none_or(|l| l.names.contains(&name)) {
            assert!(start.elapsed() < std::time::Duration::from_secs(3), "{name} is still there after the close");
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
}
