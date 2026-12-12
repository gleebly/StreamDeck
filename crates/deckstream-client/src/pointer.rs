//! The Deck's pointer, as the PC is told about it.
//!
//! Motion alone is not enough: the PC adds its own acceleration, so a touch, which jumps the pointer to the finger,
//! moved the PC's pointer somewhere else entirely. Every message therefore also says where the pointer is in the
//! picture, and the PC puts its pointer there. The motion still goes along for games that hold on to the mouse.

use deckstream_proto::packet::InputEvent;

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
}
