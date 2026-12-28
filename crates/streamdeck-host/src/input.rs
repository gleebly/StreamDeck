use streamdeck_proto::packet::HeldInput;
use std::collections::HashSet;

/// Where the streamed monitor lies on the PC's desktop, in the compositor's logical pixels: x, y, width, height.
///
/// A virtual pointer with absolute axes spans the whole desktop, every monitor together (KWin maps it that way), so a
/// point in the Deck's picture has to be moved into the streamed monitor's part of it.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PointerArea {
    pub monitor: [i32; 4],
    /// The box around all monitors.
    pub desktop: [i32; 4],
    /// Active picture region inside the encoded stream frame: `[u0, v0, u_span, v_span]`.
    pub viewport: [f64; 4],
}

#[cfg(target_os = "linux")]
impl Default for PointerArea {
    /// The picture is the whole desktop: right for a single monitor, and all we can assume without a compositor to ask.
    fn default() -> Self {
        const FULL: [i32; 4] = [0, 0, 1 << 16, 1 << 16];
        Self::full_frame(FULL, FULL)
    }
}

#[cfg(target_os = "linux")]
impl PointerArea {
    /// Highest value of the virtual pointer's absolute axes; the lowest is 0. Fine enough that one step is a small
    /// fraction of a pixel on any desktop.
    pub const AXIS_MAX: i32 = (1 << 20) - 1;

    /// Picture fills the full encoded stream frame (standard monitor capture).
    pub fn full_frame(monitor: [i32; 4], desktop: [i32; 4]) -> Self {
        Self {
            monitor,
            desktop,
            viewport: [0.0, 0.0, 1.0, 1.0],
        }
    }

    /// Maps an isolated game window onto the desktop while accounting for `add-borders=true`
    /// letterboxing/pillarboxing when the window aspect ratio differs from `stream_size`.
    pub fn for_window(window: [i32; 4], desktop: [i32; 4], stream_size: (u16, u16)) -> Self {
        let win_w = f64::from(window[2].max(1));
        let win_h = f64::from(window[3].max(1));
        let stream_w = f64::from(stream_size.0.max(1));
        let stream_h = f64::from(stream_size.1.max(1));
        let scale = (stream_w / win_w).min(stream_h / win_h);
        let u_span = ((win_w * scale) / stream_w).clamp(1e-6, 1.0);
        let v_span = ((win_h * scale) / stream_h).clamp(1e-6, 1.0);
        Self {
            monitor: window,
            desktop,
            viewport: [(1.0 - u_span) * 0.5, (1.0 - v_span) * 0.5, u_span, v_span],
        }
    }

    /// Absolute axis values for a point in the picture (0 to 65535 across and down): a quarter into the monitor pixel
    /// under it. KWin rounds the position where the pointer is drawn and programs cut the fraction off when they ask
    /// what is under it; both agree from there.
    pub fn axes(&self, (x, y): (u16, u16)) -> (i32, i32) {
        let axis = |at: u16, i: usize| {
            let (mon_pos, mon_len) = (self.monitor[i], f64::from(self.monitor[i + 2].max(1)));
            let (desk_pos, desk_len) = (self.desktop[i], f64::from(self.desktop[i + 2].max(1)));
            let u0 = self.viewport[i];
            let span = self.viewport[i + 2].max(1e-6);
            let norm = (((f64::from(at) / 65536.0) - u0) / span).clamp(0.0, 1.0 - f64::EPSILON);
            let pixel = (norm * mon_len).floor().min(mon_len - 1.0);
            let on_desktop = f64::from(mon_pos - desk_pos) + pixel + 0.25;
            ((on_desktop * f64::from(Self::AXIS_MAX + 1) / desk_len) as i32).clamp(0, Self::AXIS_MAX)
        };
        (axis(x, 0), axis(y, 1))
    }
}

#[cfg(target_os = "linux")]
mod linux_impl {
    use anyhow::{Context, Result};
    use streamdeck_proto::packet::{GamepadState, HeldInput, InputEvent, buttons};
    use std::collections::{HashMap, HashSet};
    use std::fs::{File, OpenOptions};
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    use std::time::{Duration, Instant};

    const EV_SYN: u16 = 0x00;
    const EV_KEY: u16 = 0x01;
    const EV_REL: u16 = 0x02;
    const EV_ABS: u16 = 0x03;
    const EV_FF: u16 = 0x15;
    const EV_UINPUT: u16 = 0x101;
    const SYN_REPORT: u16 = 0x00;

    const FF_RUMBLE: u16 = 0x50;
    const UI_FF_UPLOAD: u16 = 0x01;
    const UI_FF_ERASE: u16 = 0x02;

    const REL_X: u16 = 0x00;
    const REL_Y: u16 = 0x01;
    const REL_WHEEL: u16 = 0x08;

    const BTN_LEFT: u16 = 0x110;
    const BTN_RIGHT: u16 = 0x111;
    const BTN_MIDDLE: u16 = 0x112;
    /// The mouse's side buttons, back and forward: bits 8 and 16 of the Deck's buttons.
    const BTN_SIDE: u16 = 0x113;
    const BTN_EXTRA: u16 = 0x114;

    const BTN_SOUTH: u16 = 0x130;
    const BTN_EAST: u16 = 0x131;
    const BTN_NORTH: u16 = 0x133;
    const BTN_WEST: u16 = 0x134;
    const BTN_TL: u16 = 0x136;
    const BTN_TR: u16 = 0x137;
    const BTN_SELECT: u16 = 0x13a;
    const BTN_START: u16 = 0x13b;
    const BTN_MODE: u16 = 0x13c;
    const BTN_THUMBL: u16 = 0x13d;
    const BTN_THUMBR: u16 = 0x13e;

    const ABS_X: u16 = 0x00;
    const ABS_Y: u16 = 0x01;
    const ABS_Z: u16 = 0x02;
    const ABS_RX: u16 = 0x03;
    const ABS_RY: u16 = 0x04;
    const ABS_RZ: u16 = 0x05;
    const ABS_HAT0X: u16 = 0x10;
    const ABS_HAT0Y: u16 = 0x11;

    const BUS_USB: u16 = 0x03;

    const UI_DEV_CREATE: libc::c_ulong = 0x5501;
    const UI_DEV_DESTROY: libc::c_ulong = 0x5502;
    const UI_SET_EVBIT: libc::c_ulong = 0x40045564;
    const UI_SET_KEYBIT: libc::c_ulong = 0x40045565;
    const UI_SET_RELBIT: libc::c_ulong = 0x40045566;
    const UI_SET_ABSBIT: libc::c_ulong = 0x40045567;
    const UI_SET_FFBIT: libc::c_ulong = 0x4004556b;
    const UI_DEV_SETUP: libc::c_ulong = 0x405c5503;
    const UI_ABS_SETUP: libc::c_ulong = 0x401c5504;
    const UI_BEGIN_FF_UPLOAD: libc::c_ulong = 0xc06855c8;
    const UI_END_FF_UPLOAD: libc::c_ulong = 0x406855c9;
    const UI_BEGIN_FF_ERASE: libc::c_ulong = 0xc00c55ca;
    const UI_END_FF_ERASE: libc::c_ulong = 0x400c55cb;

    // Keyboard keys by their value in linux/input-event-codes.h.
    const KEY_LEFTALT: u16 = 56;
    const KEY_SYSRQ: u16 = 99;
    const KEY_RIGHTALT: u16 = 100;
    /// The keyboard keys the virtual keyboard has: the classic ones, up to KEY_MICMUTE. The Deck and the browser send
    /// fewer; nothing beyond is registered.
    const KEYBOARD_KEYS: std::ops::RangeInclusive<u16> = 1..=248;
    /// Keys that act on the PC itself rather than on the game or the desktop, refused whoever sends them (a client's
    /// key map, a bug, or someone with the pairing key): the PC runs with `kernel.sysrq=1`, and these work past the
    /// lock screen. systemd-logind and Plasma act on the power keys of any keyboard, and the kernel's rfkill-input
    /// (`CONFIG_RFKILL_INPUT=y` here) switches the radios off, the PC's Wi-Fi with them, which ends the stream. Locking
    /// the screen (KEY_SCREENLOCK) stays: it can be undone with the password. Higher codes are never registered.
    const MACHINE_KEYS: [u16; 10] = [
        116, // KEY_POWER
        142, // KEY_SLEEP
        143, // KEY_WAKEUP
        205, // KEY_SUSPEND: hibernation for logind
        236, // KEY_BATTERY
        237, // KEY_BLUETOOTH
        238, // KEY_WLAN
        239, // KEY_UWB
        246, // KEY_WIMAX
        247, // KEY_RFKILL
    ];

    /// Whether the virtual keyboard may send this key change, given the keys it holds down now. Both the Deck and the
    /// browser come through here.
    ///
    /// PrintScreen is KEY_SYSRQ, and screenshots need it, so it goes only while no Alt is down: the kernel's SysRq
    /// handler acts on KEY_SYSRQ pressed while an Alt key of the same keyboard is down, then on the next key (B
    /// reboots, C crashes, I kills every process). It keeps that state per input device, so Alt on another keyboard of
    /// the PC does not count, and an Alt pressed after PrintScreen does not start it. A release goes only when the
    /// press went.
    pub(super) fn key_allowed(code: u16, pressed: bool, down: &HashSet<u16>) -> bool {
        if !KEYBOARD_KEYS.contains(&code) || MACHINE_KEYS.contains(&code) {
            return false;
        }
        if code == KEY_SYSRQ {
            let alt_down = down.contains(&KEY_LEFTALT) || down.contains(&KEY_RIGHTALT);
            return if pressed { !alt_down } else { down.contains(&code) };
        }
        true
    }

    /// The key changes that bring the keyboard to what the Deck says is held, without those [`key_allowed`] refuses.
    /// Each change is judged after the ones before it, as they will be sent. Leaving the refused ones out here keeps a
    /// snapshot from counting as a correction ten times a second while one is held.
    pub(super) fn allowed_corrections(
        down: &HashSet<u16>,
        held: &HeldInput,
        keep_key: impl Fn(u16) -> bool,
    ) -> Vec<(u16, bool)> {
        let mut down = down.clone();
        let mut keys = super::key_corrections(&down, held);
        keys.retain(|&(code, pressed)| {
            let allowed = !keep_key(code) && key_allowed(code, pressed, &down);
            if allowed && pressed {
                down.insert(code);
            } else if allowed {
                down.remove(&code);
            }
            allowed
        });
        keys
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct FfEffectRaw {
        type_: u16,
        id: i16,
        direction: u16,
        trigger_button: u16,
        trigger_interval: u16,
        replay_length: u16,
        replay_delay: u16,
        _pad: u16,
        u: [u8; 32],
    }

    #[repr(C)]
    struct UinputFfUpload {
        request_id: u32,
        retval: i32,
        effect: FfEffectRaw,
        old: FfEffectRaw,
    }

    #[repr(C)]
    struct UinputFfErase {
        request_id: u32,
        retval: i32,
        effect_id: u32,
    }

    #[derive(Clone, Copy, Debug)]
    struct StoredRumble {
        low_freq: u16,
        high_freq: u16,
        duration_ms: u16,
        /// Plays until stopped (a replay length of 0), where the Deck needs a duration.
        infinite: bool,
    }

    /// The game's rumble effects and which one plays, apart from the uinput device so it can be tested. Each method
    /// returns what to send to the Deck: low and high motor strength and a duration in ms, (0, 0, 0) to stop.
    #[derive(Debug, Default)]
    pub(super) struct RumbleTracker {
        effects: HashMap<i16, StoredRumble>,
        active_ff_id: Option<i16>,
        /// When the Deck was last told to play the active effect.
        active_ff_refreshed_at: Option<Instant>,
    }

    impl RumbleTracker {
        /// What an effect without an end asks of the Deck at a time; renewed before it runs out.
        const INFINITE_MS: u16 = 1500;
        const KEEPALIVE: Duration = Duration::from_millis(900);

        /// A game uploads (or changes) a rumble effect. Changing the one that plays, as games do to vary its
        /// strength, takes effect at once.
        pub(super) fn upload(
            &mut self,
            id: i16,
            low_freq: u16,
            high_freq: u16,
            replay_length: u16,
            now: Instant,
        ) -> Option<(u16, u16, u16)> {
            let infinite = replay_length == 0;
            let duration_ms = if infinite { Self::INFINITE_MS } else { replay_length };
            self.effects.insert(id, StoredRumble { low_freq, high_freq, duration_ms, infinite });
            if self.active_ff_id != Some(id) {
                return None;
            }
            self.active_ff_refreshed_at = Some(now);
            Some((low_freq, high_freq, duration_ms))
        }

        pub(super) fn erase(&mut self, id: i16) -> Option<(u16, u16, u16)> {
            self.effects.remove(&id);
            if self.active_ff_id != Some(id) {
                return None;
            }
            self.active_ff_id = None;
            self.active_ff_refreshed_at = None;
            Some((0, 0, 0))
        }

        /// EV_FF from the game: `value` > 0 plays the effect that many times, 0 stops it.
        pub(super) fn play(&mut self, id: i16, value: i32, now: Instant) -> Option<(u16, u16, u16)> {
            if value > 0 {
                let r = *self.effects.get(&id)?;
                let duration_ms = if r.infinite {
                    Self::INFINITE_MS
                } else {
                    let repeats = u16::try_from(value).unwrap_or(u16::MAX);
                    r.duration_ms.saturating_mul(repeats)
                };
                self.active_ff_id = Some(id);
                self.active_ff_refreshed_at = Some(now);
                Some((r.low_freq, r.high_freq, duration_ms))
            } else if self.effects.contains_key(&id) && self.active_ff_id.is_none_or(|active| active == id) {
                // Stopping another effect than the one playing must not silence that one.
                self.active_ff_id = None;
                self.active_ff_refreshed_at = None;
                Some((0, 0, 0))
            } else {
                None
            }
        }

        /// Renews an effect without an end before the Deck's copy of it runs out.
        pub(super) fn keepalive(&mut self, now: Instant) -> Option<(u16, u16, u16)> {
            let r = self.effects.get(&self.active_ff_id?)?;
            let due = self
                .active_ff_refreshed_at
                .is_none_or(|at| now.saturating_duration_since(at) >= Self::KEEPALIVE);
            if !r.infinite || (r.low_freq == 0 && r.high_freq == 0) || !due {
                return None;
            }
            self.active_ff_refreshed_at = Some(now);
            Some((r.low_freq, r.high_freq, Self::INFINITE_MS))
        }

        /// The stream ended: nothing plays any more. The game's effects stay uploaded.
        pub(super) fn reset(&mut self) {
            self.active_ff_id = None;
            self.active_ff_refreshed_at = None;
        }
    }

    #[repr(C)]
    struct InputId {
        bustype: u16,
        vendor: u16,
        product: u16,
        version: u16,
    }

    #[repr(C)]
    struct UinputSetup {
        id: InputId,
        name: [u8; 80],
        ff_effects_max: u32,
    }

    #[repr(C)]
    struct InputAbsinfo {
        value: i32,
        minimum: i32,
        maximum: i32,
        fuzz: i32,
        flat: i32,
        resolution: i32,
    }

    #[repr(C)]
    struct UinputAbsSetup {
        code: u16,
        absinfo: InputAbsinfo,
    }

    #[repr(C)]
    struct InputEventRaw {
        tv_sec: libc::time_t,
        tv_usec: libc::suseconds_t,
        type_: u16,
        code: u16,
        value: i32,
    }

    fn ioctl_int(fd: i32, req: libc::c_ulong, val: libc::c_int) -> Result<()> {
        let ret = unsafe { libc::ioctl(fd, req, val) };
        if ret < 0 {
            return Err(std::io::Error::last_os_error()).context("uinput ioctl failed");
        }
        Ok(())
    }

    fn write_events(file: &mut File, events: &[(u16, u16, i32)]) -> Result<()> {
        let mut bytes = Vec::with_capacity((events.len() + 1) * std::mem::size_of::<InputEventRaw>());
        for &(t, c, v) in events {
            let ev = InputEventRaw {
                tv_sec: 0,
                tv_usec: 0,
                type_: t,
                code: c,
                value: v,
            };
            let slice = unsafe {
                std::slice::from_raw_parts(
                    (&ev as *const InputEventRaw) as *const u8,
                    std::mem::size_of::<InputEventRaw>(),
                )
            };
            bytes.extend_from_slice(slice);
        }
        let syn = InputEventRaw {
            tv_sec: 0,
            tv_usec: 0,
            type_: EV_SYN,
            code: SYN_REPORT,
            value: 0,
        };
        let slice = unsafe {
            std::slice::from_raw_parts(
                (&syn as *const InputEventRaw) as *const u8,
                std::mem::size_of::<InputEventRaw>(),
            )
        };
        bytes.extend_from_slice(slice);
        file.write_all(&bytes)?;
        Ok(())
    }

    pub struct VirtualInput {
        gamepad: File,
        kb_mouse: File,
        last_gamepad: GamepadState,
        last_mouse_btns: u8,
        area: super::PointerArea,
        /// Last values written to the absolute axes. The kernel starts them at 0.
        abs_at: [i32; 2],
        pressed_keys: HashSet<u16>,
        rumble: RumbleTracker,
    }

    impl VirtualInput {
        pub fn new() -> Result<Self> {
            let gamepad = create_virtual_gamepad().context("create virtual Xbox 360 gamepad")?;
            let kb_mouse = create_virtual_kb_mouse().context("create virtual mouse/keyboard")?;
            log::info!(
                "Created kernel uinput devices (Xbox 360 Controller + FF_RUMBLE Haptics + Mouse/Keyboard)"
            );
            Ok(Self {
                gamepad,
                kb_mouse,
                last_gamepad: GamepadState::default(),
                last_mouse_btns: 0,
                area: super::PointerArea::default(),
                abs_at: [0, 0],
                pressed_keys: HashSet::new(),
                rumble: RumbleTracker::default(),
            })
        }

        /// Where pointer positions from the Deck land from now on.
        pub fn set_pointer_area(&mut self, area: super::PointerArea) {
            self.area = area;
        }

        /// Writes to a file instead of the kernel; the function returns the events since the last call as (type, code,
        /// value), each report ending in (0, 0, 0).
        #[cfg(test)]
        pub fn recording() -> (Self, impl FnMut() -> Vec<(u16, u16, i32)>) {
            // One file per call: tests run in parallel within this process.
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("streamdeck-input-{}-{seq}", std::process::id()));
            let open = || OpenOptions::new().create(true).append(true).open(&path).unwrap();
            let input = Self {
                gamepad: OpenOptions::new().write(true).open("/dev/null").unwrap(),
                kb_mouse: open(),
                last_gamepad: GamepadState::default(),
                last_mouse_btns: 0,
                area: super::PointerArea::default(),
                abs_at: [0, 0],
                pressed_keys: HashSet::new(),
                rumble: RumbleTracker::default(),
            };
            let mut log = File::open(&path).unwrap();
            std::fs::remove_file(&path).unwrap();
            let events = move || {
                let mut bytes = Vec::new();
                log.read_to_end(&mut bytes).unwrap();
                let field = |e: &[u8], at: usize| u16::from_ne_bytes([e[at], e[at + 1]]);
                bytes
                    .as_chunks::<{ std::mem::size_of::<InputEventRaw>() }>()
                    .0
                    .iter()
                    .map(|e| (field(e, 16), field(e, 18), i32::from_ne_bytes([e[20], e[21], e[22], e[23]])))
                    .collect()
            };
            (input, events)
        }

        pub fn poll_rumble(&mut self) -> Vec<(u16, u16, u16)> {
            let mut out = Vec::new();
            let ev_size = std::mem::size_of::<InputEventRaw>();
            let mut raw_buf = [0u8; 24];
            if ev_size != raw_buf.len() {
                return out;
            }
            let fd = self.gamepad.as_raw_fd();
            let now = Instant::now();

            for _ in 0..32 {
                match self.gamepad.read(&mut raw_buf) {
                    Ok(n) if n == ev_size => {
                        let ev: InputEventRaw = unsafe {
                            std::ptr::read_unaligned(raw_buf.as_ptr() as *const InputEventRaw)
                        };
                        match ev.type_ {
                            EV_UINPUT if ev.code == UI_FF_UPLOAD => {
                                let mut upload: UinputFfUpload = unsafe { std::mem::zeroed() };
                                upload.request_id = ev.value as u32;
                                if unsafe { libc::ioctl(fd, UI_BEGIN_FF_UPLOAD, &mut upload) } == 0 {
                                    if upload.effect.type_ == FF_RUMBLE {
                                        let low =
                                            u16::from_ne_bytes([upload.effect.u[0], upload.effect.u[1]]);
                                        let high =
                                            u16::from_ne_bytes([upload.effect.u[2], upload.effect.u[3]]);
                                        out.extend(self.rumble.upload(
                                            upload.effect.id,
                                            low,
                                            high,
                                            upload.effect.replay_length,
                                            now,
                                        ));
                                    }
                                    upload.retval = 0;
                                    unsafe {
                                        libc::ioctl(fd, UI_END_FF_UPLOAD, &mut upload);
                                    }
                                }
                            }
                            EV_UINPUT if ev.code == UI_FF_ERASE => {
                                let mut erase: UinputFfErase = unsafe { std::mem::zeroed() };
                                erase.request_id = ev.value as u32;
                                if unsafe { libc::ioctl(fd, UI_BEGIN_FF_ERASE, &mut erase) } == 0 {
                                    out.extend(self.rumble.erase(erase.effect_id as i16));
                                    erase.retval = 0;
                                    unsafe {
                                        libc::ioctl(fd, UI_END_FF_ERASE, &mut erase);
                                    }
                                }
                            }
                            EV_FF => out.extend(self.rumble.play(ev.code as i16, ev.value, now)),
                            _ => {}
                        }
                    }
                    _ => break,
                }
            }
            out.extend(self.rumble.keepalive(now));
            out
        }

        pub fn apply(&mut self, event: InputEvent) -> Result<()> {
            match event {
                InputEvent::Gamepad(g) => self.apply_gamepad(g),
                InputEvent::Mouse {
                    dx,
                    dy,
                    wheel_y,
                    buttons: btns,
                    at,
                } => self.apply_mouse(dx, dy, wheel_y, btns, at),
                InputEvent::Key {
                    linux_keycode,
                    pressed,
                } => {
                    if !key_allowed(linux_keycode, pressed, &self.pressed_keys) {
                        return Ok(());
                    }
                    write_events(
                        &mut self.kb_mouse,
                        &[(EV_KEY, linux_keycode, i32::from(pressed))],
                    )?;
                    if pressed {
                        self.pressed_keys.insert(linux_keycode);
                    } else {
                        self.pressed_keys.remove(&linux_keycode);
                    }
                    Ok(())
                }
                InputEvent::Held(held) => self.apply_held(held, |_| false),
            }
        }

        pub(crate) fn apply_held(&mut self, held: HeldInput, keep_key: impl Fn(u16) -> bool) -> Result<()> {
            let keys = allowed_corrections(&self.pressed_keys, &held, keep_key);
            if held.mouse_buttons != self.last_mouse_btns || !keys.is_empty() {
                log::info!("Corrected mouse buttons or keys after a lost message");
            }
            self.apply_mouse(0, 0, 0, held.mouse_buttons, None)?;
            for (linux_keycode, pressed) in keys {
                self.apply(InputEvent::Key { linux_keycode, pressed })?;
            }
            Ok(())
        }

        fn apply_gamepad(&mut self, g: GamepadState) -> Result<()> {
            let prev = self.last_gamepad;
            let mut evs = Vec::with_capacity(24);

            let btn_map: &[(u32, u16)] = &[
                (buttons::A, BTN_SOUTH),
                (buttons::B, BTN_EAST),
                (buttons::X, BTN_NORTH),
                (buttons::Y, BTN_WEST),
                (buttons::LB, BTN_TL),
                (buttons::RB, BTN_TR),
                (buttons::BACK, BTN_SELECT),
                (buttons::START, BTN_START),
                (buttons::GUIDE, BTN_MODE),
                (buttons::LSTICK, BTN_THUMBL),
                (buttons::RSTICK, BTN_THUMBR),
            ];

            for &(mask, code) in btn_map {
                let now_on = (g.buttons & mask) != 0;
                let prev_on = (prev.buttons & mask) != 0;
                if now_on != prev_on {
                    evs.push((EV_KEY, code, i32::from(now_on)));
                }
            }

            let hat_x = i32::from((g.buttons & buttons::DPAD_RIGHT) != 0)
                - i32::from((g.buttons & buttons::DPAD_LEFT) != 0);
            let prev_hat_x = i32::from((prev.buttons & buttons::DPAD_RIGHT) != 0)
                - i32::from((prev.buttons & buttons::DPAD_LEFT) != 0);
            if hat_x != prev_hat_x {
                evs.push((EV_ABS, ABS_HAT0X, hat_x));
            }

            let hat_y = i32::from((g.buttons & buttons::DPAD_DOWN) != 0)
                - i32::from((g.buttons & buttons::DPAD_UP) != 0);
            let prev_hat_y = i32::from((prev.buttons & buttons::DPAD_DOWN) != 0)
                - i32::from((prev.buttons & buttons::DPAD_UP) != 0);
            if hat_y != prev_hat_y {
                evs.push((EV_ABS, ABS_HAT0Y, hat_y));
            }

            if g.lx != prev.lx {
                evs.push((EV_ABS, ABS_X, g.lx as i32));
            }
            if g.ly != prev.ly {
                evs.push((EV_ABS, ABS_Y, g.ly as i32));
            }
            if g.rx != prev.rx {
                evs.push((EV_ABS, ABS_RX, g.rx as i32));
            }
            if g.ry != prev.ry {
                evs.push((EV_ABS, ABS_RY, g.ry as i32));
            }
            if g.lt != prev.lt {
                evs.push((EV_ABS, ABS_Z, g.lt as i32));
            }
            if g.rt != prev.rt {
                evs.push((EV_ABS, ABS_RZ, g.rt as i32));
            }

            if !evs.is_empty() {
                write_events(&mut self.gamepad, &evs)?;
            }
            self.last_gamepad = g;
            Ok(())
        }

        /// Relative motion moves whatever has the mouse, a game that holds on to it included; the position puts the
        /// pointer where the Deck's is, and wins on the desktop because it comes last in the report. A game that locks
        /// the pointer ignores the position and gets the motion alone.
        fn apply_mouse(&mut self, dx: i16, dy: i16, wheel_y: i8, btns: u8, at: Option<(u16, u16)>) -> Result<()> {
            let mut motion = Vec::with_capacity(5);
            if dx != 0 {
                motion.push((EV_REL, REL_X, dx as i32));
            }
            if dy != 0 {
                motion.push((EV_REL, REL_Y, dy as i32));
            }
            if wheel_y != 0 {
                motion.push((EV_REL, REL_WHEEL, wheel_y as i32));
            }
            if let Some(at) = at {
                let (x, y) = self.area.axes(at);
                for (i, code, value) in [(0, ABS_X, x), (1, ABS_Y, y)] {
                    // The kernel drops a value equal to the last one, although motion or the PC's own mouse may have
                    // moved the pointer away since. One step off is a tenth of a pixel.
                    let value = if value == self.abs_at[i] { value ^ 1 } else { value };
                    motion.push((EV_ABS, code, value));
                    self.abs_at[i] = value;
                }
            }
            if !motion.is_empty() {
                write_events(&mut self.kb_mouse, &motion)?;
            }
            // Clicks in a report of their own: within one report the desktop may see the click before the move, and
            // a tap would land where the pointer was.
            let mut clicks = Vec::with_capacity(5);
            for (bit, code) in
                [(1u8, BTN_LEFT), (2u8, BTN_RIGHT), (4u8, BTN_MIDDLE), (8u8, BTN_SIDE), (16u8, BTN_EXTRA)]
            {
                let now_on = (btns & bit) != 0;
                let prev_on = (self.last_mouse_btns & bit) != 0;
                if now_on != prev_on {
                    clicks.push((EV_KEY, code, i32::from(now_on)));
                }
            }
            if !clicks.is_empty() {
                write_events(&mut self.kb_mouse, &clicks)?;
            }
            self.last_mouse_btns = btns;
            Ok(())
        }

        pub fn reset_gamepad(&mut self) {
            self.rumble.reset();
            let _ = self.apply_gamepad(GamepadState::default());
        }

        pub fn reset_kb_mouse(&mut self) {
            let _ = self.apply_mouse(0, 0, 0, 0, None);
            if !self.pressed_keys.is_empty() {
                let release: Vec<(u16, u16, i32)> = self
                    .pressed_keys
                    .drain()
                    .map(|code| (EV_KEY, code, 0))
                    .collect();
                let _ = write_events(&mut self.kb_mouse, &release);
            }
        }

        pub fn reset_all(&mut self) {
            self.reset_gamepad();
            self.reset_kb_mouse();
        }
    }

    impl Drop for VirtualInput {
        fn drop(&mut self) {
            self.reset_all();
            unsafe {
                libc::ioctl(self.gamepad.as_raw_fd(), UI_DEV_DESTROY);
                libc::ioctl(self.kb_mouse.as_raw_fd(), UI_DEV_DESTROY);
            }
        }
    }

    fn create_virtual_gamepad() -> Result<File> {
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open("/dev/uinput")?;
        let fd = f.as_raw_fd();

        ioctl_int(fd, UI_SET_EVBIT, EV_KEY as i32)?;
        ioctl_int(fd, UI_SET_EVBIT, EV_ABS as i32)?;
        let ff_ok = ioctl_int(fd, UI_SET_EVBIT, EV_FF as i32).is_ok()
            && ioctl_int(fd, UI_SET_FFBIT, FF_RUMBLE as i32).is_ok();

        for btn in [
            BTN_SOUTH, BTN_EAST, BTN_NORTH, BTN_WEST, BTN_TL, BTN_TR, BTN_SELECT, BTN_START,
            BTN_MODE, BTN_THUMBL, BTN_THUMBR,
        ] {
            ioctl_int(fd, UI_SET_KEYBIT, btn as i32)?;
        }

        let abs_configs: &[(u16, i32, i32, i32, i32)] = &[
            (ABS_X, -32768, 32767, 0, 0),
            (ABS_Y, -32768, 32767, 0, 0),
            (ABS_RX, -32768, 32767, 0, 0),
            (ABS_RY, -32768, 32767, 0, 0),
            (ABS_Z, 0, 255, 0, 0),
            (ABS_RZ, 0, 255, 0, 0),
            (ABS_HAT0X, -1, 1, 0, 0),
            (ABS_HAT0Y, -1, 1, 0, 0),
        ];

        for &(code, min, max, fuzz, flat) in abs_configs {
            ioctl_int(fd, UI_SET_ABSBIT, code as i32)?;
            let abs = UinputAbsSetup {
                code,
                absinfo: InputAbsinfo {
                    value: 0,
                    minimum: min,
                    maximum: max,
                    fuzz,
                    flat,
                    resolution: 0,
                },
            };
            let ret = unsafe { libc::ioctl(fd, UI_ABS_SETUP, &abs) };
            if ret < 0 {
                return Err(std::io::Error::last_os_error()).context("UI_ABS_SETUP failed");
            }
        }

        let mut name = [0u8; 80];
        let label = b"StreamDeck Xbox 360 Controller";
        name[..label.len()].copy_from_slice(label);
        let setup = UinputSetup {
            id: InputId {
                bustype: BUS_USB,
                vendor: 0x045e,
                product: 0x028e,
                version: 0x0110,
            },
            name,
            ff_effects_max: if ff_ok { 16 } else { 0 },
        };
        let ret = unsafe { libc::ioctl(fd, UI_DEV_SETUP, &setup) };
        if ret < 0 {
            return Err(std::io::Error::last_os_error()).context("UI_DEV_SETUP gamepad failed");
        }
        let ret = unsafe { libc::ioctl(fd, UI_DEV_CREATE) };
        if ret < 0 {
            return Err(std::io::Error::last_os_error()).context("UI_DEV_CREATE gamepad failed");
        }
        Ok(f)
    }

    fn create_virtual_kb_mouse() -> Result<File> {
        let f = OpenOptions::new().write(true).open("/dev/uinput")?;
        let fd = f.as_raw_fd();

        ioctl_int(fd, UI_SET_EVBIT, EV_KEY as i32)?;
        ioctl_int(fd, UI_SET_EVBIT, EV_REL as i32)?;
        ioctl_int(fd, UI_SET_RELBIT, REL_X as i32)?;
        ioctl_int(fd, UI_SET_RELBIT, REL_Y as i32)?;
        ioctl_int(fd, UI_SET_RELBIT, REL_WHEEL as i32)?;
        // Absolute axes as well, for touches. The compositor spreads them over the whole desktop.
        ioctl_int(fd, UI_SET_EVBIT, EV_ABS as i32)?;
        for code in [ABS_X, ABS_Y] {
            ioctl_int(fd, UI_SET_ABSBIT, code as i32)?;
            let abs = UinputAbsSetup {
                code,
                absinfo: InputAbsinfo {
                    value: 0,
                    minimum: 0,
                    maximum: super::PointerArea::AXIS_MAX,
                    fuzz: 0,
                    flat: 0,
                    resolution: 0,
                },
            };
            if unsafe { libc::ioctl(fd, UI_ABS_SETUP, &abs) } < 0 {
                return Err(std::io::Error::last_os_error()).context("UI_ABS_SETUP mouse failed");
            }
        }

        for btn in [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE, BTN_SIDE, BTN_EXTRA] {
            ioctl_int(fd, UI_SET_KEYBIT, btn as i32)?;
        }
        // Without the bit the kernel drops the key even if a write gets past `key_allowed`, and logind finds no power
        // key on this keyboard to watch. KEY_SYSRQ stays: it is PrintScreen.
        for key in KEYBOARD_KEYS.filter(|key| !MACHINE_KEYS.contains(key)) {
            ioctl_int(fd, UI_SET_KEYBIT, i32::from(key))?;
        }

        let mut name = [0u8; 80];
        let label = b"StreamDeck Virtual Keyboard/Mouse";
        name[..label.len()].copy_from_slice(label);
        let setup = UinputSetup {
            id: InputId {
                bustype: BUS_USB,
                vendor: 0x1209,
                product: 0x0001,
                version: 0x0001,
            },
            name,
            ff_effects_max: 0,
        };
        let ret = unsafe { libc::ioctl(fd, UI_DEV_SETUP, &setup) };
        if ret < 0 {
            return Err(std::io::Error::last_os_error()).context("UI_DEV_SETUP kb_mouse failed");
        }
        let ret = unsafe { libc::ioctl(fd, UI_DEV_CREATE) };
        if ret < 0 {
            return Err(std::io::Error::last_os_error()).context("UI_DEV_CREATE kb_mouse failed");
        }
        Ok(f)
    }
}

#[cfg(target_os = "windows")]
mod windows_impl {
    use anyhow::Result;
    use streamdeck_proto::packet::{GamepadState, HeldInput, InputEvent, buttons};
    use std::collections::HashSet;
    use std::ffi::{c_char, c_int, c_uint, c_void};
    use std::sync::{Arc, Mutex};

    const INPUT_MOUSE: u32 = 0;
    const INPUT_KEYBOARD: u32 = 1;

    const MOUSEEVENTF_MOVE: u32 = 0x0001;
    const MOUSEEVENTF_LEFTDOWN: u32 = 0x0002;
    const MOUSEEVENTF_LEFTUP: u32 = 0x0004;
    const MOUSEEVENTF_RIGHTDOWN: u32 = 0x0008;
    const MOUSEEVENTF_RIGHTUP: u32 = 0x0010;
    const MOUSEEVENTF_MIDDLEDOWN: u32 = 0x0020;
    const MOUSEEVENTF_MIDDLEUP: u32 = 0x0040;
    const MOUSEEVENTF_XDOWN: u32 = 0x0080;
    const MOUSEEVENTF_XUP: u32 = 0x0100;
    const XBUTTON1: u32 = 1;
    const XBUTTON2: u32 = 2;
    const MOUSEEVENTF_WHEEL: u32 = 0x0800;

    const KEYEVENTF_EXTENDEDKEY: u32 = 0x0001;
    const KEYEVENTF_KEYUP: u32 = 0x0002;
    const KEYEVENTF_SCANCODE: u32 = 0x0008;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MouseInput {
        dx: i32,
        dy: i32,
        mouse_data: u32,
        dw_flags: u32,
        time: u32,
        dw_extra_info: usize,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct KeybdInput {
        w_vk: u16,
        w_scan: u16,
        dw_flags: u32,
        time: u32,
        dw_extra_info: usize,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    union InputUnion {
        mi: MouseInput,
        ki: KeybdInput,
        _pad: [u8; 32],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct WinInput {
        type_: u32,
        u: InputUnion,
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn SendInput(c_inputs: c_uint, p_inputs: *const WinInput, cb_size: c_int) -> c_uint;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryA(lp_lib_file_name: *const c_char) -> *mut c_void;
        fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const c_char) -> *mut c_void;
        fn FreeLibrary(h_lib_module: *mut c_void) -> c_int;
    }

    // Dynamic ViGEmClient.dll ABI (Xbox 360 virtual controller + Force Feedback rumble!)
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct XusbReport {
        w_buttons: u16,
        b_left_trigger: u8,
        b_right_trigger: u8,
        s_thumb_lx: i16,
        s_thumb_ly: i16,
        s_thumb_rx: i16,
        s_thumb_ry: i16,
    }

    type VigemAllocFn = unsafe extern "C" fn() -> *mut c_void;
    type VigemFreeFn = unsafe extern "C" fn(*mut c_void);
    type VigemConnectFn = unsafe extern "C" fn(*mut c_void) -> u32;
    type VigemDisconnectFn = unsafe extern "C" fn(*mut c_void);
    type VigemTargetAllocFn = unsafe extern "C" fn() -> *mut c_void;
    type VigemTargetFreeFn = unsafe extern "C" fn(*mut c_void);
    type VigemTargetAddFn = unsafe extern "C" fn(*mut c_void, *mut c_void) -> u32;
    type VigemTargetRemoveFn = unsafe extern "C" fn(*mut c_void, *mut c_void) -> u32;
    type VigemX360UpdateFn = unsafe extern "C" fn(*mut c_void, *mut c_void, XusbReport) -> u32;
    type VigemX360NotifCb = unsafe extern "system" fn(*mut c_void, *mut c_void, u8, u8, u8, *mut c_void);
    type VigemX360RegNotifFn =
        unsafe extern "C" fn(*mut c_void, *mut c_void, VigemX360NotifCb, *mut c_void) -> u32;
    type VigemX360UnregNotifFn = unsafe extern "C" fn(*mut c_void);

    const VIGEM_ERROR_NONE: u32 = 0x2000_0000;

    unsafe extern "system" fn vigem_rumble_cb(
        _client: *mut c_void,
        _target: *mut c_void,
        large_motor: u8,
        small_motor: u8,
        _led_number: u8,
        user_data: *mut c_void,
    ) {
        if !user_data.is_null() {
            let queue = unsafe { &*(user_data as *const Mutex<Vec<(u16, u16, u16)>>) };
            if let Ok(mut q) = queue.lock() {
                let low = (large_motor as u16) * 257;
                let high = (small_motor as u16) * 257;
                let dur = if low == 0 && high == 0 { 0 } else { 1500 };
                // The newest event wins over the oldest: dropping a stop would leave the Deck shaking.
                if q.len() >= 32 {
                    q.remove(0);
                }
                q.push((low, high, dur));
            }
        }
    }

    struct VigemPad {
        dll: *mut c_void,
        client: *mut c_void,
        target: *mut c_void,
        update_fn: VigemX360UpdateFn,
        unreg_notif_fn: Option<VigemX360UnregNotifFn>,
        remove_fn: VigemTargetRemoveFn,
        target_free_fn: VigemTargetFreeFn,
        disconnect_fn: VigemDisconnectFn,
        free_fn: VigemFreeFn,
        rumble_queue: Arc<Mutex<Vec<(u16, u16, u16)>>>,
        _rumble_raw_ptr: *const Mutex<Vec<(u16, u16, u16)>>,
    }

    impl VigemPad {
        fn try_open() -> Option<Self> {
            unsafe {
                let dll = LoadLibraryA(c"ViGEmClient.dll".as_ptr());
                if dll.is_null() {
                    return None;
                }
                let sym = |name: &std::ffi::CStr| -> Option<*mut c_void> {
                    let p = GetProcAddress(dll, name.as_ptr());
                    if p.is_null() { None } else { Some(p) }
                };
                let (Some(alloc_p), Some(free_p), Some(conn_p), Some(disc_p), Some(talloc_p), Some(tfree_p), Some(tadd_p), Some(trem_p), Some(upd_p)) = (
                    sym(c"vigem_alloc"),
                    sym(c"vigem_free"),
                    sym(c"vigem_connect"),
                    sym(c"vigem_disconnect"),
                    sym(c"vigem_target_x360_alloc"),
                    sym(c"vigem_target_free"),
                    sym(c"vigem_target_add"),
                    sym(c"vigem_target_remove"),
                    sym(c"vigem_target_x360_update"),
                ) else {
                    FreeLibrary(dll);
                    return None;
                };

                let alloc_fn: VigemAllocFn = std::mem::transmute(alloc_p);
                let free_fn: VigemFreeFn = std::mem::transmute(free_p);
                let conn_fn: VigemConnectFn = std::mem::transmute(conn_p);
                let disconnect_fn: VigemDisconnectFn = std::mem::transmute(disc_p);
                let talloc_fn: VigemTargetAllocFn = std::mem::transmute(talloc_p);
                let target_free_fn: VigemTargetFreeFn = std::mem::transmute(tfree_p);
                let tadd_fn: VigemTargetAddFn = std::mem::transmute(tadd_p);
                let remove_fn: VigemTargetRemoveFn = std::mem::transmute(trem_p);
                let update_fn: VigemX360UpdateFn = std::mem::transmute(upd_p);

                let client = alloc_fn();
                if client.is_null() || conn_fn(client) != VIGEM_ERROR_NONE {
                    if !client.is_null() {
                        free_fn(client);
                    }
                    FreeLibrary(dll);
                    return None;
                }
                let target = talloc_fn();
                if target.is_null() || tadd_fn(client, target) != VIGEM_ERROR_NONE {
                    if !target.is_null() {
                        target_free_fn(target);
                    }
                    disconnect_fn(client);
                    free_fn(client);
                    FreeLibrary(dll);
                    return None;
                }

                let rumble_queue = Arc::new(Mutex::new(Vec::new()));
                let rumble_raw_ptr = Arc::as_ptr(&rumble_queue);
                let mut unreg_notif_fn = None;
                if let Some(reg_p) = sym(c"vigem_target_x360_register_notification") {
                    let reg_fn: VigemX360RegNotifFn = std::mem::transmute(reg_p);
                    if reg_fn(
                        client,
                        target,
                        vigem_rumble_cb,
                        rumble_raw_ptr as *mut c_void,
                    ) == VIGEM_ERROR_NONE
                    {
                        unreg_notif_fn = sym(c"vigem_target_x360_unregister_notification")
                            .map(|p| std::mem::transmute::<*mut c_void, VigemX360UnregNotifFn>(p));
                    }
                }

                Some(Self {
                    dll,
                    client,
                    target,
                    update_fn,
                    unreg_notif_fn,
                    remove_fn,
                    target_free_fn,
                    disconnect_fn,
                    free_fn,
                    rumble_queue,
                    _rumble_raw_ptr: rumble_raw_ptr,
                })
            }
        }

        fn update(&self, g: GamepadState) {
            let mut wb: u16 = 0;
            let map: &[(u32, u16)] = &[
                (buttons::DPAD_UP, 0x0001),
                (buttons::DPAD_DOWN, 0x0002),
                (buttons::DPAD_LEFT, 0x0004),
                (buttons::DPAD_RIGHT, 0x0008),
                (buttons::START, 0x0010),
                (buttons::BACK, 0x0020),
                (buttons::LSTICK, 0x0040),
                (buttons::RSTICK, 0x0080),
                (buttons::LB, 0x0100),
                (buttons::RB, 0x0200),
                (buttons::GUIDE, 0x0400),
                (buttons::A, 0x1000),
                (buttons::B, 0x2000),
                (buttons::X, 0x4000),
                (buttons::Y, 0x8000),
            ];
            for &(src, dst) in map {
                if (g.buttons & src) != 0 {
                    wb |= dst;
                }
            }
            // Note: XInput Y-axis is inverted (+up) compared to SDL2/Linux (+down)!
            let rep = XusbReport {
                w_buttons: wb,
                b_left_trigger: g.lt,
                b_right_trigger: g.rt,
                s_thumb_lx: g.lx,
                s_thumb_ly: g.ly.saturating_neg(),
                s_thumb_rx: g.rx,
                s_thumb_ry: g.ry.saturating_neg(),
            };
            unsafe {
                let _ = (self.update_fn)(self.client, self.target, rep);
            }
        }

        fn poll_rumble(&self) -> Vec<(u16, u16, u16)> {
            if let Ok(mut q) = self.rumble_queue.lock() {
                std::mem::take(&mut *q)
            } else {
                Vec::new()
            }
        }
    }

    impl Drop for VigemPad {
        fn drop(&mut self) {
            self.update(GamepadState::default());
            unsafe {
                if let Some(unreg) = self.unreg_notif_fn {
                    unreg(self.target);
                }
                let _ = (self.remove_fn)(self.client, self.target);
                (self.target_free_fn)(self.target);
                (self.disconnect_fn)(self.client);
                (self.free_fn)(self.client);
                FreeLibrary(self.dll);
            }
        }
    }

    /// Maps Linux evdev keycode to `(win_ps2_scancode, is_extended)`.
    fn linux_key_to_win_scan(code: u16) -> Option<(u16, bool)> {
        // Evdev keycodes 1..=88 match AT/PS2 Set-1 scancodes 1-to-1!
        if (1..=88).contains(&code) {
            return Some((code, false));
        }
        Some(match code {
            96 => (0x1C, true),  // KP Enter
            97 => (0x1D, true),  // RCtrl
            98 => (0x35, true),  // KP Slash
            99 => (0x37, true),  // SysRq / PrintScreen
            100 => (0x38, true), // RAlt
            102 => (0x47, true), // Home
            103 => (0x48, true), // Up
            104 => (0x49, true), // PageUp
            105 => (0x4B, true), // Left
            106 => (0x4D, true), // Right
            107 => (0x4F, true), // End
            108 => (0x50, true), // Down
            109 => (0x51, true), // PageDown
            110 => (0x52, true), // Insert
            111 => (0x53, true), // Delete
            125 => (0x5B, true), // LWin / Super
            126 => (0x5C, true), // RWin / Super
            127 => (0x5D, true), // Menu / Compose
            _ => return None,
        })
    }

    pub struct VirtualInput {
        vigem: Option<VigemPad>,
        last_mouse_btns: u8,
        pressed_keys: HashSet<u16>,
    }

    impl VirtualInput {
        pub fn new() -> Result<Self> {
            let vigem = VigemPad::try_open();
            if vigem.is_some() {
                log::info!("Windows Input active: Win32 SendInput + ViGEmBus Xbox 360 Controller + Rumble");
            } else {
                log::warn!(
                    "Windows Input active: Win32 SendInput (Mouse/Keyboard). Put ViGEmClient.dll beside streamdeck-host.exe + install ViGEmBus for virtual Xbox 360 controller!"
                );
            }
            Ok(Self {
                vigem,
                last_mouse_btns: 0,
                pressed_keys: HashSet::new(),
            })
        }

        pub fn poll_rumble(&mut self) -> Vec<(u16, u16, u16)> {
            self.vigem
                .as_ref()
                .map(|v| v.poll_rumble())
                .unwrap_or_default()
        }

        pub fn apply(&mut self, event: InputEvent) -> Result<()> {
            match event {
                InputEvent::Gamepad(g) => {
                    if let Some(ref v) = self.vigem {
                        v.update(g);
                    }
                }
                // Positions from the Deck are not placed on Windows yet: relative motion only.
                InputEvent::Mouse {
                    dx,
                    dy,
                    wheel_y,
                    buttons: btns,
                    ..
                } => self.apply_mouse(dx, dy, wheel_y, btns),
                InputEvent::Key {
                    linux_keycode,
                    pressed,
                } => {
                    if pressed {
                        self.pressed_keys.insert(linux_keycode);
                    } else {
                        self.pressed_keys.remove(&linux_keycode);
                    }
                    self.send_key(linux_keycode, pressed);
                }
                InputEvent::Held(held) => self.apply_held(held, |_| false)?,
            }
            Ok(())
        }

        pub(crate) fn apply_held(&mut self, held: HeldInput, keep_key: impl Fn(u16) -> bool) -> Result<()> {
            self.apply_mouse(0, 0, 0, held.mouse_buttons);
            for (linux_keycode, pressed) in super::key_corrections(&self.pressed_keys, &held) {
                if !keep_key(linux_keycode) {
                    self.apply(InputEvent::Key { linux_keycode, pressed })?;
                }
            }
            Ok(())
        }

        fn send_key(&self, linux_keycode: u16, pressed: bool) {
            let Some((scan, ext)) = linux_key_to_win_scan(linux_keycode) else {
                return;
            };
            let mut flags = KEYEVENTF_SCANCODE;
            if ext {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            if !pressed {
                flags |= KEYEVENTF_KEYUP;
            }
            let inp = WinInput {
                type_: INPUT_KEYBOARD,
                u: InputUnion {
                    ki: KeybdInput {
                        w_vk: 0,
                        w_scan: scan,
                        dw_flags: flags,
                        time: 0,
                        dw_extra_info: 0,
                    },
                },
            };
            unsafe {
                SendInput(1, &inp, std::mem::size_of::<WinInput>() as c_int);
            }
        }

        fn apply_mouse(&mut self, dx: i16, dy: i16, wheel_y: i8, btns: u8) {
            let mut flags: u32 = 0;
            let mut data: u32 = 0;
            if dx != 0 || dy != 0 {
                flags |= MOUSEEVENTF_MOVE;
            }
            if wheel_y != 0 {
                flags |= MOUSEEVENTF_WHEEL;
                data = ((wheel_y as i32) * 120) as u32;
            }
            let prev = self.last_mouse_btns;
            if (btns & 1) != (prev & 1) {
                flags |= if (btns & 1) != 0 {
                    MOUSEEVENTF_LEFTDOWN
                } else {
                    MOUSEEVENTF_LEFTUP
                };
            }
            if (btns & 2) != (prev & 2) {
                flags |= if (btns & 2) != 0 {
                    MOUSEEVENTF_RIGHTDOWN
                } else {
                    MOUSEEVENTF_RIGHTUP
                };
            }
            if (btns & 4) != (prev & 4) {
                flags |= if (btns & 4) != 0 {
                    MOUSEEVENTF_MIDDLEDOWN
                } else {
                    MOUSEEVENTF_MIDDLEUP
                };
            }
            self.last_mouse_btns = btns;
            if flags != 0 {
                send_mouse(dx as i32, dy as i32, data, flags);
            }
            // The side buttons say which one in `mouse_data`, which the wheel uses too: one input each.
            for (bit, xbutton) in [(8u8, XBUTTON1), (16u8, XBUTTON2)] {
                if (btns & bit) != (prev & bit) {
                    let flag = if (btns & bit) != 0 { MOUSEEVENTF_XDOWN } else { MOUSEEVENTF_XUP };
                    send_mouse(0, 0, xbutton, flag);
                }
            }
        }

        pub fn reset_gamepad(&mut self) {
            if let Some(ref v) = self.vigem {
                v.update(GamepadState::default());
                if let Ok(mut queue) = v.rumble_queue.lock() {
                    queue.clear();
                }
            }
        }

        pub fn reset_kb_mouse(&mut self) {
            self.apply_mouse(0, 0, 0, 0);
            let held: Vec<u16> = self.pressed_keys.drain().collect();
            for code in held {
                self.send_key(code, false);
            }
        }

        pub fn reset_all(&mut self) {
            self.reset_gamepad();
            self.reset_kb_mouse();
        }
    }

    impl Drop for VirtualInput {
        fn drop(&mut self) {
            self.reset_all();
        }
    }

    fn send_mouse(dx: i32, dy: i32, mouse_data: u32, dw_flags: u32) {
        let inp = WinInput {
            type_: INPUT_MOUSE,
            u: InputUnion { mi: MouseInput { dx, dy, mouse_data, dw_flags, time: 0, dw_extra_info: 0 } },
        };
        unsafe {
            SendInput(1, &inp, std::mem::size_of::<WinInput>() as c_int);
        }
    }
}

/// Key presses and releases that bring `pressed` in line with what the client says is held.
fn key_corrections(pressed: &HashSet<u16>, held: &HeldInput) -> Vec<(u16, bool)> {
    let released = pressed.iter().filter(|&&code| held.keys().all(|k| k != code)).map(|&code| (code, false));
    released.chain(held.keys().filter(|code| !pressed.contains(code)).map(|code| (code, true))).collect()
}

#[cfg(target_os = "linux")]
pub use linux_impl::VirtualInput;
#[cfg(target_os = "windows")]
pub use windows_impl::VirtualInput;

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use streamdeck_proto::packet::InputEvent;

    fn click(buttons: u8) -> InputEvent {
        InputEvent::Mouse { dx: 0, dy: 0, wheel_y: 0, buttons, at: None }
    }

    const EV_KEY: u16 = 1;
    const EV_REL: u16 = 2;
    const EV_ABS: u16 = 3;
    const SYN: (u16, u16, i32) = (0, 0, 0);

    #[test]
    fn a_lost_release_does_not_leave_the_button_down() {
        const LEFT: u16 = 0x110;
        let (mut input, mut all_events) = VirtualInput::recording();
        let mut events = move || -> Vec<(u16, i32)> {
            all_events().into_iter().filter(|e| e.0 == EV_KEY).map(|(_, code, value)| (code, value)).collect()
        };
        let mut held = HeldInput::default();
        input.apply(click(1)).unwrap();
        input.apply(InputEvent::Key { linux_keycode: 30, pressed: true }).unwrap();
        assert_eq!(events(), [(LEFT, 1), (30, 1)]);
        // Both are still held: nothing to do.
        held.mouse_buttons = 1;
        held.set_key(30, true);
        input.apply(InputEvent::Held(held)).unwrap();
        assert_eq!(events(), []);
        // Both were let go, and neither message arrived.
        input.apply(InputEvent::Held(HeldInput::default())).unwrap();
        assert_eq!(events(), [(LEFT, 0), (30, 0)]);
        // The late original changes nothing any more, nor does letting go of everything.
        input.apply(click(0)).unwrap();
        input.reset_all();
        assert_eq!(events(), []);
        // A lost press is made up for as well.
        input.apply(InputEvent::Held(held)).unwrap();
        assert_eq!(events(), [(LEFT, 1), (30, 1)]);
        input.reset_all();
        assert_eq!(events(), [(LEFT, 0), (30, 0)]);
    }

    #[test]
    fn the_side_buttons_press_release_and_are_never_left_down() {
        const SIDE: u16 = 0x113;
        const EXTRA: u16 = 0x114;
        let (mut input, mut all_events) = VirtualInput::recording();
        let mut events = move || -> Vec<(u16, i32)> {
            all_events().into_iter().filter(|e| e.0 == EV_KEY).map(|(_, code, value)| (code, value)).collect()
        };
        let held = |mouse_buttons| {
            let mut held = HeldInput::default();
            held.mouse_buttons = mouse_buttons;
            InputEvent::Held(held)
        };
        input.apply(click(8)).unwrap();
        assert_eq!(events(), [(SIDE, 1)]);
        input.apply(click(8 | 16)).unwrap();
        assert_eq!(events(), [(EXTRA, 1)]);
        input.apply(click(16)).unwrap();
        assert_eq!(events(), [(SIDE, 0)]);
        input.apply(click(0)).unwrap();
        assert_eq!(events(), [(EXTRA, 0)]);
        // Both held with the left button, and the releases lost: the held state lets them go.
        input.apply(click(1 | 8 | 16)).unwrap();
        assert_eq!(events(), [(0x110, 1), (SIDE, 1), (EXTRA, 1)]);
        input.apply(held(1)).unwrap();
        assert_eq!(events(), [(SIDE, 0), (EXTRA, 0)]);
        // A lost press is made up for, and letting go of everything releases them.
        input.apply(held(8 | 16)).unwrap();
        assert_eq!(events(), [(0x110, 0), (SIDE, 1), (EXTRA, 1)]);
        input.reset_all();
        assert_eq!(events(), [(SIDE, 0), (EXTRA, 0)]);
        input.reset_all();
        assert_eq!(events(), []);
    }

    #[test]
    fn keys_that_act_on_the_pc_itself_never_reach_it() {
        const POWER: u16 = 116;
        const RFKILL: u16 = 247;
        let (mut input, mut all_events) = VirtualInput::recording();
        let mut events = move || -> Vec<(u16, i32)> {
            all_events().into_iter().filter(|e| e.0 == EV_KEY).map(|(_, code, value)| (code, value)).collect()
        };
        for code in [POWER, 142, 143, 205, 236, 237, 238, 239, 246, RFKILL, 0, 249, 0x164] {
            input.apply(InputEvent::Key { linux_keycode: code, pressed: true }).unwrap();
            input.apply(InputEvent::Key { linux_keycode: code, pressed: false }).unwrap();
            assert_eq!(events(), [], "key {code}");
        }
        // Ctrl+Alt+Del and the rest of the desktop's shortcuts, the screen lock among them, go through.
        for code in [29, 56, 111, 152] {
            input.apply(InputEvent::Key { linux_keycode: code, pressed: true }).unwrap();
        }
        assert_eq!(events(), [(29, 1), (56, 1), (111, 1), (152, 1)]);
        // A snapshot with a refused key among the held ones corrects only the others, and does so once.
        let mut held = HeldInput::default();
        for code in [29, 56, 111, 152, POWER, 30] {
            held.set_key(code, true);
        }
        input.apply(InputEvent::Held(held)).unwrap();
        assert_eq!(events(), [(30, 1)]);
        assert_eq!(linux_impl::allowed_corrections(&HashSet::from([29, 56, 111, 152, 30]), &held, |_| false), []);
        input.reset_all();
        let mut released = events();
        released.sort_unstable();
        assert_eq!(released, [(29, 0), (30, 0), (56, 0), (111, 0), (152, 0)]);
    }

    #[test]
    fn print_screen_goes_only_without_alt() {
        const SYSRQ: u16 = 99;
        let (mut input, mut all_events) = VirtualInput::recording();
        let mut events = move || -> Vec<(u16, i32)> {
            all_events().into_iter().filter(|e| e.0 == EV_KEY).map(|(_, code, value)| (code, value)).collect()
        };
        let key = |linux_keycode, pressed| InputEvent::Key { linux_keycode, pressed };
        // On its own it is a screenshot.
        input.apply(key(SYSRQ, true)).unwrap();
        input.apply(key(SYSRQ, false)).unwrap();
        assert_eq!(events(), [(SYSRQ, 1), (SYSRQ, 0)]);
        // Under either Alt it would be the kernel's SysRq: neither the press nor its release goes, nor the B after it.
        for alt in [56, 100] {
            input.apply(key(alt, true)).unwrap();
            input.apply(key(SYSRQ, true)).unwrap();
            input.apply(key(48, true)).unwrap();
            input.apply(key(48, false)).unwrap();
            input.apply(key(SYSRQ, false)).unwrap();
            input.apply(key(alt, false)).unwrap();
            assert_eq!(events(), [(alt, 1), (48, 1), (48, 0), (alt, 0)], "alt {alt}");
        }
        // Alt pressed while PrintScreen is down does not start SysRq, so both go and both are let go.
        input.apply(key(SYSRQ, true)).unwrap();
        input.apply(key(56, true)).unwrap();
        input.apply(key(SYSRQ, false)).unwrap();
        input.apply(key(56, false)).unwrap();
        assert_eq!(events(), [(SYSRQ, 1), (56, 1), (SYSRQ, 0), (56, 0)]);
        // A snapshot holding Alt and PrintScreen in that order presses only Alt, and then stays quiet.
        let mut held = HeldInput::default();
        held.set_key(56, true);
        held.set_key(SYSRQ, true);
        input.apply(InputEvent::Held(held)).unwrap();
        assert_eq!(events(), [(56, 1)]);
        assert_eq!(linux_impl::allowed_corrections(&HashSet::from([56]), &held, |_| false), []);
        input.apply(InputEvent::Held(HeldInput::default())).unwrap();
        assert_eq!(events(), [(56, 0)]);
        // In the other order PrintScreen comes first, which is safe as above.
        let mut held = HeldInput::default();
        held.set_key(SYSRQ, true);
        held.set_key(56, true);
        input.apply(InputEvent::Held(held)).unwrap();
        assert_eq!(events(), [(SYSRQ, 1), (56, 1)]);
        input.apply(InputEvent::Held(HeldInput::default())).unwrap();
        // Releases come in the order of a set: either order is safe.
        let mut released = events();
        released.sort();
        assert_eq!(released, [(56, 0), (SYSRQ, 0)]);
    }

    #[test]
    fn rumble_follows_live_changes_repeats_and_stops() {
        use std::time::{Duration, Instant};
        let t0 = Instant::now();
        let mut r = linux_impl::RumbleTracker::default();
        // Uploading alone plays nothing.
        assert_eq!(r.upload(0, 1000, 2000, 200, t0), None);
        assert_eq!(r.upload(1, 500, 0, 300, t0), None);
        // Played three times: three times as long. A huge count saturates instead of wrapping.
        assert_eq!(r.play(0, 3, t0), Some((1000, 2000, 600)));
        assert_eq!(r.play(0, i32::MAX, t0), Some((1000, 2000, u16::MAX)));
        // Changing the effect that plays reaches the Deck at once; changing another one does not.
        assert_eq!(r.upload(0, 4000, 100, 200, t0), Some((4000, 100, 200)));
        assert_eq!(r.upload(1, 9, 9, 300, t0), None);
        // Stopping an effect that does not play leaves the one that does; stopping that one stops the Deck.
        assert_eq!(r.play(1, 0, t0), None);
        assert_eq!(r.play(0, 0, t0), Some((0, 0, 0)));
        // A finite effect needs no renewal, and nothing plays after a stop.
        assert_eq!(r.play(1, 1, t0), Some((9, 9, 300)));
        assert_eq!(r.keepalive(t0 + Duration::from_secs(5)), None);
        // Erasing the effect that plays stops the Deck; erasing another one, or an unknown one, does not.
        assert_eq!(r.erase(0), None);
        assert_eq!(r.erase(1), Some((0, 0, 0)));
        assert_eq!(r.erase(7), None);
        assert_eq!(r.play(1, 1, t0), None, "erased effects play no more");
        assert_eq!(r.play(7, 1, t0), None, "nor do unknown ones");
    }

    #[test]
    fn rumble_without_an_end_is_renewed_until_it_stops() {
        use std::time::{Duration, Instant};
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut r = linux_impl::RumbleTracker::default();
        assert_eq!(r.upload(2, 3000, 6000, 0, t0), None);
        // However often it is played, the Deck gets it in pieces of 1.5 s.
        assert_eq!(r.play(2, 5, t0), Some((3000, 6000, 1500)));
        assert_eq!(r.keepalive(ms(899)), None, "not due yet");
        assert_eq!(r.keepalive(ms(900)), Some((3000, 6000, 1500)));
        assert_eq!(r.keepalive(ms(1000)), None, "renewed only once per period");
        assert_eq!(r.keepalive(ms(1800)), Some((3000, 6000, 1500)));
        // A live change counts as a renewal, and the renewals carry the new strength.
        assert_eq!(r.upload(2, 100, 200, 0, ms(2000)), Some((100, 200, 1500)));
        assert_eq!(r.keepalive(ms(2700)), None);
        assert_eq!(r.keepalive(ms(2900)), Some((100, 200, 1500)));
        // Silent: nothing to renew.
        assert_eq!(r.upload(2, 0, 0, 0, ms(3000)), Some((0, 0, 1500)));
        assert_eq!(r.keepalive(ms(9000)), None);
        // Stopped, or the stream ended: no renewal either.
        assert_eq!(r.upload(2, 3000, 6000, 0, ms(9000)), Some((3000, 6000, 1500)));
        assert_eq!(r.play(2, 0, ms(9000)), Some((0, 0, 0)));
        assert_eq!(r.keepalive(ms(20_000)), None);
        assert_eq!(r.play(2, 1, ms(20_000)), Some((3000, 6000, 1500)));
        r.reset();
        assert_eq!(r.keepalive(ms(30_000)), None);
        assert_eq!(r.upload(2, 1, 1, 0, ms(30_000)), None, "after a reset nothing plays to change");
        // The effect itself survives the reset: the game can play it again.
        assert_eq!(r.play(2, 1, ms(30_000)), Some((1, 1, 1500)));
    }

    /// Where KWin puts a value of the absolute axes: spread over the whole desktop, measured on this PC.
    fn on_desktop(value: i32, desktop_len: i32) -> i32 {
        (f64::from(value) * f64::from(desktop_len) / f64::from(PointerArea::AXIS_MAX + 1)).round() as i32
    }

    #[test]
    fn a_point_in_the_picture_lands_on_the_streamed_monitor() {
        // This PC: three monitors side by side, the streamed one in the middle.
        let area = PointerArea::full_frame([1920, 0, 1920, 1080], [0, 0, 5760, 1080]);
        let land = |at| {
            let (x, y) = area.axes(at);
            (on_desktop(x, 5760), on_desktop(y, 1080))
        };
        assert_eq!(land((0, 0)), (1920, 0));
        assert_eq!(land((32768, 32768)), (2880, 540));
        assert_eq!(land((65535, 65535)), (3839, 1079));
        // One monitor: the picture is the desktop.
        let (x, y) = PointerArea::default().axes((0, 65535));
        assert_eq!((on_desktop(x, 1 << 16), on_desktop(y, 1 << 16)), (0, 65535));
        // Monitors left of or above the desktop's origin, and a fractional scale (2560x1440 at 150%).
        let area = PointerArea::full_frame([-1707, -200, 1707, 960], [-1707, -200, 3627, 1280]);
        let (x, y) = area.axes((65535, 65535));
        assert_eq!((on_desktop(x, 3627), on_desktop(y, 1280)), (1706, 959));
    }

    #[test]
    fn a_point_in_a_letterboxed_or_pillarboxed_window_lands_inside_the_window() {
        // 4:3 window (800x600) centered at (200, 100) on a 1920x1080 desktop, streamed in 16:9 (1920x1080).
        // Scaled width is 1440/1920 = 0.75, leaving 0.125 black bar on left and right.
        let pillar = PointerArea::for_window([200, 100, 800, 600], [0, 0, 1920, 1080], (1920, 1080));
        let land_p = |at| {
            let (x, y) = pillar.axes(at);
            (on_desktop(x, 1920), on_desktop(y, 1080))
        };
        assert_eq!(land_p((0, 32768)), (200, 400), "left bar clamps to left window edge");
        assert_eq!(land_p((8192, 0)), (200, 100), "exact left edge of 4:3 picture");
        assert_eq!(land_p((32768, 32768)), (600, 400), "center of window");
        assert_eq!(land_p((57343, 65535)), (999, 699), "exact right/bottom edge of 4:3 picture");
        assert_eq!(land_p((65535, 32768)), (999, 400), "right bar clamps to right window edge");

        // 16:9 window (1280x720) on a 16:10 stream (1280x800): 40px top/bottom bars (v_span = 0.9, v0 = 0.05).
        let letter = PointerArea::for_window([100, 50, 1280, 720], [0, 0, 1920, 1080], (1280, 800));
        let land_l = |at| {
            let (x, y) = letter.axes(at);
            (on_desktop(x, 1920), on_desktop(y, 1080))
        };
        assert_eq!(land_l((32768, 0)), (740, 50), "top bar clamps to top edge");
        assert_eq!(land_l((32768, 32768)), (740, 410), "center of 16:9 window");
        assert_eq!(land_l((32768, 65535)), (740, 769), "bottom bar clamps to bottom edge");
    }

    #[test]
    fn a_touch_moves_the_pointer_before_it_clicks() {
        let (mut input, mut events) = VirtualInput::recording();
        input.set_pointer_area(PointerArea::full_frame([1920, 0, 1920, 1080], [0, 0, 5760, 1080]));
        let touch = |buttons, at| InputEvent::Mouse { dx: 40, dy: -2, wheel_y: 0, buttons, at: Some(at) };
        input.apply(touch(1, (32768, 32768))).unwrap();
        let evs = events();
        let (x, y) = (evs[2].2, evs[3].2);
        assert_eq!((on_desktop(x, 5760), on_desktop(y, 1080)), (2880, 540));
        // Motion first and the position last in one report, then the click in the next.
        assert_eq!(evs, [(EV_REL, 0, 40), (EV_REL, 1, -2), (EV_ABS, 0, x), (EV_ABS, 1, y), SYN, (EV_KEY, 0x110, 1), SYN]);
        // A second tap on the same spot still sends the position, which the kernel would drop if unchanged.
        input.apply(InputEvent::Mouse { dx: 0, dy: 0, wheel_y: 0, buttons: 0, at: Some((32768, 32768)) }).unwrap();
        assert_eq!(events(), [(EV_ABS, 0, x ^ 1), (EV_ABS, 1, y ^ 1), SYN, (EV_KEY, 0x110, 0), SYN]);
        // Without a position (an older Deck, or the buttons repeated), nothing but relative motion.
        input.apply(InputEvent::Mouse { dx: 5, dy: 0, wheel_y: 1, buttons: 0, at: None }).unwrap();
        assert_eq!(events(), [(EV_REL, 0, 5), (EV_REL, 8, 1), SYN]);
    }

    /// Where KWin has the pointer, asked through a one-off KWin script whose output goes to the journal.
    fn kwin_cursor() -> Option<(i32, i32)> {
        use std::process::Command;
        let tag = format!("dscursor{}", std::process::id());
        let script = std::env::temp_dir().join(format!("{tag}.js"));
        std::fs::write(&script, format!("print('{tag} ' + workspace.cursorPos.x + ' ' + workspace.cursorPos.y);")).ok()?;
        let since = String::from_utf8(Command::new("date").arg("+%F %T").output().ok()?.stdout).ok()?;
        let qdbus = |args: &[&str]| Command::new("qdbus6").args(["org.kde.KWin"]).args(args).output().ok();
        let id = String::from_utf8(qdbus(&["/Scripting", "org.kde.kwin.Scripting.loadScript", script.to_str()?, &tag])?.stdout).ok()?;
        qdbus(&[&format!("/Scripting/Script{}", id.trim()), "org.kde.kwin.Script.run"])?;
        std::thread::sleep(std::time::Duration::from_millis(300));
        qdbus(&["/Scripting", "org.kde.kwin.Scripting.unloadScript", &tag])?;
        let _ = std::fs::remove_file(&script);
        let journal = Command::new("journalctl").args(["--user", "-o", "cat", "--since", since.trim()]).output().ok()?;
        let line = String::from_utf8_lossy(&journal.stdout).lines().rev().find_map(|l| l.split_once(&tag).map(|(_, rest)| rest.to_owned()))?;
        let mut xy = line.split_whitespace().map(|v| v.parse::<f64>().ok().map(|v| v as i32));
        Some((xy.next()??, xy.next()??))
    }

    /// Moves this PC's pointer (no clicks) and checks where KWin put it. Needs KWin, /dev/uinput, and nobody using the
    /// PC: run with `cargo test -p streamdeck-host -- --ignored --test-threads=1 positions_land_on_this_desktop`.
    #[test]
    #[ignore]
    fn positions_land_on_this_desktop() {
        let name = std::env::var("STREAMDECK_MONITOR").unwrap_or_else(|_| "DP-2".into());
        let (monitor, desktop) = crate::kwin_capture::desktop_layout(&name).expect("monitor layout from KWin");
        let before = kwin_cursor().expect("cursor position from KWin");
        let mut input = VirtualInput::new().unwrap();
        input.set_pointer_area(PointerArea::full_frame(monitor, desktop));
        std::thread::sleep(std::time::Duration::from_millis(1500)); // until the compositor has the new devices
        fn place(input: &mut VirtualInput, dx: i16, at: (u16, u16)) -> (i32, i32) {
            input.apply(InputEvent::Mouse { dx, dy: 0, wheel_y: 0, buttons: 0, at: Some(at) }).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(150));
            kwin_cursor().unwrap()
        }
        let centre = (monitor[0] + monitor[2] / 2, monitor[1] + monitor[3] / 2);
        let results = [
            (place(&mut input, 0, (32768, 32768)), centre),
            (place(&mut input, 300, (16384, 16384)), (monitor[0] + monitor[2] / 4, monitor[1] + monitor[3] / 4)),
            (place(&mut input, 0, (65535, 65535)), (monitor[0] + monitor[2] - 1, monitor[1] + monitor[3] - 1)),
            // The same spot again, after the pointer moved: still lands there.
            (place(&mut input, -500, (65535, 65535)), (monitor[0] + monitor[2] - 1, monitor[1] + monitor[3] - 1)),
        ];
        // Put the pointer back where it was.
        let back = (
            ((before.0 - desktop[0]) as f64 + 0.5) * 65536.0 / desktop[2] as f64,
            ((before.1 - desktop[1]) as f64 + 0.5) * 65536.0 / desktop[3] as f64,
        );
        input.set_pointer_area(PointerArea::default());
        place(&mut input, 0, (back.0 as u16, back.1 as u16));
        println!("{name} {monitor:?} of {desktop:?}: {results:?}, pointer back at {:?} (was {before:?})", kwin_cursor());
        for (got, want) in results {
            assert_eq!(got, want);
        }
    }
}
