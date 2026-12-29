//! What the browser and the host say over the WebRTC data channels (see `web/app.js`).
//!
//! Browser to host, one message each:
//! - `[0]`: still here (sent every 250 ms when nothing else is).
//! - `[1, seq: u32 LE, InputEvent]`: the whole state of the gamepad or of what is held on mouse and keyboard. Sent on
//!   the unreliable channel, so it may arrive late or not at all; a newer one replaces it.
//! - `[2, InputEvent]`: a key or mouse change, on the reliable ordered channel.
//! - `[3, BrowserStats]`: what the browser received and showed, once a second on the reliable channel (exactly
//!   `BrowserStats::LEN` bytes, or `BrowserStats::WITH_SOUND_LEN` with the sound's part; see there).
//! - `[4, kbps: u32 LE]`: live bitrate target change from the browser menu (exact length 5).
//! - `[5]`: immediate keyframe request from the browser menu (exact length 1).
//!
//! Host to browser:
//! - `[1, low: u16 LE, high: u16 LE, duration ms: u16 LE]`, rumble; `(0, 0, 0)` stops it.
//! - `[2, applied_kbps: u32 LE, max_kbps: u32 LE]`, active bitrate status.
//! - `[3, rtt_ms_x10: u16 LE, loss_permille: u16 LE, pressure: u8]`, current link telemetry.
//!
//! `InputEvent` is the Deck's own encoding (`streamdeck_proto::packet`).

use streamdeck_proto::packet::InputEvent;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserMessage {
    Alive,
    Snapshot { seq: u32, event: InputEvent },
    Event(InputEvent),
    Stats(BrowserStats),
    SetBitrate(u32),
    RequestKeyframe,
}

/// The browser's own view of the picture (its `inbound-rtp` statistics). Counters run from the start of the stream;
/// the host logs their change over each five seconds. All little-endian, after the kind byte:
/// `fps: u16, decoded: u32, dropped: u32, freezes: u32, freeze_ms: u32, decode_ms: u32, buffer_ms: u16, lost: u32`,
/// then optionally the sound's (`SoundStats`): `received: u32, concealed: u32, concealments: u32, stretched: u32,
/// buffer_ms: u16, lost: u32`. Pages from before the sound's part send the picture's alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BrowserStats {
    /// Pictures decoded per second, now.
    pub fps: u16,
    pub decoded: u32,
    /// Decoded but never shown.
    pub dropped: u32,
    /// Times the picture stood still noticeably long (Chrome's freeze count), and for how long in all.
    pub freezes: u32,
    pub freeze_ms: u32,
    /// Time spent decoding, in all.
    pub decode_ms: u32,
    /// How long pictures waited in the jitter buffer lately, on average.
    pub buffer_ms: u16,
    /// RTP packets that never arrived, not even resent.
    pub lost: u32,
    pub sound: Option<SoundStats>,
}

/// The browser's own view of the sound (its audio `inbound-rtp`). Counters run from the start of the stream, in samples
/// as the browser counts them, so only their ratios are used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SoundStats {
    pub received: u32,
    /// Made up by the decoder because the real sound was missing or late: heard as clicks, warble or gaps.
    pub concealed: u32,
    pub concealments: u32,
    /// Added or taken out to grow or shrink the jitter buffer: heard as warble when it is a lot.
    pub stretched: u32,
    /// How long sound waited in the jitter buffer lately, on average.
    pub buffer_ms: u16,
    pub lost: u32,
}

impl BrowserStats {
    pub const LEN: usize = 29;
    pub const WITH_SOUND_LEN: usize = Self::LEN + 22;

    /// Parses the part after the kind byte; it has to be exactly one of the two lengths.
    fn decode(body: &[u8]) -> Option<Self> {
        if body.len() != Self::LEN - 1 && body.len() != Self::WITH_SOUND_LEN - 1 {
            return None;
        }
        let u16_at = |i: usize| Some(u16::from_le_bytes(body.get(i..i + 2)?.try_into().ok()?));
        let u32_at = |i: usize| Some(u32::from_le_bytes(body.get(i..i + 4)?.try_into().ok()?));
        Some(Self {
            fps: u16_at(0)?,
            decoded: u32_at(2)?,
            dropped: u32_at(6)?,
            freezes: u32_at(10)?,
            freeze_ms: u32_at(14)?,
            decode_ms: u32_at(18)?,
            buffer_ms: u16_at(22)?,
            lost: u32_at(24)?,
            sound: match body.len() {
                n if n == Self::WITH_SOUND_LEN - 1 => Some(SoundStats {
                    received: u32_at(28)?,
                    concealed: u32_at(32)?,
                    concealments: u32_at(36)?,
                    stretched: u32_at(40)?,
                    buffer_ms: u16_at(44)?,
                    lost: u32_at(46)?,
                }),
                _ => None,
            },
        })
    }

    #[cfg(test)]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = vec![3];
        out.extend_from_slice(&self.fps.to_le_bytes());
        for v in [self.decoded, self.dropped, self.freezes, self.freeze_ms, self.decode_ms] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&self.buffer_ms.to_le_bytes());
        out.extend_from_slice(&self.lost.to_le_bytes());
        if let Some(sound) = self.sound {
            for v in [sound.received, sound.concealed, sound.concealments, sound.stretched] {
                out.extend_from_slice(&v.to_le_bytes());
            }
            out.extend_from_slice(&sound.buffer_ms.to_le_bytes());
            out.extend_from_slice(&sound.lost.to_le_bytes());
        }
        out
    }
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
        3 => BrowserStats::decode(bytes.get(1..)?).map(BrowserMessage::Stats),
        4 if bytes.len() == 5 => Some(BrowserMessage::SetBitrate(u32::from_le_bytes(bytes.get(1..5)?.try_into().ok()?))),
        5 if bytes.len() == 1 => Some(BrowserMessage::RequestKeyframe),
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

pub fn encode_rate_status(applied_kbps: u32, max_kbps: u32) -> [u8; 9] {
    let mut out = [2u8; 9];
    out[1..5].copy_from_slice(&applied_kbps.to_le_bytes());
    out[5..9].copy_from_slice(&max_kbps.to_le_bytes());
    out
}

pub fn encode_link_telemetry(rtt_ms_x10: u16, loss_permille: u16, pressure: u8) -> [u8; 6] {
    let [rtt_lo, rtt_hi] = rtt_ms_x10.to_le_bytes();
    let [loss_lo, loss_hi] = loss_permille.to_le_bytes();
    [3, rtt_lo, rtt_hi, loss_lo, loss_hi, pressure]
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

    #[test]
    fn link_telemetry_is_six_little_endian_bytes() {
        assert_eq!(encode_link_telemetry(0x1234, 0x0256, 4), [3, 0x34, 0x12, 0x56, 0x02, 4]);
        assert_eq!(encode_link_telemetry(0, 0, 0), [3, 0, 0, 0, 0, 0]);
    }
    use streamdeck_proto::packet::{GamepadState, HeldInput};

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

    /// Bytes app.js's `sendStats` wrote for a known `inbound-rtp` report (framesPerSecond 89.6, 445 decoded, ...).
    #[test]
    fn reads_the_stats_app_js_sends() {
        let bytes: Vec<u8> = (0..29)
            .map(|i| {
                u8::from_str_radix(&"035a00bd0100000200000001000000780000007a0300001f0007000000"[i * 2..i * 2 + 2], 16)
            })
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            parse(&bytes),
            Some(BrowserMessage::Stats(BrowserStats {
                fps: 90,
                decoded: 445,
                dropped: 2,
                freezes: 1,
                freeze_ms: 120,
                decode_ms: 890,
                buffer_ms: 31,
                lost: 7,
                sound: None,
            }))
        );
    }

    /// The same report with sound (481000 samples received, 9600 concealed in 14 events, 2000 + 400 stretched, 40 ms
    /// buffered, 3 lost), as app.js's `sendStats` wrote it under node.
    #[test]
    fn reads_the_sound_stats_app_js_sends() {
        let hex = concat!(
            "035a00bd0100000200000001000000780000007a0300001f0007000000",
            "e8560700802500000e00000060090000280003000000"
        );
        let byte = |i: usize| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16);
        let bytes: Vec<u8> = (0..hex.len() / 2).map(byte).collect::<Result<_, _>>().unwrap();
        let Some(BrowserMessage::Stats(stats)) = parse(&bytes) else { panic!("not parsed") };
        assert_eq!((stats.fps, stats.decoded, stats.lost), (90, 445, 7));
        assert_eq!(
            stats.sound,
            Some(SoundStats {
                received: 481_000,
                concealed: 9_600,
                concealments: 14,
                stretched: 2_400,
                buffer_ms: 40,
                lost: 3
            })
        );
    }

    #[test]
    fn browser_stats_round_trip_and_refuse_wrong_lengths() {
        let stats = BrowserStats {
            fps: 89,
            decoded: 1_000_000,
            dropped: 3,
            freezes: 2,
            freeze_ms: 450,
            decode_ms: u32::MAX,
            buffer_ms: 31,
            lost: 17,
            sound: None,
        };
        let bytes = stats.encode();
        assert_eq!(bytes.len(), BrowserStats::LEN);
        assert_eq!(parse(&bytes), Some(BrowserMessage::Stats(stats)));
        assert_eq!(parse(&bytes[..BrowserStats::LEN - 1]), None, "truncated");
        let mut long = bytes.clone();
        long.push(0);
        assert_eq!(parse(&long), None, "oversized");
        assert_eq!(parse(&[3]), None, "empty body");
        let mut wrong_kind = bytes;
        wrong_kind[0] = 4;
        assert_eq!(parse(&wrong_kind), None);

        let sound = SoundStats {
            received: 4_800_000,
            concealed: 9_600,
            concealments: 12,
            stretched: 480,
            buffer_ms: 42,
            lost: 3,
        };
        let stats = BrowserStats { sound: Some(sound), ..stats };
        let bytes = stats.encode();
        assert_eq!(bytes.len(), BrowserStats::WITH_SOUND_LEN);
        assert_eq!(parse(&bytes), Some(BrowserMessage::Stats(stats)));
        assert_eq!(parse(&bytes[..BrowserStats::WITH_SOUND_LEN - 1]), None, "truncated sound part");
    }

    #[test]
    fn rumble_layout() {
        assert_eq!(encode_rumble(0x0102, 0x0304, 0x0506), [1, 2, 1, 4, 3, 6, 5]);
    }

    #[test]
    fn live_control_and_rate_status_messages() {
        let mut set_rate = vec![4u8];
        set_rate.extend_from_slice(&35_000u32.to_le_bytes());
        assert_eq!(parse(&set_rate), Some(BrowserMessage::SetBitrate(35_000)));
        assert_eq!(parse(&set_rate[..4]), None, "truncated bitrate");
        let mut long_rate = set_rate.clone();
        long_rate.push(0);
        assert_eq!(parse(&long_rate), None, "oversized bitrate");

        assert_eq!(parse(&[5]), Some(BrowserMessage::RequestKeyframe));
        assert_eq!(parse(&[5, 0]), None, "trailing byte on keyframe request");
        assert_eq!(parse(&[9]), None, "unknown kind");

        let status = encode_rate_status(24_500, 35_000);
        assert_eq!(status[0], 2);
        assert_eq!(u32::from_le_bytes(status[1..5].try_into().unwrap()), 24_500);
        assert_eq!(u32::from_le_bytes(status[5..9].try_into().unwrap()), 35_000);
    }
}
