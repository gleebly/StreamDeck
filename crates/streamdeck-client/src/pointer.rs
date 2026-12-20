//! The Deck's pointer, as the PC is told about it.
//!
//! Motion alone is not enough: the PC adds its own acceleration, so a touch, which jumps the pointer to the finger,
//! moved the PC's pointer somewhere else entirely. Every message therefore also says where the pointer is in the
//! picture, and the PC puts its pointer there. The motion still goes along for games that hold on to the mouse.

use streamdeck_proto::packet::InputEvent;
use sdl2::mouse::MouseButton;

/// The `which` of mouse events SDL makes up from touches: `SDL_TOUCH_MOUSEID` in `SDL_touch.h`, a macro the sdl2 crate
/// does not export.
pub const TOUCH_MOUSE_ID: u32 = u32::MAX;

/// How the Deck's mouse reaches the PC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MouseMode {
    /// Motion plus where the pointer is in the picture: the desktop, and touches landing under the finger.
    #[default]
    Absolute,
    /// Motion alone, with the Deck's pointer held in the window: games that turn the camera with the mouse, which
    /// stop turning at the window's edge otherwise and fight a position that keeps putting the pointer back.
    Relative,
}

impl MouseMode {
    pub fn toggle(self) -> Self {
        match self {
            Self::Absolute => Self::Relative,
            Self::Relative => Self::Absolute,
        }
    }
}

#[derive(Default)]
pub struct Pointer {
    dx: i32,
    dy: i32,
    at: Option<(u16, u16)>,
    unsent: bool,
}

impl Pointer {
    pub fn moved(&mut self, dx: i32, dy: i32) {
        self.dx = self.dx.saturating_add(dx);
        self.dy = self.dy.saturating_add(dy);
    }

    /// The pointer is at `(x, y)` in the window, and the picture fills `picture` there (x, y, width, height).
    pub fn place(&mut self, x: i32, y: i32, picture: Option<(i32, i32, u32, u32)>) {
        if let Some(rect) = picture {
            let at = picture_point(x, y, rect);
            self.unsent |= self.at != Some(at);
            self.at = Some(at);
        }
    }

    pub fn at(&self) -> Option<(u16, u16)> {
        self.at
    }

    /// Forgets where the pointer is, so messages carry motion alone; motion not yet sent still goes.
    pub fn clear_position(&mut self) {
        self.at = None;
        self.unsent = false;
    }

    /// Forgets everything not yet sent, and where the pointer is: the window lost the mouse.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// A mouse motion event: the pointer is at `(x, y)` in the window after moving by `(xrel, yrel)`. A touch makes
    /// SDL jump the pointer from wherever it was to the finger, a motion that means nothing and would whip a camera
    /// around, so it is left out; in absolute mode the position still puts the PC's pointer under the finger.
    pub fn on_motion(
        &mut self,
        mode: MouseMode,
        is_touch: bool,
        (x, y): (i32, i32),
        (xrel, yrel): (i32, i32),
        picture: Option<(i32, i32, u32, u32)>,
    ) {
        if !is_touch {
            self.moved(xrel, yrel);
        }
        if mode == MouseMode::Absolute {
            self.place(x, y, picture);
        }
    }

    /// Whether anything happened that the PC has not been told yet.
    pub fn has_news(&self) -> bool {
        self.dx != 0 || self.dy != 0 || self.unsent
    }

    /// The message that tells the PC, with the buttons held and any wheel turn.
    pub fn message(&mut self, wheel_y: i8, buttons: u8) -> InputEvent {
        let clamp = |d: i32| d.clamp(i16::MIN.into(), i16::MAX.into()) as i16;
        let event = InputEvent::Mouse { dx: clamp(self.dx), dy: clamp(self.dy), wheel_y, buttons, at: self.at };
        (self.dx, self.dy, self.unsent) = (0, 0, false);
        event
    }
}

/// The bit for `button` in `InputEvent::Mouse::buttons`: left, right, middle, then the two side buttons.
pub fn mouse_button_bit(button: MouseButton) -> Option<u8> {
    match button {
        MouseButton::Left => Some(1),
        MouseButton::Right => Some(2),
        MouseButton::Middle => Some(4),
        MouseButton::X1 => Some(8),
        MouseButton::X2 => Some(16),
        MouseButton::Unknown => None,
    }
}

/// A wheel turn as the PC is told it: away from the user is up whichever way the Deck's settings flip it.
pub fn normalize_wheel_y(y: i32, flipped: bool) -> i8 {
    let y = if flipped { y.saturating_neg() } else { y };
    y.clamp(-127, 127) as i8
}

/// Whether a wheel turn should also say where the pointer is. Only in absolute mode, and not from SDL's (0, 0) before
/// the pointer has ever moved, which would throw the PC's pointer into the corner.
pub fn should_place_wheel(mode: MouseMode, mouse_x: i32, mouse_y: i32, has_position: bool) -> bool {
    mode == MouseMode::Absolute && (mouse_x != 0 || mouse_y != 0 || has_position)
}

/// The point in the picture under the window pixel `(x, y)`, from 0 to 65535 across and down. The black bars around
/// the picture count as its nearest edge.
pub fn picture_point(x: i32, y: i32, (left, top, width, height): (i32, i32, u32, u32)) -> (u16, u16) {
    let axis = |pos: i32, start: i32, len: u32| {
        let len = f64::from(len.max(1));
        let middle = f64::from(pos - start) + 0.5;
        (middle * 65536.0 / len).floor().clamp(0.0, 65535.0) as u16
    };
    (axis(x, left, width), axis(y, top, height))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The PC's pixel for a point in the picture, as the host works it out.
    fn on_pc(at: u16, pc_len: u32) -> u32 {
        (u32::from(at) * pc_len) >> 16
    }

    #[test]
    fn a_touch_on_the_deck_means_the_same_spot_on_the_pc() {
        // 1920x1080 from the PC in the Deck's 1280x800 window: bars of 40 above and below.
        let picture = (0, 40, 1280, 720);
        let pc = |x, y| {
            let (px, py) = picture_point(x, y, picture);
            (on_pc(px, 1920), on_pc(py, 1080))
        };
        assert_eq!(pc(640, 400), (960, 540));
        assert_eq!(pc(0, 40), (0, 0));
        assert_eq!(pc(1279, 759), (1919, 1079));
        // In the bars: the nearest edge of the picture.
        assert_eq!(pc(100, 5), (150, 0));
        assert_eq!(pc(100, 790), (150, 1079));
    }

    #[test]
    fn motion_and_position_go_out_together_and_once() {
        let mut pointer = Pointer::default();
        assert!(!pointer.has_news());
        // No picture yet: motion only.
        pointer.moved(3, -2);
        pointer.place(10, 10, None);
        assert_eq!(pointer.message(0, 0), InputEvent::Mouse { dx: 3, dy: -2, wheel_y: 0, buttons: 0, at: None });
        assert!(!pointer.has_news());
        // A touch: the pointer jumps without any motion of its own worth mentioning.
        pointer.place(640, 400, Some((0, 40, 1280, 720)));
        assert!(pointer.has_news());
        let at = pointer.at();
        assert_eq!(pointer.message(0, 1), InputEvent::Mouse { dx: 0, dy: 0, wheel_y: 0, buttons: 1, at });
        // Lifting the finger in the same place repeats the position, so the release lands there too.
        pointer.place(640, 400, Some((0, 40, 1280, 720)));
        assert!(!pointer.has_news());
        assert_eq!(pointer.message(0, 0), InputEvent::Mouse { dx: 0, dy: 0, wheel_y: 0, buttons: 0, at });
        // Huge jumps fit the message.
        pointer.moved(100_000, -100_000);
        let InputEvent::Mouse { dx, dy, .. } = pointer.message(0, 0) else { unreachable!() };
        assert_eq!((dx, dy), (i16::MAX, i16::MIN));
    }

    const PICTURE: (i32, i32, u32, u32) = (0, 40, 1280, 720);

    #[test]
    fn absolute_mode_sends_motion_and_position() {
        let mut pointer = Pointer::default();
        pointer.on_motion(MouseMode::Absolute, false, (640, 400), (5, -3), Some(PICTURE));
        let at = Some(picture_point(640, 400, PICTURE));
        assert_eq!(pointer.at(), at);
        assert_eq!(pointer.message(0, 0), InputEvent::Mouse { dx: 5, dy: -3, wheel_y: 0, buttons: 0, at });
    }

    #[test]
    fn relative_mode_sends_motion_alone() {
        let mut pointer = Pointer::default();
        pointer.on_motion(MouseMode::Relative, false, (640, 400), (7, 2), Some(PICTURE));
        assert_eq!(pointer.at(), None);
        assert_eq!(pointer.message(0, 0), InputEvent::Mouse { dx: 7, dy: 2, wheel_y: 0, buttons: 0, at: None });
        // A pointer stuck at the window's edge still turns the camera: SDL keeps reporting motion.
        pointer.on_motion(MouseMode::Relative, false, (1279, 400), (40, 0), Some(PICTURE));
        assert_eq!(pointer.message(0, 0), InputEvent::Mouse { dx: 40, dy: 0, wheel_y: 0, buttons: 0, at: None });
    }

    #[test]
    fn a_touch_jump_is_not_motion() {
        // Absolute: the PC's pointer goes under the finger, without the jump as motion.
        let mut pointer = Pointer::default();
        pointer.on_motion(MouseMode::Absolute, true, (1000, 700), (900, 650), Some(PICTURE));
        let at = Some(picture_point(1000, 700, PICTURE));
        assert_eq!(pointer.message(0, 0), InputEvent::Mouse { dx: 0, dy: 0, wheel_y: 0, buttons: 0, at });
        // Relative: nothing at all.
        let mut pointer = Pointer::default();
        pointer.on_motion(MouseMode::Relative, true, (1000, 700), (900, 650), Some(PICTURE));
        assert!(!pointer.has_news());
        assert_eq!(pointer.at(), None);
    }

    #[test]
    fn clearing_the_position_keeps_pending_motion_and_reset_drops_everything() {
        let mut pointer = Pointer::default();
        pointer.on_motion(MouseMode::Absolute, false, (640, 400), (3, 4), Some(PICTURE));
        pointer.clear_position();
        assert_eq!(pointer.at(), None);
        assert!(pointer.has_news(), "the motion is still owed");
        assert_eq!(pointer.message(0, 0), InputEvent::Mouse { dx: 3, dy: 4, wheel_y: 0, buttons: 0, at: None });
        // A position alone, cleared, leaves nothing to send.
        pointer.place(10, 50, Some(PICTURE));
        pointer.clear_position();
        assert!(!pointer.has_news());

        pointer.on_motion(MouseMode::Absolute, false, (640, 400), (3, 4), Some(PICTURE));
        pointer.reset();
        assert!(!pointer.has_news());
        assert_eq!(pointer.at(), None);
        assert_eq!(pointer.message(0, 0), InputEvent::Mouse { dx: 0, dy: 0, wheel_y: 0, buttons: 0, at: None });
    }

    #[test]
    fn mouse_modes_toggle_and_start_absolute() {
        assert_eq!(MouseMode::default(), MouseMode::Absolute);
        assert_eq!(MouseMode::Absolute.toggle(), MouseMode::Relative);
        assert_eq!(MouseMode::Relative.toggle(), MouseMode::Absolute);
    }

    #[test]
    fn every_button_has_its_own_bit() {
        let bits: Vec<_> = [MouseButton::Left, MouseButton::Right, MouseButton::Middle, MouseButton::X1, MouseButton::X2]
            .into_iter()
            .map(mouse_button_bit)
            .collect();
        assert_eq!(bits, [Some(1), Some(2), Some(4), Some(8), Some(16)]);
        assert_eq!(mouse_button_bit(MouseButton::Unknown), None);
    }

    #[test]
    fn wheel_turns_fit_and_follow_the_flip() {
        assert_eq!(normalize_wheel_y(0, false), 0);
        assert_eq!(normalize_wheel_y(0, true), 0);
        assert_eq!(normalize_wheel_y(1, false), 1);
        assert_eq!(normalize_wheel_y(1, true), -1);
        assert_eq!(normalize_wheel_y(-3, true), 3);
        assert_eq!(normalize_wheel_y(127, false), 127);
        assert_eq!(normalize_wheel_y(128, false), 127);
        assert_eq!(normalize_wheel_y(-128, false), -127);
        assert_eq!(normalize_wheel_y(i32::MAX, false), 127);
        assert_eq!(normalize_wheel_y(i32::MAX, true), -127);
        assert_eq!(normalize_wheel_y(i32::MIN, false), -127);
        assert_eq!(normalize_wheel_y(i32::MIN, true), 127);
    }

    #[test]
    fn the_wheel_places_the_pointer_only_where_it_really_is() {
        assert!(should_place_wheel(MouseMode::Absolute, 100, 0, false));
        assert!(should_place_wheel(MouseMode::Absolute, 0, 100, false));
        assert!(should_place_wheel(MouseMode::Absolute, 0, 0, true), "the pointer really is in the corner");
        assert!(!should_place_wheel(MouseMode::Absolute, 0, 0, false), "never moved: SDL's (0, 0) means nothing");
        assert!(!should_place_wheel(MouseMode::Relative, 100, 100, true));
        assert!(!should_place_wheel(MouseMode::Relative, 0, 0, false));
    }
}
