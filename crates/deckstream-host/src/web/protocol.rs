//! What the browser and the host say over the WebRTC data channels (see `web/app.js`).
//!
//! Browser to host, one message each:
//! - `[0]`: still here (sent every 250 ms when nothing else is).
//! - `[1, seq: u32 LE, InputEvent]`: the whole state of the gamepad or of what is held on mouse and keyboard. Sent on
//!   the unreliable channel, so it may arrive late or not at all; a newer one replaces it.
//! - `[2, InputEvent]`: a key or mouse change, on the reliable ordered channel.
//!
//! Host to browser: `[1, low: u16 LE, high: u16 LE, duration ms: u16 LE]`, rumble; `(0, 0, 0)` stops it.
//!
//! `InputEvent` is the Deck's own encoding (`deckstream_proto::packet`).

use deckstream_proto::packet::InputEvent;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserMessage {
    Alive,
    Snapshot { seq: u32, event: InputEvent },
    Event(InputEvent),
}

/// The message in `bytes`, or `None` for anything malformed or of the wrong kind.
pub fn parse(bytes: &[u8]) -> Option<BrowserMessage> {
    match *bytes.first()? {
        0 => Some(BrowserMessage::Alive),
        1 => {
            let seq = u32::from_le_bytes(bytes.get(1..5)?.try_into().ok()?);
            let event = InputEvent::decode(bytes.get(5..)?).ok()?;
            matches!(event, InputEvent::Gamepad(_) | InputEvent::Held(_))
                .then_some(BrowserMessage::Snapshot { seq, event })
        }
        2 => {
            let event = InputEvent::decode(bytes.get(1..)?).ok()?;
            matches!(event, InputEvent::Key { .. } | InputEvent::Mouse { .. }).then_some(BrowserMessage::Event(event))
        }
        _ => None,
    }
}

pub fn encode_rumble(low: u16, high: u16, duration_ms: u16) -> [u8; 7] {
    let mut out = [1u8; 7];
    out[1..3].copy_from_slice(&low.to_le_bytes());
    out[3..5].copy_from_slice(&high.to_le_bytes());
    out[5..7].copy_from_slice(&duration_ms.to_le_bytes());
    out
}

/// Drops a snapshot that an already applied one of its kind has overtaken.
#[derive(Debug, Default)]
pub struct SnapshotFilter {
    gamepad: Option<u32>,
    held: Option<u32>,
}

impl SnapshotFilter {
    pub fn is_current(&mut self, event: &InputEvent, seq: u32) -> bool {
        let last = match event {
            InputEvent::Gamepad(_) => &mut self.gamepad,
            InputEvent::Held(_) => &mut self.held,
            _ => return true,
        };
        if last.is_some_and(|last| (seq.wrapping_sub(last) as i32) <= 0) {
            return false;
        }
        *last = Some(seq);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deckstream_proto::packet::{GamepadState, HeldInput};

    fn snapshot(seq: u32, event: InputEvent) -> Vec<u8> {
        let mut out = vec![1];
        out.extend_from_slice(&seq.to_le_bytes());
        event.encode(&mut out);
        out
    }

    #[test]
    fn reads_what_the_browser_sends() {
        assert_eq!(parse(&[0]), Some(BrowserMessage::Alive));
        let pad = InputEvent::Gamepad(GamepadState { buttons: 3, lx: -5, ly: 7, rx: 1, ry: -1, lt: 9, rt: 255 });
        assert_eq!(parse(&snapshot(42, pad)), Some(BrowserMessage::Snapshot { seq: 42, event: pad }));
        let key = InputEvent::Key { linux_keycode: 30, pressed: true };
        let mut bytes = vec![2];
        key.encode(&mut bytes);
        assert_eq!(parse(&bytes), Some(BrowserMessage::Event(key)));
        let mouse = InputEvent::Mouse { dx: 0, dy: 0, wheel_y: -1, buttons: 1, at: Some((100, 65535)) };
        let mut bytes = vec![2];
        mouse.encode(&mut bytes);
        assert_eq!(parse(&bytes), Some(BrowserMessage::Event(mouse)));
    }

    #[test]
    fn refuses_malformed_and_misplaced_messages() {
        assert_eq!(parse(&[]), None);
        assert_eq!(parse(&[9]), None);
        assert_eq!(parse(&[1, 0, 0]), None, "seq cut short");
        assert_eq!(parse(&[1, 0, 0, 0, 0, 1, 0]), None, "gamepad cut short");
        // A key change as a snapshot could be dropped as out of date: changes travel reliably or not at all.
        let mut bytes = vec![1, 0, 0, 0, 0];
        InputEvent::Key { linux_keycode: 30, pressed: true }.encode(&mut bytes);
        assert_eq!(parse(&bytes), None);
        let mut bytes = vec![2];
        InputEvent::Held(HeldInput::default()).encode(&mut bytes);
        assert_eq!(parse(&bytes), None);
    }

    #[test]
    fn late_snapshots_are_dropped_per_kind() {
        let pad = InputEvent::Gamepad(GamepadState::default());
        let held = InputEvent::Held(HeldInput::default());
        let mut f = SnapshotFilter::default();
        assert!(f.is_current(&pad, 10));
        assert!(!f.is_current(&pad, 9));
        assert!(!f.is_current(&pad, 10));
        assert!(f.is_current(&held, 3), "each kind counts on its own");
        assert!(f.is_current(&pad, 11));
        assert!(f.is_current(&pad, 11u32.wrapping_add(u32::MAX / 4)), "wraps around");
    }

    #[test]
    fn rumble_layout() {
        assert_eq!(encode_rumble(0x0102, 0x0304, 0x0506), [1, 2, 1, 4, 3, 6, 5]);
    }
}
