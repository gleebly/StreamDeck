use crate::PROTOCOL_VERSION;
use crate::crypto::{ensure_len, handshake_tag, verify_handshake_tag};
use anyhow::{Context, Result, bail};

pub const MAGIC: [u8; 2] = *b"SD";
pub const HEADER_LEN: usize = 8; // magic(2) + ver(1) + type(1) + session_id(4)
pub const PING_FLAG_MIGRATE: u8 = 1 << 0;
pub const PONG_FLAG_ROUTE_ACTIVE: u8 = 1 << 0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum VideoCodec {
    Av1 = 1,
    Hevc = 2,
    H264 = 3,
    /// 10-bit HEVC Main10 (P010_10LE) — eliminates 8-bit OLED shadow/sky banding!
    Hevc10 = 4,
}

impl VideoCodec {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            1 => Ok(Self::Av1),
            2 => Ok(Self::Hevc),
            3 => Ok(Self::H264),
            4 => Ok(Self::Hevc10),
            _ => bail!("unknown codec id: {v}"),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Av1 => "AV1",
            Self::Hevc => "HEVC",
            Self::H264 => "H264",
            Self::Hevc10 => "HEVC10",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PacketType {
    Ping = 1,
    Pong = 2,
    Hello = 3,
    Welcome = 4,
    VideoShard = 5,
    AudioFrame = 6,
    InputEncrypted = 7,
    Feedback = 8,
    KeyframeReq = 9,
    Disconnect = 10,
    Nack = 11,
    SetBitrateCap = 12,
    /// RFC-2198-style audio packet carrying current Opus frame + previous Opus frame for 0-extra-packet-rate loss healing!
    AudioFrameRedundant = 13,
    /// Host -> Client hardware Force Feedback / Rumble event (low-freq + high-freq motor magnitudes + duration ms).
    Rumble = 14,
    /// Client -> Host authenticated request for Desktop + installed Steam games sorted by Last Played.
    AppListReq = 15,
    /// Host -> Client chunked response carrying serialized `LauncherAppList`.
    AppListChunk = 16,
    /// Client -> Host authenticated request for a game's cover art JPEG thumbnail.
    CoverArtReq = 17,
    /// Host -> Client chunked JPEG thumbnail payload.
    CoverArtChunk = 18,
    /// Client -> Host authenticated request to launch (or resume) a Steam game (or 0 = Desktop).
    LaunchApp = 19,
    /// Host -> Client acknowledgement for `LaunchApp`.
    LaunchAppAck = 20,
    /// Client -> Host authenticated request to read or change a host setting (browser client, virtual display).
    SettingsReq = 21,
    /// Host -> Client authenticated answer to `SettingsReq`: the settings as they are now.
    SettingsReply = 22,
    /// Client -> Host (unicast or LAN broadcast): is a StreamDeck host here?
    DiscoverReq = 23,
    /// Host -> Client: who this host is and where it can be reached.
    DiscoverReply = 24,
    /// Client -> Host: a new device asks to pair, with its ephemeral X25519 public key.
    PairInit = 25,
    /// Host -> Client: the host's ephemeral key and salt; the PC now shows a six-digit code.
    PairChallenge = 26,
    /// Client -> Host: proof that the client knows the code and shares the X25519 secret.
    PairConfirm = 27,
    /// Host -> Client: the outcome, with the device's new key encrypted under the pairing keys.
    PairResult = 28,
    /// Host -> Client: confirmation of the current bitrate cap and its allowed bounds.
    BitrateCapAck = 29,
    /// Client -> Host: authenticated request for update information.
    UpdateInfoReq = 30,
    /// Host -> Client: authenticated version and OTA download information.
    UpdateInfoReply = 31,
}

impl PacketType {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            1 => Ok(Self::Ping),
            2 => Ok(Self::Pong),
            3 => Ok(Self::Hello),
            4 => Ok(Self::Welcome),
            5 => Ok(Self::VideoShard),
            6 => Ok(Self::AudioFrame),
            7 => Ok(Self::InputEncrypted),
            8 => Ok(Self::Feedback),
            9 => Ok(Self::KeyframeReq),
            10 => Ok(Self::Disconnect),
            11 => Ok(Self::Nack),
            12 => Ok(Self::SetBitrateCap),
            13 => Ok(Self::AudioFrameRedundant),
            14 => Ok(Self::Rumble),
            15 => Ok(Self::AppListReq),
            16 => Ok(Self::AppListChunk),
            17 => Ok(Self::CoverArtReq),
            18 => Ok(Self::CoverArtChunk),
            19 => Ok(Self::LaunchApp),
            20 => Ok(Self::LaunchAppAck),
            21 => Ok(Self::SettingsReq),
            22 => Ok(Self::SettingsReply),
            23 => Ok(Self::DiscoverReq),
            24 => Ok(Self::DiscoverReply),
            25 => Ok(Self::PairInit),
            26 => Ok(Self::PairChallenge),
            27 => Ok(Self::PairConfirm),
            28 => Ok(Self::PairResult),
            29 => Ok(Self::BitrateCapAck),
            30 => Ok(Self::UpdateInfoReq),
            31 => Ok(Self::UpdateInfoReply),
            _ => bail!("unknown packet type: {v}"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct HelloPayload {
    pub width: u16,
    pub height: u16,
    pub fps: u16,
    pub preferred_codec: VideoCodec,
    pub max_bitrate_kbps: u32,
    pub nonce: [u8; 16],
    pub auth_tag: [u8; 16],
}

#[derive(Debug, Clone)]
pub struct WelcomePayload {
    pub session_id: u32,
    pub width: u16,
    pub height: u16,
    pub fps: u16,
    pub codec: VideoCodec,
    pub initial_bitrate_kbps: u32,
    pub nonce: [u8; 16],
    pub auth_tag: [u8; 16],
}

pub const VIDEO_FLAG_KEYFRAME: u8 = 1 << 0;

#[derive(Debug, Clone)]
pub struct VideoShardHeader {
    pub frame_id: u32,
    pub packet_seq: u32,
    pub send_time_us: u32,
    pub frame_len: u32,
    pub shard_idx: u16,
    pub data_shards: u16,
    pub parity_shards: u16,
    pub flags: u8,
}

impl VideoShardHeader {
    pub const LEN: usize = 4 + 4 + 4 + 4 + 2 + 2 + 2 + 1; // 23 bytes
}

#[derive(Debug, Clone, Copy, Default)]
pub struct FeedbackPayload {
    pub latest_packet_seq: u32,
    pub echo_send_time_us: u32,
    pub rtt_us: u32,
    pub delay_delta_us: i32,
    pub recv_bitrate_kbps: u32,
    pub loss_permille: u16,
    pub fec_recovered: u16,
    pub client_fps_x10: u16,
    /// Smallest downlink queueing delay of any packet in this window. `None`: no video packet arrived.
    pub queue_min_us: Option<u32>,
}

impl FeedbackPayload {
    /// Without `queue_min_us`, which older clients do not send.
    const BASE_LEN: usize = 4 + 4 + 4 + 4 + 4 + 2 + 2 + 2;
    pub const LEN: usize = Self::BASE_LEN + 4;
}

/// Bitmask for standard Xbox 360 / Steam Deck gamepad buttons.
pub mod buttons {
    pub const A: u32 = 1 << 0;
    pub const B: u32 = 1 << 1;
    pub const X: u32 = 1 << 2;
    pub const Y: u32 = 1 << 3;
    pub const LB: u32 = 1 << 4;
    pub const RB: u32 = 1 << 5;
    pub const BACK: u32 = 1 << 6;
    pub const START: u32 = 1 << 7;
    pub const GUIDE: u32 = 1 << 8;
    pub const LSTICK: u32 = 1 << 9;
    pub const RSTICK: u32 = 1 << 10;
    pub const DPAD_UP: u32 = 1 << 11;
    pub const DPAD_DOWN: u32 = 1 << 12;
    pub const DPAD_LEFT: u32 = 1 << 13;
    pub const DPAD_RIGHT: u32 = 1 << 14;
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GamepadState {
    pub buttons: u32,
    pub lx: i16,
    pub ly: i16,
    pub rx: i16,
    pub ry: i16,
    pub lt: u8,
    pub rt: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputEvent {
    Gamepad(GamepadState),
    /// Mouse motion, wheel and buttons. `at` is where the Deck's pointer is in the picture, from 0 at the left and
    /// top to 65535 at the right and bottom: a touch has to land where the finger is, which no relative motion can
    /// promise. Builds before December 2026 neither send nor read it.
    Mouse { dx: i16, dy: i16, wheel_y: i8, buttons: u8, at: Option<(u16, u16)> },
    Key { linux_keycode: u16, pressed: bool },
    Held(HeldInput),
}

/// Everything held on mouse and keyboard right now. Repeated several times a second, because a release that got lost
/// would otherwise leave the host's mouse button down for good, and with it the real mouse unusable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HeldInput {
    pub mouse_buttons: u8,
    /// Linux key codes; 0 is no key.
    keys: [u16; Self::MAX_KEYS],
}

impl HeldInput {
    pub const MAX_KEYS: usize = 12;

    pub fn keys(&self) -> impl Iterator<Item = u16> + '_ {
        self.keys.iter().copied().filter(|&k| k != 0)
    }

    pub fn set_key(&mut self, code: u16, pressed: bool) {
        if let Some(slot) = self.keys.iter_mut().find(|k| **k == code) {
            *slot = if pressed { code } else { 0 };
        } else if pressed && let Some(free) = self.keys.iter_mut().find(|k| **k == 0) {
            *free = code;
        }
    }
}

impl InputEvent {
    pub fn encode(&self, out: &mut Vec<u8>) {
        match *self {
            Self::Gamepad(g) => {
                out.push(1);
                out.extend_from_slice(&g.buttons.to_le_bytes());
                out.extend_from_slice(&g.lx.to_le_bytes());
                out.extend_from_slice(&g.ly.to_le_bytes());
                out.extend_from_slice(&g.rx.to_le_bytes());
                out.extend_from_slice(&g.ry.to_le_bytes());
                out.push(g.lt);
                out.push(g.rt);
            }
            Self::Mouse { dx, dy, wheel_y, buttons, at } => {
                out.push(2);
                out.extend_from_slice(&dx.to_le_bytes());
                out.extend_from_slice(&dy.to_le_bytes());
                out.push(wheel_y as u8);
                out.push(buttons);
                // At the end, where older hosts do not look.
                if let Some((x, y)) = at {
                    out.extend_from_slice(&x.to_le_bytes());
                    out.extend_from_slice(&y.to_le_bytes());
                }
            }
            Self::Key { linux_keycode, pressed } => {
                out.push(3);
                out.extend_from_slice(&linux_keycode.to_le_bytes());
                out.push(u8::from(pressed));
            }
            Self::Held(held) => {
                out.push(4);
                out.push(held.mouse_buttons);
                held.keys().for_each(|k| out.extend_from_slice(&k.to_le_bytes()));
            }
        }
    }

    pub fn decode(buf: &[u8]) -> Result<Self> {
        ensure_len(buf, 1)?;
        match buf[0] {
            1 => {
                ensure_len(buf, 15)?;
                Ok(Self::Gamepad(GamepadState {
                    buttons: u32::from_le_bytes(buf[1..5].try_into()?),
                    lx: i16::from_le_bytes(buf[5..7].try_into()?),
                    ly: i16::from_le_bytes(buf[7..9].try_into()?),
                    rx: i16::from_le_bytes(buf[9..11].try_into()?),
                    ry: i16::from_le_bytes(buf[11..13].try_into()?),
                    lt: buf[13],
                    rt: buf[14],
                }))
            }
            2 => {
                ensure_len(buf, 7)?;
                Ok(Self::Mouse {
                    dx: i16::from_le_bytes(buf[1..3].try_into()?),
                    dy: i16::from_le_bytes(buf[3..5].try_into()?),
                    wheel_y: buf[5] as i8,
                    buttons: buf[6],
                    at: match buf.get(7..11) {
                        Some(&[x0, x1, y0, y1]) => Some((u16::from_le_bytes([x0, x1]), u16::from_le_bytes([y0, y1]))),
                        _ => None,
                    },
                })
            }
            3 => {
                ensure_len(buf, 4)?;
                Ok(Self::Key {
                    linux_keycode: u16::from_le_bytes(buf[1..3].try_into()?),
                    pressed: buf[3] != 0,
                })
            }
            4 => {
                ensure_len(buf, 2)?;
                let mut held = HeldInput {
                    mouse_buttons: buf[1],
                    ..Default::default()
                };
                for key in buf[2..].as_chunks::<2>().0 {
                    held.set_key(u16::from_le_bytes(*key), true);
                }
                Ok(Self::Held(held))
            }
            other => bail!("unknown input event tag: {other}"),
        }
    }
}

pub fn write_header(buf: &mut Vec<u8>, ptype: PacketType, session_id: u32) {
    buf.extend_from_slice(&MAGIC);
    buf.push(PROTOCOL_VERSION);
    buf.push(ptype as u8);
    buf.extend_from_slice(&session_id.to_le_bytes());
}

pub fn parse_header(buf: &[u8]) -> Result<(PacketType, u32, &[u8])> {
    ensure_len(buf, HEADER_LEN)?;
    if buf[0..2] != MAGIC {
        bail!("bad magic");
    }
    if buf[2] != PROTOCOL_VERSION {
        bail!("unsupported protocol version {}", buf[2]);
    }
    let ptype = PacketType::from_u8(buf[3])?;
    let session_id = u32::from_le_bytes(buf[4..8].try_into()?);
    Ok((ptype, session_id, &buf[HEADER_LEN..]))
}

/// The protocol version of a StreamDeck packet from a different build, or `None` when the packet
/// is ours or not StreamDeck at all.
pub fn foreign_protocol_version(buf: &[u8]) -> Option<u8> {
    let (&[m0, m1, version], _) = buf.split_first_chunk::<3>()?;
    ([m0, m1] == MAGIC && version != PROTOCOL_VERSION && buf.len() >= HEADER_LEN).then_some(version)
}

pub fn encode_ping(session_id: u32, client_time_us: u64) -> Vec<u8> {
    let mut buf = Vec::with_capacity(HEADER_LEN + 8);
    write_header(&mut buf, PacketType::Ping, session_id);
    buf.extend_from_slice(&client_time_us.to_le_bytes());
    buf
}

fn ping_migrate_nonce(session_id: u32, ts: u64) -> [u8; 16] {
    let mut nonce = [0; 16];
    nonce[..4].copy_from_slice(&session_id.to_le_bytes());
    nonce[4..12].copy_from_slice(&ts.to_le_bytes());
    nonce
}

pub fn encode_ping_migrate(session_id: u32, client_time_us: u64, auth_key: &str) -> Vec<u8> {
    let mut buf = Vec::with_capacity(HEADER_LEN + 25);
    write_header(&mut buf, PacketType::Ping, session_id);
    buf.extend_from_slice(&client_time_us.to_le_bytes());
    buf.push(PING_FLAG_MIGRATE);
    let nonce = ping_migrate_nonce(session_id, client_time_us);
    let tag = handshake_tag(auth_key, "ROAM", &nonce, &[PING_FLAG_MIGRATE]);
    buf.extend_from_slice(&tag);
    buf
}

pub fn decode_ping_ex(body: &[u8]) -> Result<(u64, u8, Option<[u8; 16]>)> {
    let ts = decode_ping_pong(body)?;
    match body.len() {
        8 => Ok((ts, 0, None)),
        9 => Ok((ts, body[8], None)),
        10..=24 => bail!("truncated Ping tag"),
        _ => Ok((ts, body[8], Some(body[9..25].try_into()?))),
    }
}

pub fn verify_ping_migrate(
    auth_key: &str,
    session_id: u32,
    ts: u64,
    flags: u8,
    tag: &[u8; 16],
) -> bool {
    let nonce = ping_migrate_nonce(session_id, ts);
    verify_handshake_tag(auth_key, "ROAM", &nonce, &[flags], tag)
}

/// Encodes a Pong reply optionally carrying the host's live direct endpoints (LAN, IPv6, Public IPv4)
/// so remote clients bootstrapping over Tailscale can discover & race fresh direct paths automatically.
pub fn encode_pong_with_endpoints(
    session_id: u32,
    echo_time_us: u64,
    endpoints: &[std::net::SocketAddr],
) -> Vec<u8> {
    let count = endpoints.len().min(6);
    let mut buf = Vec::with_capacity(HEADER_LEN + 9 + count * 19);
    write_header(&mut buf, PacketType::Pong, session_id);
    buf.extend_from_slice(&echo_time_us.to_le_bytes());
    buf.push(count as u8);
    for ep in endpoints.iter().take(count) {
        put_endpoint(&mut buf, ep);
    }
    buf
}

/// One endpoint as `Pong` (and the discovery and pairing packets) carry it: `4 | ip[4] | port` or `6 | ip[16] | port`,
/// the port little-endian.
pub(crate) fn put_endpoint(buf: &mut Vec<u8>, ep: &std::net::SocketAddr) {
    match ep {
        std::net::SocketAddr::V4(v4) => {
            buf.push(4);
            buf.extend_from_slice(&v4.ip().octets());
            buf.extend_from_slice(&v4.port().to_le_bytes());
        }
        std::net::SocketAddr::V6(v6) => {
            buf.push(6);
            buf.extend_from_slice(&v6.ip().octets());
            buf.extend_from_slice(&v6.port().to_le_bytes());
        }
    }
}

/// Reply during a stream, with the rate at which the game produces new pictures (0: unknown).
pub fn encode_pong(session_id: u32, echo_time_us: u64, game_fps: u8) -> Vec<u8> {
    let mut buf = encode_pong_with_endpoints(session_id, echo_time_us, &[]);
    buf.push(game_fps);
    buf
}

/// Extended session Pong with tenths of a frame per second and route status flags.
/// Legacy peers read the timestamp but use the layout from `encode_pong` for the game frame rate.
pub fn encode_pong_with_flags(
    session_id: u32,
    client_time_us: u64,
    game_fps_x10: u16,
    flags: u8,
) -> Vec<u8> {
    let mut buf = Vec::with_capacity(HEADER_LEN + 11);
    write_header(&mut buf, PacketType::Pong, session_id);
    buf.extend_from_slice(&client_time_us.to_le_bytes());
    buf.extend_from_slice(&game_fps_x10.to_le_bytes());
    buf.push(flags);
    buf
}

/// Reads flags from a session Pong body.
pub fn decode_pong_flags(body: &[u8]) -> u8 {
    body.get(10).copied().unwrap_or(0)
}

pub fn decode_pong_game_fps(body: &[u8]) -> Option<u8> {
    // Follows an empty endpoint list.
    if body.get(8) == Some(&0) { body.get(9).copied().filter(|&fps| fps > 0) } else { None }
}

pub fn decode_ping_pong(body: &[u8]) -> Result<u64> {
    ensure_len(body, 8)?;
    Ok(u64::from_le_bytes(body[0..8].try_into()?))
}

pub fn decode_pong_endpoints(body: &[u8]) -> Result<(u64, Vec<std::net::SocketAddr>)> {
    let echo = decode_ping_pong(body)?;
    let mut eps = Vec::new();
    if body.len() <= 8 {
        return Ok((echo, eps));
    }
    let count = body[8] as usize;
    let mut pos = 9;
    for _ in 0..count {
        if pos >= body.len() {
            break;
        }
        match body[pos] {
            4 => {
                if pos + 7 > body.len() {
                    break;
                }
                let ip = std::net::Ipv4Addr::new(
                    body[pos + 1],
                    body[pos + 2],
                    body[pos + 3],
                    body[pos + 4],
                );
                let port = u16::from_le_bytes([body[pos + 5], body[pos + 6]]);
                eps.push(std::net::SocketAddr::V4(std::net::SocketAddrV4::new(ip, port)));
                pos += 7;
            }
            6 => {
                if pos + 19 > body.len() {
                    break;
                }
                let octets: [u8; 16] = body[pos + 1..pos + 17].try_into()?;
                let ip = std::net::Ipv6Addr::from(octets);
                let port = u16::from_le_bytes([body[pos + 17], body[pos + 18]]);
                eps.push(std::net::SocketAddr::V6(std::net::SocketAddrV6::new(ip, port, 0, 0)));
                pos += 19;
            }
            _ => break,
        }
    }
    Ok((echo, eps))
}

/// Protocol v2 wire limit, including NACKs sent by older peers.
pub const MAX_NACK_SHARDS: usize = 64;
/// Limit new repair requests to this many shards to bound retransmission bursts.
pub const EFFECTIVE_NACK_SHARDS: usize = 48;

/// Selective NACK requesting immediate retransmission of specific missing shards for `frame_id`.
pub fn encode_nack(session_id: u32, frame_id: u32, missing_shards: &[u16]) -> Vec<u8> {
    let count = missing_shards.len().min(MAX_NACK_SHARDS);
    let mut buf = Vec::with_capacity(HEADER_LEN + 5 + count * 2);
    write_header(&mut buf, PacketType::Nack, session_id);
    buf.extend_from_slice(&frame_id.to_le_bytes());
    buf.push(count as u8);
    for &idx in missing_shards.iter().take(count) {
        buf.extend_from_slice(&idx.to_le_bytes());
    }
    buf
}

pub fn decode_nack(body: &[u8]) -> Result<(u32, Vec<u16>)> {
    ensure_len(body, 5)?;
    let frame_id = u32::from_le_bytes(body[0..4].try_into()?);
    let count = body[4] as usize;
    if count > MAX_NACK_SHARDS {
        bail!("NACK shard count {count} exceeds MAX_NACK_SHARDS ({MAX_NACK_SHARDS})");
    }
    ensure_len(body, 5 + count * 2)?;
    let mut shards = Vec::with_capacity(count);
    for i in 0..count {
        let off = 5 + i * 2;
        let idx = u16::from_le_bytes([body[off], body[off + 1]]);
        if !shards.contains(&idx) {
            shards.push(idx);
        }
    }
    Ok((frame_id, shards))
}

/// Live client-side max bitrate cap adjustment (e.g., LB+RB+D-Pad Up/Down on Steam Deck).
pub fn encode_set_bitrate_cap(session_id: u32, max_bitrate_kbps: u32) -> Vec<u8> {
    let mut buf = Vec::with_capacity(HEADER_LEN + 4);
    write_header(&mut buf, PacketType::SetBitrateCap, session_id);
    buf.extend_from_slice(&max_bitrate_kbps.to_le_bytes());
    buf
}

pub fn decode_set_bitrate_cap(body: &[u8]) -> Result<u32> {
    ensure_len(body, 4)?;
    Ok(u32::from_le_bytes(body[0..4].try_into()?))
}

pub const HELLO_CAP_AUTH_CTRL: u8 = 1;
pub const CTRL_TAG_LEN: usize = 16;

pub fn encode_set_bitrate_cap_with_id(
    session_id: u32,
    max_bitrate_kbps: u32,
    req_id: u32,
) -> Vec<u8> {
    let mut buf = Vec::with_capacity(HEADER_LEN + 8);
    write_header(&mut buf, PacketType::SetBitrateCap, session_id);
    buf.extend_from_slice(&max_bitrate_kbps.to_le_bytes());
    buf.extend_from_slice(&req_id.to_le_bytes());
    buf
}

pub fn encode_set_bitrate_cap_auth(
    session_id: u32,
    max_bitrate_kbps: u32,
    req_id: u32,
    auth_key: &str,
    client_nonce: &[u8; 16],
    server_nonce: &[u8; 16],
) -> Vec<u8> {
    let mut payload = [0u8; 8];
    payload[0..4].copy_from_slice(&max_bitrate_kbps.to_le_bytes());
    payload[4..8].copy_from_slice(&req_id.to_le_bytes());
    let tag = crate::crypto::session_control_tag(
        auth_key,
        "BITRATE_CAP",
        session_id,
        client_nonce,
        server_nonce,
        &payload,
    );
    let mut buf = Vec::with_capacity(HEADER_LEN + 8 + CTRL_TAG_LEN);
    write_header(&mut buf, PacketType::SetBitrateCap, session_id);
    buf.extend_from_slice(&payload);
    buf.extend_from_slice(&tag);
    buf
}

pub fn decode_set_bitrate_cap_with_id(body: &[u8]) -> Result<(u32, u32)> {
    let kbps = decode_set_bitrate_cap(body)?;
    let req_id = if body.len() == 4 {
        0
    } else {
        ensure_len(body, 8)?;
        u32::from_le_bytes(body[4..8].try_into()?)
    };
    Ok((kbps, req_id))
}

pub fn decode_set_bitrate_cap_auth(body: &[u8]) -> Result<(u32, u32, Option<[u8; CTRL_TAG_LEN]>)> {
    match body.len() {
        4 => Ok((decode_set_bitrate_cap(body)?, 0, None)),
        8 => {
            let (kbps, req_id) = decode_set_bitrate_cap_with_id(body)?;
            Ok((kbps, req_id, None))
        }
        24 => {
            let kbps = u32::from_le_bytes(body[0..4].try_into()?);
            let req_id = u32::from_le_bytes(body[4..8].try_into()?);
            let tag: [u8; CTRL_TAG_LEN] = body[8..24].try_into()?;
            Ok((kbps, req_id, Some(tag)))
        }
        n => bail!("SetBitrateCap body length {n} invalid (expected 4, 8, or 24)"),
    }
}

pub fn encode_bitrate_cap_ack(
    session_id: u32,
    req_id: u32,
    applied_kbps: u32,
    host_min_kbps: u32,
    host_max_kbps: u32,
) -> Vec<u8> {
    let mut buf = Vec::with_capacity(HEADER_LEN + 16);
    write_header(&mut buf, PacketType::BitrateCapAck, session_id);
    for value in [req_id, applied_kbps, host_min_kbps, host_max_kbps] {
        buf.extend_from_slice(&value.to_le_bytes());
    }
    buf
}

pub fn decode_bitrate_cap_ack(body: &[u8]) -> Result<(u32, u32, u32, u32)> {
    ensure_len(body, 16)?;
    Ok((
        u32::from_le_bytes(body[0..4].try_into()?),
        u32::from_le_bytes(body[4..8].try_into()?),
        u32::from_le_bytes(body[8..12].try_into()?),
        u32::from_le_bytes(body[12..16].try_into()?),
    ))
}

pub fn encode_hello(p: &HelloPayload) -> Vec<u8> {
    encode_hello_with_rtt(p, None)
}

pub fn encode_hello_with_rtt(p: &HelloPayload, probe_rtt_us: Option<u32>) -> Vec<u8> {
    encode_hello_ex(p, probe_rtt_us, 0)
}

pub fn encode_hello_ex(p: &HelloPayload, probe_rtt_us: Option<u32>, client_caps: u8) -> Vec<u8> {
    let extra = if client_caps != 0 {
        5
    } else if probe_rtt_us.is_some() {
        4
    } else {
        0
    };
    let mut buf = Vec::with_capacity(HEADER_LEN + 43 + extra);
    write_header(&mut buf, PacketType::Hello, 0);
    buf.extend_from_slice(&p.width.to_le_bytes());
    buf.extend_from_slice(&p.height.to_le_bytes());
    buf.extend_from_slice(&p.fps.to_le_bytes());
    buf.push(p.preferred_codec as u8);
    buf.extend_from_slice(&p.max_bitrate_kbps.to_le_bytes());
    buf.extend_from_slice(&p.nonce);
    buf.extend_from_slice(&p.auth_tag);
    if client_caps != 0 {
        buf.extend_from_slice(&probe_rtt_us.unwrap_or(0).to_le_bytes());
        buf.push(client_caps);
    } else if let Some(rtt_us) = probe_rtt_us {
        buf.extend_from_slice(&rtt_us.to_le_bytes());
    }
    buf
}

pub fn decode_hello(body: &[u8]) -> Result<HelloPayload> {
    ensure_len(body, 43)?;
    let mut nonce = [0u8; 16];
    let mut auth_tag = [0u8; 16];
    nonce.copy_from_slice(&body[11..27]);
    auth_tag.copy_from_slice(&body[27..43]);
    Ok(HelloPayload {
        width: u16::from_le_bytes(body[0..2].try_into()?),
        height: u16::from_le_bytes(body[2..4].try_into()?),
        fps: u16::from_le_bytes(body[4..6].try_into()?),
        preferred_codec: VideoCodec::from_u8(body[6])?,
        max_bitrate_kbps: u32::from_le_bytes(body[7..11].try_into()?),
        nonce,
        auth_tag,
    })
}

pub fn decode_hello_with_rtt(body: &[u8]) -> Result<(HelloPayload, Option<u32>)> {
    let (hello, rtt, _) = decode_hello_ex(body)?;
    Ok((hello, rtt))
}

pub fn decode_hello_ex(body: &[u8]) -> Result<(HelloPayload, Option<u32>, u8)> {
    let hello = decode_hello(body)?;
    let probe_rtt_us = body
        .get(43..)
        .and_then(|tail| tail.first_chunk())
        .copied()
        .map(u32::from_le_bytes)
        .filter(|&rtt| rtt > 0);
    let caps = body.get(47).copied().unwrap_or(0);
    Ok((hello, probe_rtt_us, caps))
}

pub fn encode_welcome(p: &WelcomePayload) -> Vec<u8> {
    let mut buf = Vec::with_capacity(HEADER_LEN + 47);
    write_header(&mut buf, PacketType::Welcome, p.session_id);
    buf.extend_from_slice(&p.width.to_le_bytes());
    buf.extend_from_slice(&p.height.to_le_bytes());
    buf.extend_from_slice(&p.fps.to_le_bytes());
    buf.push(p.codec as u8);
    buf.extend_from_slice(&p.initial_bitrate_kbps.to_le_bytes());
    buf.extend_from_slice(&p.nonce);
    buf.extend_from_slice(&p.auth_tag);
    buf
}

pub fn decode_welcome(session_id: u32, body: &[u8]) -> Result<WelcomePayload> {
    ensure_len(body, 43)?;
    let mut nonce = [0u8; 16];
    let mut auth_tag = [0u8; 16];
    nonce.copy_from_slice(&body[11..27]);
    auth_tag.copy_from_slice(&body[27..43]);
    Ok(WelcomePayload {
        session_id,
        width: u16::from_le_bytes(body[0..2].try_into()?),
        height: u16::from_le_bytes(body[2..4].try_into()?),
        fps: u16::from_le_bytes(body[4..6].try_into()?),
        codec: VideoCodec::from_u8(body[6])?,
        initial_bitrate_kbps: u32::from_le_bytes(body[7..11].try_into()?),
        nonce,
        auth_tag,
    })
}

/// Writes the packet header and video shard header (`VIDEO_SHARD_OVERHEAD` bytes) to the start of `dst`, so a
/// shard allocated with that much headroom becomes a datagram without being copied.
///
/// # Panics
/// If `dst` is shorter than `VIDEO_SHARD_OVERHEAD`.
pub fn write_video_shard_header(dst: &mut [u8], session_id: u32, hdr: &VideoShardHeader) {
    let (common, shard) = dst[..crate::VIDEO_SHARD_OVERHEAD].split_at_mut(HEADER_LEN);
    common[0..2].copy_from_slice(&MAGIC);
    common[2] = PROTOCOL_VERSION;
    common[3] = PacketType::VideoShard as u8;
    common[4..8].copy_from_slice(&session_id.to_le_bytes());
    shard[0..4].copy_from_slice(&hdr.frame_id.to_le_bytes());
    shard[4..8].copy_from_slice(&hdr.packet_seq.to_le_bytes());
    shard[8..12].copy_from_slice(&hdr.send_time_us.to_le_bytes());
    shard[12..16].copy_from_slice(&hdr.frame_len.to_le_bytes());
    shard[16..18].copy_from_slice(&hdr.shard_idx.to_le_bytes());
    shard[18..20].copy_from_slice(&hdr.data_shards.to_le_bytes());
    shard[20..22].copy_from_slice(&hdr.parity_shards.to_le_bytes());
    shard[22] = hdr.flags;
}

pub fn encode_video_shard(session_id: u32, hdr: &VideoShardHeader, payload: &[u8]) -> Vec<u8> {
    let mut buf = vec![0u8; crate::VIDEO_SHARD_OVERHEAD + payload.len()];
    write_video_shard_header(&mut buf, session_id, hdr);
    buf[crate::VIDEO_SHARD_OVERHEAD..].copy_from_slice(payload);
    buf
}

pub fn decode_video_shard(body: &[u8]) -> Result<(VideoShardHeader, &[u8])> {
    ensure_len(body, VideoShardHeader::LEN)?;
    let hdr = VideoShardHeader {
        frame_id: u32::from_le_bytes(body[0..4].try_into()?),
        packet_seq: u32::from_le_bytes(body[4..8].try_into()?),
        send_time_us: u32::from_le_bytes(body[8..12].try_into()?),
        frame_len: u32::from_le_bytes(body[12..16].try_into()?),
        shard_idx: u16::from_le_bytes(body[16..18].try_into()?),
        data_shards: u16::from_le_bytes(body[18..20].try_into()?),
        parity_shards: u16::from_le_bytes(body[20..22].try_into()?),
        flags: body[22],
    };
    let total = hdr.data_shards as u32 + hdr.parity_shards as u32;
    let max_frame_len = (hdr.data_shards as usize).saturating_mul(crate::MAX_SHARD_PAYLOAD);
    if hdr.data_shards == 0
        || (hdr.shard_idx as u32) >= total
        || hdr.frame_len == 0
        || (hdr.frame_len as usize) > max_frame_len
    {
        bail!(
            "invalid video shard header (idx={}, k={}, p={}, len={})",
            hdr.shard_idx,
            hdr.data_shards,
            hdr.parity_shards,
            hdr.frame_len
        );
    }
    Ok((hdr, &body[VideoShardHeader::LEN..]))
}

pub fn encode_audio_frame(session_id: u32, seq: u32, timestamp_us: u32, opus_data: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(HEADER_LEN + 8 + opus_data.len());
    write_header(&mut buf, PacketType::AudioFrame, session_id);
    buf.extend_from_slice(&seq.to_le_bytes());
    buf.extend_from_slice(&timestamp_us.to_le_bytes());
    buf.extend_from_slice(opus_data);
    buf
}

pub fn decode_audio_frame(body: &[u8]) -> Result<(u32, u32, &[u8])> {
    ensure_len(body, 8)?;
    let seq = u32::from_le_bytes(body[0..4].try_into()?);
    let ts = u32::from_le_bytes(body[4..8].try_into()?);
    Ok((seq, ts, &body[8..]))
}

/// Encodes current Opus audio frame + optional previous frame piggybacked inside the same UDP datagram
/// (RFC-2198 style: heals any single Wi-Fi packet drop losslessly with 0 extra packets/sec!).
pub fn encode_audio_frame_redundant(
    session_id: u32,
    seq: u32,
    timestamp_us: u32,
    cur_opus: &[u8],
    prev_opus: Option<&[u8]>,
) -> Vec<u8> {
    let prev = prev_opus.unwrap_or(&[]);
    let mut buf = Vec::with_capacity(HEADER_LEN + 10 + cur_opus.len() + prev.len());
    write_header(&mut buf, PacketType::AudioFrameRedundant, session_id);
    buf.extend_from_slice(&seq.to_le_bytes());
    buf.extend_from_slice(&timestamp_us.to_le_bytes());
    buf.extend_from_slice(&(cur_opus.len() as u16).to_le_bytes());
    buf.extend_from_slice(cur_opus);
    buf.extend_from_slice(prev);
    buf
}

/// Encode a bounded v2 audio datagram with a zero session ID.
pub fn encode_audio_frame_bounded(
    seq: u32,
    pts_us: u64,
    opus: &[u8],
    prev_seq: u32,
    prev_opus: Option<&[u8]>,
    max_udp_payload: usize,
) -> Result<Vec<u8>> {
    encode_session_audio_frame_bounded(0, seq, pts_us, opus, prev_seq, prev_opus, max_udp_payload)
}

/// Encode a bounded v2 audio datagram for an active session.
/// V2 carries the low 32 timestamp bits and infers the redundant sequence as `seq - 1`.
pub fn encode_session_audio_frame_bounded(
    session_id: u32,
    seq: u32,
    pts_us: u64,
    opus: &[u8],
    prev_seq: u32,
    prev_opus: Option<&[u8]>,
    max_udp_payload: usize,
) -> Result<Vec<u8>> {
    let timestamp_us = pts_us as u32;
    if let Some(prev) = prev_opus.filter(|prev| !prev.is_empty() && prev_seq == seq.wrapping_sub(1))
        && u16::try_from(opus.len()).is_ok()
        && HEADER_LEN + 10 + opus.len() <= max_udp_payload.saturating_sub(prev.len())
    {
        return Ok(encode_audio_frame_redundant(session_id, seq, timestamp_us, opus, Some(prev)));
    }
    if max_udp_payload.checked_sub(HEADER_LEN + 8).is_none_or(|room| opus.len() > room) {
        bail!("primary audio frame exceeds UDP payload limit of {max_udp_payload} bytes");
    }
    Ok(encode_audio_frame(session_id, seq, timestamp_us, opus))
}

pub type RedundantAudioFrame<'a> = (u32, u32, &'a [u8], Option<&'a [u8]>);

pub fn decode_audio_frame_redundant(body: &[u8]) -> Result<RedundantAudioFrame<'_>> {
    ensure_len(body, 10)?;
    let seq = u32::from_le_bytes(body[0..4].try_into()?);
    let ts = u32::from_le_bytes(body[4..8].try_into()?);
    let cur_len = u16::from_le_bytes(body[8..10].try_into()?) as usize;
    ensure_len(body, 10 + cur_len)?;
    let cur = &body[10..10 + cur_len];
    let rest = &body[10 + cur_len..];
    let prev = if rest.is_empty() { None } else { Some(rest) };
    Ok((seq, ts, cur, prev))
}

pub fn encode_input_encrypted(session_id: u32, seq: u32, ciphertext: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(HEADER_LEN + 4 + ciphertext.len());
    write_header(&mut buf, PacketType::InputEncrypted, session_id);
    buf.extend_from_slice(&seq.to_le_bytes());
    buf.extend_from_slice(ciphertext);
    buf
}

pub fn decode_input_encrypted(body: &[u8]) -> Result<(u32, &[u8])> {
    ensure_len(body, 4)?;
    let seq = u32::from_le_bytes(body[0..4].try_into()?);
    Ok((seq, &body[4..]))
}

pub fn encode_feedback(session_id: u32, fb: &FeedbackPayload) -> Vec<u8> {
    let mut buf = Vec::with_capacity(HEADER_LEN + FeedbackPayload::LEN);
    write_header(&mut buf, PacketType::Feedback, session_id);
    buf.extend_from_slice(&fb.latest_packet_seq.to_le_bytes());
    buf.extend_from_slice(&fb.echo_send_time_us.to_le_bytes());
    buf.extend_from_slice(&fb.rtt_us.to_le_bytes());
    buf.extend_from_slice(&fb.delay_delta_us.to_le_bytes());
    buf.extend_from_slice(&fb.recv_bitrate_kbps.to_le_bytes());
    buf.extend_from_slice(&fb.loss_permille.to_le_bytes());
    buf.extend_from_slice(&fb.fec_recovered.to_le_bytes());
    buf.extend_from_slice(&fb.client_fps_x10.to_le_bytes());
    buf.extend_from_slice(&fb.queue_min_us.unwrap_or(u32::MAX).to_le_bytes());
    buf
}

pub fn decode_feedback(body: &[u8]) -> Result<FeedbackPayload> {
    ensure_len(body, FeedbackPayload::BASE_LEN)?;
    if body.len() > FeedbackPayload::BASE_LEN && body.len() < FeedbackPayload::LEN {
        bail!(
            "feedback packet truncated: got {} bytes, need {} or {}",
            body.len(),
            FeedbackPayload::BASE_LEN,
            FeedbackPayload::LEN
        );
    }
    let delay_delta_us = i32::from_le_bytes(body[12..16].try_into()?);
    let queue_min_us = match body.get(FeedbackPayload::BASE_LEN..FeedbackPayload::LEN) {
        Some(b) => Some(u32::from_le_bytes(b.try_into()?)).filter(|&q| q != u32::MAX),
        None => Some(delay_delta_us.max(0) as u32),
    };
    Ok(FeedbackPayload {
        latest_packet_seq: u32::from_le_bytes(body[0..4].try_into()?),
        echo_send_time_us: u32::from_le_bytes(body[4..8].try_into()?),
        rtt_us: u32::from_le_bytes(body[8..12].try_into()?),
        delay_delta_us,
        recv_bitrate_kbps: u32::from_le_bytes(body[16..20].try_into()?),
        loss_permille: u16::from_le_bytes(body[20..22].try_into()?),
        fec_recovered: u16::from_le_bytes(body[22..24].try_into()?),
        client_fps_x10: u16::from_le_bytes(body[24..26].try_into()?),
        queue_min_us,
    })
}

pub fn encode_keyframe_req(session_id: u32, last_good_frame_id: u32) -> Vec<u8> {
    let mut buf = Vec::with_capacity(HEADER_LEN + 4);
    write_header(&mut buf, PacketType::KeyframeReq, session_id);
    buf.extend_from_slice(&last_good_frame_id.to_le_bytes());
    buf
}

pub fn encode_keyframe_req_auth(
    session_id: u32,
    last_good_frame_id: u32,
    auth_key: &str,
    client_nonce: &[u8; 16],
    server_nonce: &[u8; 16],
) -> Vec<u8> {
    let payload = last_good_frame_id.to_le_bytes();
    let tag = crate::crypto::session_control_tag(
        auth_key,
        "KEYFRAME",
        session_id,
        client_nonce,
        server_nonce,
        &payload,
    );
    let mut buf = Vec::with_capacity(HEADER_LEN + 4 + CTRL_TAG_LEN);
    write_header(&mut buf, PacketType::KeyframeReq, session_id);
    buf.extend_from_slice(&payload);
    buf.extend_from_slice(&tag);
    buf
}

pub fn decode_keyframe_req(body: &[u8]) -> Result<u32> {
    ensure_len(body, 4)?;
    Ok(u32::from_le_bytes(body[0..4].try_into()?))
}

pub fn decode_keyframe_req_auth(body: &[u8]) -> Result<(u32, Option<[u8; CTRL_TAG_LEN]>)> {
    match body.len() {
        4 => Ok((decode_keyframe_req(body)?, None)),
        20 => {
            let last_good = u32::from_le_bytes(body[0..4].try_into()?);
            let tag: [u8; CTRL_TAG_LEN] = body[4..20].try_into()?;
            Ok((last_good, Some(tag)))
        }
        n => bail!("KeyframeReq body length {n} invalid (expected 4 or 20)"),
    }
}

pub fn encode_disconnect(session_id: u32) -> Vec<u8> {
    let mut buf = Vec::with_capacity(HEADER_LEN);
    write_header(&mut buf, PacketType::Disconnect, session_id);
    buf
}

pub fn encode_disconnect_auth(
    session_id: u32,
    auth_key: &str,
    client_nonce: &[u8; 16],
    server_nonce: &[u8; 16],
) -> Vec<u8> {
    let tag = crate::crypto::session_control_tag(
        auth_key,
        "DISCONNECT",
        session_id,
        client_nonce,
        server_nonce,
        b"",
    );
    let mut buf = Vec::with_capacity(HEADER_LEN + CTRL_TAG_LEN);
    write_header(&mut buf, PacketType::Disconnect, session_id);
    buf.extend_from_slice(&tag);
    buf
}

pub fn decode_disconnect_tag(body: &[u8]) -> Result<Option<[u8; CTRL_TAG_LEN]>> {
    match body.len() {
        0 => Ok(None),
        CTRL_TAG_LEN => Ok(Some(body.try_into()?)),
        n => bail!("Disconnect body length {n} invalid (expected 0 or {CTRL_TAG_LEN})"),
    }
}

/// Encodes a hardware gamepad rumble command (Host -> Steam Deck HD haptics).
pub fn encode_rumble(session_id: u32, low_freq: u16, high_freq: u16, duration_ms: u16) -> Vec<u8> {
    let mut buf = Vec::with_capacity(HEADER_LEN + 6);
    write_header(&mut buf, PacketType::Rumble, session_id);
    buf.extend_from_slice(&low_freq.to_le_bytes());
    buf.extend_from_slice(&high_freq.to_le_bytes());
    buf.extend_from_slice(&duration_ms.to_le_bytes());
    buf
}

pub fn decode_rumble(body: &[u8]) -> Result<(u16, u16, u16)> {
    ensure_len(body, 6)?;
    let low = u16::from_le_bytes(body[0..2].try_into()?);
    let high = u16::from_le_bytes(body[2..4].try_into()?);
    let dur = u16::from_le_bytes(body[4..6].try_into()?);
    Ok((low, high, dur))
}

// ============================================================================
// Moonlight-style Launcher Protocol (PSK-authenticated, MTU-safe over UDP)
// ============================================================================

pub const LAUNCHER_CHUNK_SIZE: usize = 1080;
pub const COVER_WANT_ALL: u16 = 0xFFFF;
pub const APP_FLAG_HAS_COVER: u8 = 1 << 0;
pub const APP_FLAG_IS_RUNNING: u8 = 1 << 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LauncherApp {
    /// `0` = Desktop; non-zero = Steam AppID
    pub app_id: u32,
    pub name: String,
    /// Unix epoch seconds (`0` = never played / Desktop)
    pub last_played: u64,
    pub has_cover: bool,
    pub is_running: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LauncherAppList {
    pub host_name: String,
    pub running_app_id: u32,
    pub apps: Vec<LauncherApp>,
}

impl LauncherAppList {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(64 + self.apps.len() * 40);
        let host_len = self.host_name.floor_char_boundary(u16::MAX as usize) as u16;
        let host_b = self.host_name.as_bytes();
        out.extend_from_slice(&host_len.to_le_bytes());
        out.extend_from_slice(&host_b[..host_len as usize]);
        out.extend_from_slice(&self.running_app_id.to_le_bytes());
        let count = self.apps.len().min(u16::MAX as usize) as u16;
        out.extend_from_slice(&count.to_le_bytes());
        for app in self.apps.iter().take(count as usize) {
            out.extend_from_slice(&app.app_id.to_le_bytes());
            out.extend_from_slice(&app.last_played.to_le_bytes());
            let mut flags = 0u8;
            if app.has_cover {
                flags |= APP_FLAG_HAS_COVER;
            }
            if app.is_running {
                flags |= APP_FLAG_IS_RUNNING;
            }
            out.push(flags);
            let nlen = app.name.floor_char_boundary(256) as u16;
            let nb = app.name.as_bytes();
            out.extend_from_slice(&nlen.to_le_bytes());
            out.extend_from_slice(&nb[..nlen as usize]);
        }
        out
    }

    pub fn decode(buf: &[u8]) -> Result<Self> {
        ensure_len(buf, 8)?;
        let mut pos = 0usize;
        let host_len = u16::from_le_bytes(buf[pos..pos + 2].try_into()?) as usize;
        pos += 2;
        ensure_len(buf, pos + host_len + 6)?;
        let host_name = String::from_utf8_lossy(&buf[pos..pos + host_len]).into_owned();
        pos += host_len;
        let running_app_id = u32::from_le_bytes(buf[pos..pos + 4].try_into()?);
        pos += 4;
        let count = u16::from_le_bytes(buf[pos..pos + 2].try_into()?) as usize;
        pos += 2;
        let mut apps = Vec::with_capacity(count.min(1024));
        for _ in 0..count {
            ensure_len(buf, pos + 15)?;
            let app_id = u32::from_le_bytes(buf[pos..pos + 4].try_into()?);
            pos += 4;
            let last_played = u64::from_le_bytes(buf[pos..pos + 8].try_into()?);
            pos += 8;
            let flags = buf[pos];
            pos += 1;
            let nlen = u16::from_le_bytes(buf[pos..pos + 2].try_into()?) as usize;
            pos += 2;
            ensure_len(buf, pos + nlen)?;
            let name = String::from_utf8_lossy(&buf[pos..pos + nlen]).into_owned();
            pos += nlen;
            apps.push(LauncherApp {
                app_id,
                name,
                last_played,
                has_cover: (flags & APP_FLAG_HAS_COVER) != 0,
                is_running: (flags & APP_FLAG_IS_RUNNING) != 0,
            });
        }
        Ok(Self {
            host_name,
            running_app_id,
            apps,
        })
    }
}

pub fn encode_app_list_req(nonce: &[u8; 16], auth_tag: &[u8; 16]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(HEADER_LEN + 32);
    write_header(&mut buf, PacketType::AppListReq, 0);
    buf.extend_from_slice(nonce);
    buf.extend_from_slice(auth_tag);
    buf
}

pub fn decode_app_list_req(body: &[u8]) -> Result<([u8; 16], [u8; 16])> {
    ensure_len(body, 32)?;
    let mut nonce = [0u8; 16];
    let mut auth_tag = [0u8; 16];
    nonce.copy_from_slice(&body[0..16]);
    auth_tag.copy_from_slice(&body[16..32]);
    Ok((nonce, auth_tag))
}

pub fn encode_app_list_chunk(
    nonce: &[u8; 16],
    chunk_idx: u16,
    total_chunks: u16,
    data: &[u8],
) -> Vec<u8> {
    let mut buf = Vec::with_capacity(HEADER_LEN + 20 + data.len());
    write_header(&mut buf, PacketType::AppListChunk, 0);
    buf.extend_from_slice(nonce);
    buf.extend_from_slice(&chunk_idx.to_le_bytes());
    buf.extend_from_slice(&total_chunks.to_le_bytes());
    buf.extend_from_slice(data);
    buf
}

pub fn decode_app_list_chunk(body: &[u8]) -> Result<([u8; 16], u16, u16, &[u8])> {
    ensure_len(body, 20)?;
    let mut nonce = [0u8; 16];
    nonce.copy_from_slice(&body[0..16]);
    let chunk_idx = u16::from_le_bytes(body[16..18].try_into()?);
    let total_chunks = u16::from_le_bytes(body[18..20].try_into()?);
    Ok((nonce, chunk_idx, total_chunks, &body[20..]))
}

pub fn encode_cover_art_req(
    app_id: u32,
    want_chunk: u16,
    nonce: &[u8; 16],
    auth_tag: &[u8; 16],
) -> Vec<u8> {
    let mut buf = Vec::with_capacity(HEADER_LEN + 38);
    write_header(&mut buf, PacketType::CoverArtReq, 0);
    buf.extend_from_slice(&app_id.to_le_bytes());
    buf.extend_from_slice(&want_chunk.to_le_bytes());
    buf.extend_from_slice(nonce);
    buf.extend_from_slice(auth_tag);
    buf
}

pub fn decode_cover_art_req(body: &[u8]) -> Result<(u32, u16, [u8; 16], [u8; 16])> {
    ensure_len(body, 38)?;
    let app_id = u32::from_le_bytes(body[0..4].try_into()?);
    let want_chunk = u16::from_le_bytes(body[4..6].try_into()?);
    let mut nonce = [0u8; 16];
    let mut auth_tag = [0u8; 16];
    nonce.copy_from_slice(&body[6..22]);
    auth_tag.copy_from_slice(&body[22..38]);
    Ok((app_id, want_chunk, nonce, auth_tag))
}

pub fn encode_cover_art_chunk(
    app_id: u32,
    chunk_idx: u16,
    total_chunks: u16,
    total_len: u32,
    data: &[u8],
) -> Vec<u8> {
    let mut buf = Vec::with_capacity(HEADER_LEN + 12 + data.len());
    write_header(&mut buf, PacketType::CoverArtChunk, 0);
    buf.extend_from_slice(&app_id.to_le_bytes());
    buf.extend_from_slice(&chunk_idx.to_le_bytes());
    buf.extend_from_slice(&total_chunks.to_le_bytes());
    buf.extend_from_slice(&total_len.to_le_bytes());
    buf.extend_from_slice(data);
    buf
}

pub fn decode_cover_art_chunk(body: &[u8]) -> Result<(u32, u16, u16, u32, &[u8])> {
    ensure_len(body, 12)?;
    let app_id = u32::from_le_bytes(body[0..4].try_into()?);
    let chunk_idx = u16::from_le_bytes(body[4..6].try_into()?);
    let total_chunks = u16::from_le_bytes(body[6..8].try_into()?);
    let total_len = u32::from_le_bytes(body[8..12].try_into()?);
    Ok((app_id, chunk_idx, total_chunks, total_len, &body[12..]))
}

pub fn encode_launch_app(app_id: u32, nonce: &[u8; 16], auth_tag: &[u8; 16]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(HEADER_LEN + 36);
    write_header(&mut buf, PacketType::LaunchApp, 0);
    buf.extend_from_slice(&app_id.to_le_bytes());
    buf.extend_from_slice(nonce);
    buf.extend_from_slice(auth_tag);
    buf
}

pub fn decode_launch_app(body: &[u8]) -> Result<(u32, [u8; 16], [u8; 16])> {
    ensure_len(body, 36)?;
    let app_id = u32::from_le_bytes(body[0..4].try_into()?);
    let mut nonce = [0u8; 16];
    let mut auth_tag = [0u8; 16];
    nonce.copy_from_slice(&body[4..20]);
    auth_tag.copy_from_slice(&body[20..36]);
    Ok((app_id, nonce, auth_tag))
}

pub fn encode_launch_app_ack(
    app_id: u32,
    ok: bool,
    nonce: &[u8; 16],
    auth_tag: &[u8; 16],
    message: &str,
) -> Vec<u8> {
    let mlen = message.floor_char_boundary(256) as u16;
    let mb = message.as_bytes();
    let mut buf = Vec::with_capacity(HEADER_LEN + 39 + mlen as usize);
    write_header(&mut buf, PacketType::LaunchAppAck, 0);
    buf.extend_from_slice(&app_id.to_le_bytes());
    buf.push(u8::from(ok));
    buf.extend_from_slice(nonce);
    buf.extend_from_slice(auth_tag);
    buf.extend_from_slice(&mlen.to_le_bytes());
    buf.extend_from_slice(&mb[..mlen as usize]);
    buf
}

pub type LaunchAppAck = (u32, bool, [u8; 16], [u8; 16], String);

pub fn decode_launch_app_ack(body: &[u8]) -> Result<LaunchAppAck> {
    ensure_len(body, 39)?;
    let app_id = u32::from_le_bytes(body[0..4].try_into()?);
    let ok = body[4] != 0;
    let mut nonce = [0u8; 16];
    let mut auth_tag = [0u8; 16];
    nonce.copy_from_slice(&body[5..21]);
    auth_tag.copy_from_slice(&body[21..37]);
    let mlen = u16::from_le_bytes(body[37..39].try_into()?) as usize;
    ensure_len(body, 39 + mlen)?;
    let msg = String::from_utf8_lossy(&body[39..39 + mlen]).into_owned();
    Ok((app_id, ok, nonce, auth_tag, msg))
}

// ============================================================================
// Host settings from the launcher (browser client, virtual display)
// ============================================================================
//
// Changing a setting can end a browser stream, so a request is tagged with the PSK and bound to a challenge the
// host handed out in a recent reply; the host also turns away any nonce it has already seen and limits the rate.
// Hosts before these types ignore both packets, and launchers before them never send one.
//
// Request body, exactly `SETTINGS_REQ_LEN` bytes:
//   action u8 (0 read, 1 browser client, 2 virtual display) | value u8 (0 off, 1 on; 0 for a read)
//   | challenge [16] (from a recent reply of the host; zeros when the client has none) | nonce [16] | tag [16]
//   tag = handshake_tag(psk, "SETTINGS", nonce, action | value | challenge)
// Reply body, exactly `SETTINGS_REPLY_MIN_LEN` + reason bytes:
//   nonce [16] (the request's) | flags u8 | challenge [16] (for the next change) | reason_len u8 | reason | tag [16]
//   tag = handshake_tag(psk, "SETTINGS_REPLY", nonce, flags | challenge | reason_len | reason)

pub const SETTINGS_REQ_LEN: usize = 2 + 16 + 16 + 16;
pub const SETTINGS_REPLY_MIN_LEN: usize = 16 + 1 + 16 + 1 + 16;
/// Longest reason a reply carries, in bytes of UTF-8: one line on the Deck's screen.
pub const MAX_SETTINGS_REASON: usize = 96;

pub const SETTINGS_FLAG_WEB: u8 = 1 << 0;
pub const SETTINGS_FLAG_VIRTUAL: u8 = 1 << 1;
/// The change asked for did not happen (or not completely); the reason says why.
pub const SETTINGS_FLAG_FAILED: u8 = 1 << 2;
/// The request's challenge had expired, so nothing changed; the reply's challenge is fresh, ask again with it.
pub const SETTINGS_FLAG_STALE: u8 = 1 << 3;
// Bits 4 to 7 are spare and ignored by this build, so a later host can add state (for example whether the
// monitors-off fallback is streaming the virtual output right now) without breaking older launchers.

const SETTINGS_REQ_DOMAIN: &str = "SETTINGS";
const SETTINGS_REPLY_DOMAIN: &str = "SETTINGS_REPLY";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsAction {
    /// Only read the settings.
    Get,
    /// Turn the browser client on (`true`) or off.
    Web(bool),
    /// Turn the virtual display on (`true`) or off.
    Virtual(bool),
}

impl SettingsAction {
    fn to_wire(self) -> [u8; 2] {
        match self {
            Self::Get => [0, 0],
            Self::Web(on) => [1, u8::from(on)],
            Self::Virtual(on) => [2, u8::from(on)],
        }
    }

    fn from_wire(action: u8, value: u8) -> Result<Self> {
        let on = match value {
            0 => false,
            1 => true,
            _ => bail!("settings value {value} is neither 0 nor 1"),
        };
        match (action, on) {
            (0, false) => Ok(Self::Get),
            (0, true) => bail!("a settings read carries no value"),
            (1, on) => Ok(Self::Web(on)),
            (2, on) => Ok(Self::Virtual(on)),
            _ => bail!("unknown settings action {action}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingsRequest {
    pub action: SettingsAction,
    /// The challenge from the host's most recent reply while it is recent; zeros when there is none (a launcher's
    /// first read). A change needs one; a read with an expired one is dropped.
    pub challenge: [u8; 16],
    /// Fresh and random for every request, retries included.
    pub nonce: [u8; 16],
}

pub fn encode_settings_req(psk: &str, req: &SettingsRequest) -> Vec<u8> {
    let mut buf = Vec::with_capacity(HEADER_LEN + SETTINGS_REQ_LEN);
    write_header(&mut buf, PacketType::SettingsReq, 0);
    let signed_from = buf.len();
    buf.extend_from_slice(&req.action.to_wire());
    buf.extend_from_slice(&req.challenge);
    let tag = handshake_tag(psk, SETTINGS_REQ_DOMAIN, &req.nonce, &buf[signed_from..]);
    buf.extend_from_slice(&req.nonce);
    buf.extend_from_slice(&tag);
    buf
}

/// The request in `body`, if it is exactly one well-formed request tagged with `psk`. The tag is checked before any
/// field is interpreted. Whether its nonce is new and its challenge current is for the host to decide.
pub fn decode_settings_req(psk: &str, body: &[u8]) -> Result<SettingsRequest> {
    if body.len() != SETTINGS_REQ_LEN {
        bail!("settings request of {} bytes, expected {SETTINGS_REQ_LEN}", body.len());
    }
    let (signed, rest) = body.split_at(2 + 16);
    let nonce: [u8; 16] = rest[..16].try_into()?;
    let tag: [u8; 16] = rest[16..].try_into()?;
    if !verify_handshake_tag(psk, SETTINGS_REQ_DOMAIN, &nonce, signed, &tag) {
        bail!("settings request with a bad tag (another PSK?)");
    }
    Ok(SettingsRequest {
        action: SettingsAction::from_wire(signed[0], signed[1])?,
        challenge: signed[2..].try_into()?,
        nonce,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsReply {
    /// The nonce of the request this answers.
    pub nonce: [u8; 16],
    pub web: bool,
    pub virtual_display: bool,
    pub failed: bool,
    pub stale: bool,
    /// What the next change has to carry.
    pub challenge: [u8; 16],
    /// Why it failed; cut to `MAX_SETTINGS_REASON` bytes on a character boundary when sent.
    pub reason: String,
}

pub fn encode_settings_reply(psk: &str, reply: &SettingsReply) -> Vec<u8> {
    let reason = &reply.reason[..reply.reason.floor_char_boundary(MAX_SETTINGS_REASON)];
    let flags = [
        (reply.web, SETTINGS_FLAG_WEB),
        (reply.virtual_display, SETTINGS_FLAG_VIRTUAL),
        (reply.failed, SETTINGS_FLAG_FAILED),
        (reply.stale, SETTINGS_FLAG_STALE),
    ]
    .iter()
    .filter(|(set, _)| *set)
    .fold(0u8, |acc, (_, bit)| acc | bit);
    let mut buf = Vec::with_capacity(HEADER_LEN + SETTINGS_REPLY_MIN_LEN + reason.len());
    write_header(&mut buf, PacketType::SettingsReply, 0);
    buf.extend_from_slice(&reply.nonce);
    let signed_from = buf.len();
    buf.push(flags);
    buf.extend_from_slice(&reply.challenge);
    // At most MAX_SETTINGS_REASON (96) bytes, so it fits in a byte.
    buf.push(reason.len() as u8);
    buf.extend_from_slice(reason.as_bytes());
    let tag = handshake_tag(psk, SETTINGS_REPLY_DOMAIN, &reply.nonce, &buf[signed_from..]);
    buf.extend_from_slice(&tag);
    buf
}

/// The reply in `body`, if it is exactly one well-formed reply tagged with `psk`. Flags this build does not know are
/// ignored, so a later host can add some. The caller checks that `nonce` is one it asked with.
pub fn decode_settings_reply(psk: &str, body: &[u8]) -> Result<SettingsReply> {
    ensure_len(body, SETTINGS_REPLY_MIN_LEN)?;
    let reason_len = body[16 + 1 + 16] as usize;
    if reason_len > MAX_SETTINGS_REASON {
        bail!("settings reply reason of {reason_len} bytes, at most {MAX_SETTINGS_REASON}");
    }
    if body.len() != SETTINGS_REPLY_MIN_LEN + reason_len {
        bail!("settings reply of {} bytes, expected {}", body.len(), SETTINGS_REPLY_MIN_LEN + reason_len);
    }
    let nonce: [u8; 16] = body[..16].try_into()?;
    let (signed, tag) = body[16..].split_at(body.len() - 16 - 16);
    let tag: [u8; 16] = tag.try_into()?;
    if !verify_handshake_tag(psk, SETTINGS_REPLY_DOMAIN, &nonce, signed, &tag) {
        bail!("settings reply with a bad tag (another PSK?)");
    }
    let flags = signed[0];
    let reason = std::str::from_utf8(&signed[1 + 16 + 1..]).context("settings reply reason is not UTF-8")?;
    Ok(SettingsReply {
        nonce,
        web: flags & SETTINGS_FLAG_WEB != 0,
        virtual_display: flags & SETTINGS_FLAG_VIRTUAL != 0,
        failed: flags & SETTINGS_FLAG_FAILED != 0,
        stale: flags & SETTINGS_FLAG_STALE != 0,
        challenge: signed[1..1 + 16].try_into()?,
        reason: reason.to_string(),
    })
}

// ============================================================================
// LAN discovery and native pairing
// ============================================================================
//
// Sent before a device has a key, so nothing here is tagged: discovery only says what anyone on the network could
// learn by asking, and pairing protects itself (an ephemeral X25519 exchange, a transcript hash over both keys and
// nonces, and a six-digit code shown on the PC; see `crate::pairing`). Hosts before these types ignore them.
//
// Every decoder takes exactly one well-formed body: strings are a length byte and UTF-8 no longer than the limit,
// endpoint lists at most `MAX_DISCOVER_ENDPOINTS` long in the `Pong` encoding, and nothing may follow the last field.
//
//   DiscoverReq   nonce[16]
//   DiscoverReply nonce[16] | host_id[16] | udp_port u16 | web_port u16 | flags u8 | host_name | endpoints
//   PairInit      client_nonce[16] | client_pubkey[32] | device_kind u8 | device_name
//   PairChallenge client_nonce[16] | status u8 | retry_after_secs u32 | host_id[16] | host_pubkey[32] | salt[16]
//                 | host_name | message
//   PairConfirm   client_nonce[16] | client_proof[32]
//   PairResult    client_nonce[16] | status u8 | tries_left u8 | retry_after_secs u32 | message
//                 | bundle_len u16 | encrypted_bundle

pub const DISCOVER_FLAG_WEB_ENABLED: u8 = 1 << 0;
pub const DISCOVER_FLAG_STREAMING: u8 = 1 << 1;
pub const DISCOVER_FLAG_PAIRING_AVAILABLE: u8 = 1 << 2;
/// Longest host name in a discovery reply or challenge, in bytes of UTF-8.
pub const MAX_DISCOVER_HOST_NAME: usize = 64;
pub const MAX_DISCOVER_ENDPOINTS: usize = 6;
/// Longest device name a client may send, in bytes of UTF-8.
pub const MAX_PAIR_DEVICE_NAME: usize = 48;
/// Longest message in a challenge or result, in bytes of UTF-8.
pub const MAX_PAIR_MESSAGE: usize = 160;
/// Longest encrypted bundle in a result.
pub const MAX_PAIR_BUNDLE: usize = 1024;

/// Reads a body front to back, failing on anything short, too long or left over.
pub(crate) struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    pub(crate) fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.pos.checked_add(n).context("length overflow")?;
        let Some(bytes) = self.buf.get(self.pos..end) else {
            bail!("truncated: need {n} bytes at offset {}, have {}", self.pos, self.buf.len());
        };
        self.pos = end;
        Ok(bytes)
    }

    pub(crate) fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        Ok(self.take(N)?.try_into()?)
    }

    pub(crate) fn u8(&mut self) -> Result<u8> {
        Ok(self.array::<1>()?[0])
    }

    pub(crate) fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    pub(crate) fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    /// A length byte and that much UTF-8, at most `max` bytes.
    pub(crate) fn short_str(&mut self, max: usize, what: &str) -> Result<String> {
        let len = usize::from(self.u8()?);
        if len > max {
            bail!("{what} of {len} bytes, at most {max}");
        }
        let bytes = self.take(len)?;
        Ok(std::str::from_utf8(bytes).with_context(|| format!("{what} is not UTF-8"))?.to_string())
    }

    /// A count byte and that many endpoints in the `Pong` encoding, at most `MAX_DISCOVER_ENDPOINTS`.
    pub(crate) fn endpoints(&mut self) -> Result<Vec<std::net::SocketAddr>> {
        let count = usize::from(self.u8()?);
        if count > MAX_DISCOVER_ENDPOINTS {
            bail!("{count} endpoints, at most {MAX_DISCOVER_ENDPOINTS}");
        }
        let mut eps = Vec::with_capacity(count);
        for _ in 0..count {
            let ep = match self.u8()? {
                4 => {
                    let ip = std::net::Ipv4Addr::from(self.array::<4>()?);
                    std::net::SocketAddr::from((ip, self.u16()?))
                }
                6 => {
                    let ip = std::net::Ipv6Addr::from(self.array::<16>()?);
                    std::net::SocketAddr::from((ip, self.u16()?))
                }
                other => bail!("unknown endpoint family {other}"),
            };
            eps.push(ep);
        }
        Ok(eps)
    }

    /// Fails when bytes are left over.
    pub(crate) fn finish(self) -> Result<()> {
        if self.pos != self.buf.len() {
            bail!("{} unexpected bytes after the last field", self.buf.len() - self.pos);
        }
        Ok(())
    }
}

/// `s` cut to `max` bytes on a character boundary, behind its length byte. `max` is at most 255.
pub(crate) fn put_short_str(buf: &mut Vec<u8>, s: &str, max: usize) {
    let cut = &s[..s.floor_char_boundary(max.min(u8::MAX as usize))];
    buf.push(cut.len() as u8);
    buf.extend_from_slice(cut.as_bytes());
}

/// The first `MAX_DISCOVER_ENDPOINTS` of `eps`, behind their count byte.
pub(crate) fn put_endpoints(buf: &mut Vec<u8>, eps: &[std::net::SocketAddr]) {
    let count = eps.len().min(MAX_DISCOVER_ENDPOINTS);
    buf.push(count as u8);
    eps.iter().take(count).for_each(|ep| put_endpoint(buf, ep));
}

pub fn encode_discover_req(nonce: &[u8; 16]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(HEADER_LEN + 16);
    write_header(&mut buf, PacketType::DiscoverReq, 0);
    buf.extend_from_slice(nonce);
    buf
}

pub fn decode_discover_req(body: &[u8]) -> Result<[u8; 16]> {
    let mut r = Reader::new(body);
    let nonce = r.array()?;
    r.finish()?;
    Ok(nonce)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoverReply {
    /// The request's.
    pub nonce: [u8; 16],
    pub host_id: [u8; 16],
    pub udp_port: u16,
    pub web_port: u16,
    pub flags: u8,
    /// Cut to `MAX_DISCOVER_HOST_NAME` bytes on a character boundary when sent.
    pub host_name: String,
    /// The first `MAX_DISCOVER_ENDPOINTS` are sent.
    pub endpoints: Vec<std::net::SocketAddr>,
}

pub fn encode_discover_reply(reply: &DiscoverReply) -> Vec<u8> {
    let mut buf = Vec::with_capacity(HEADER_LEN + 38 + 65 + 1 + MAX_DISCOVER_ENDPOINTS * 19);
    write_header(&mut buf, PacketType::DiscoverReply, 0);
    buf.extend_from_slice(&reply.nonce);
    buf.extend_from_slice(&reply.host_id);
    buf.extend_from_slice(&reply.udp_port.to_le_bytes());
    buf.extend_from_slice(&reply.web_port.to_le_bytes());
    buf.push(reply.flags);
    put_short_str(&mut buf, &reply.host_name, MAX_DISCOVER_HOST_NAME);
    put_endpoints(&mut buf, &reply.endpoints);
    buf
}

pub fn decode_discover_reply(body: &[u8]) -> Result<DiscoverReply> {
    let mut r = Reader::new(body);
    let reply = DiscoverReply {
        nonce: r.array()?,
        host_id: r.array()?,
        udp_port: r.u16()?,
        web_port: r.u16()?,
        flags: r.u8()?,
        host_name: r.short_str(MAX_DISCOVER_HOST_NAME, "host name")?,
        endpoints: r.endpoints()?,
    };
    r.finish()?;
    Ok(reply)
}

/// What kind of device asks to pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PairDeviceKind {
    SteamDeck = 0,
    Desktop = 1,
    Other = 2,
}

impl PairDeviceKind {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            0 => Ok(Self::SteamDeck),
            1 => Ok(Self::Desktop),
            2 => Ok(Self::Other),
            _ => bail!("unknown device kind {v}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairInit {
    pub client_nonce: [u8; 16],
    pub client_pubkey: [u8; 32],
    pub device_kind: PairDeviceKind,
    /// Cut to `MAX_PAIR_DEVICE_NAME` bytes on a character boundary when sent.
    pub device_name: String,
}

pub fn encode_pair_init(init: &PairInit) -> Vec<u8> {
    let mut buf = Vec::with_capacity(HEADER_LEN + 50 + MAX_PAIR_DEVICE_NAME);
    write_header(&mut buf, PacketType::PairInit, 0);
    buf.extend_from_slice(&init.client_nonce);
    buf.extend_from_slice(&init.client_pubkey);
    buf.push(init.device_kind as u8);
    put_short_str(&mut buf, &init.device_name, MAX_PAIR_DEVICE_NAME);
    buf
}

pub fn decode_pair_init(body: &[u8]) -> Result<PairInit> {
    let mut r = Reader::new(body);
    let init = PairInit {
        client_nonce: r.array()?,
        client_pubkey: r.array()?,
        device_kind: PairDeviceKind::from_u8(r.u8()?)?,
        device_name: r.short_str(MAX_PAIR_DEVICE_NAME, "device name")?,
    };
    r.finish()?;
    Ok(init)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PairChallengeStatus {
    /// The PC shows a code; `host_pubkey` and `salt` are set.
    Ok = 0,
    /// Too many wrong codes lately; try again after `retry_after_secs`.
    Locked = 1,
    /// Asked again too soon; try again after `retry_after_secs`.
    TooSoon = 2,
    /// Other devices are pairing.
    Busy = 3,
    /// Pairing is not open to this address.
    Disabled = 4,
    /// The request was refused (a bad name or key).
    BadRequest = 5,
}

impl PairChallengeStatus {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            0 => Ok(Self::Ok),
            1 => Ok(Self::Locked),
            2 => Ok(Self::TooSoon),
            3 => Ok(Self::Busy),
            4 => Ok(Self::Disabled),
            5 => Ok(Self::BadRequest),
            _ => bail!("unknown pairing challenge status {v}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairChallenge {
    /// The `PairInit`'s.
    pub client_nonce: [u8; 16],
    pub status: PairChallengeStatus,
    pub retry_after_secs: u32,
    pub host_id: [u8; 16],
    /// Zeros unless `status` is `Ok`.
    pub host_pubkey: [u8; 32],
    /// Zeros unless `status` is `Ok`.
    pub salt: [u8; 16],
    /// Cut to `MAX_DISCOVER_HOST_NAME` bytes on a character boundary when sent.
    pub host_name: String,
    /// Cut to `MAX_PAIR_MESSAGE` bytes on a character boundary when sent.
    pub message: String,
}

pub fn encode_pair_challenge(ch: &PairChallenge) -> Vec<u8> {
    let mut buf = Vec::with_capacity(HEADER_LEN + 85 + 1 + MAX_DISCOVER_HOST_NAME + 1 + MAX_PAIR_MESSAGE);
    write_header(&mut buf, PacketType::PairChallenge, 0);
    buf.extend_from_slice(&ch.client_nonce);
    buf.push(ch.status as u8);
    buf.extend_from_slice(&ch.retry_after_secs.to_le_bytes());
    buf.extend_from_slice(&ch.host_id);
    buf.extend_from_slice(&ch.host_pubkey);
    buf.extend_from_slice(&ch.salt);
    put_short_str(&mut buf, &ch.host_name, MAX_DISCOVER_HOST_NAME);
    put_short_str(&mut buf, &ch.message, MAX_PAIR_MESSAGE);
    buf
}

pub fn decode_pair_challenge(body: &[u8]) -> Result<PairChallenge> {
    let mut r = Reader::new(body);
    let ch = PairChallenge {
        client_nonce: r.array()?,
        status: PairChallengeStatus::from_u8(r.u8()?)?,
        retry_after_secs: r.u32()?,
        host_id: r.array()?,
        host_pubkey: r.array()?,
        salt: r.array()?,
        host_name: r.short_str(MAX_DISCOVER_HOST_NAME, "host name")?,
        message: r.short_str(MAX_PAIR_MESSAGE, "message")?,
    };
    r.finish()?;
    Ok(ch)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairConfirm {
    pub client_nonce: [u8; 16],
    pub client_proof: [u8; 32],
}

pub fn encode_pair_confirm(confirm: &PairConfirm) -> Vec<u8> {
    let mut buf = Vec::with_capacity(HEADER_LEN + 48);
    write_header(&mut buf, PacketType::PairConfirm, 0);
    buf.extend_from_slice(&confirm.client_nonce);
    buf.extend_from_slice(&confirm.client_proof);
    buf
}

pub fn decode_pair_confirm(body: &[u8]) -> Result<PairConfirm> {
    let mut r = Reader::new(body);
    let confirm = PairConfirm { client_nonce: r.array()?, client_proof: r.array()? };
    r.finish()?;
    Ok(confirm)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PairResultStatus {
    /// Paired: `encrypted_bundle` holds the device's key.
    Paired = 0,
    WrongCode = 1,
    /// No code is waiting for this device: start again with `PairInit`.
    NoCode = 2,
    Locked = 3,
    Error = 4,
}

impl PairResultStatus {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            0 => Ok(Self::Paired),
            1 => Ok(Self::WrongCode),
            2 => Ok(Self::NoCode),
            3 => Ok(Self::Locked),
            4 => Ok(Self::Error),
            _ => bail!("unknown pairing result status {v}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairResult {
    /// The `PairConfirm`'s.
    pub client_nonce: [u8; 16],
    pub status: PairResultStatus,
    pub tries_left: u8,
    pub retry_after_secs: u32,
    /// Cut to `MAX_PAIR_MESSAGE` bytes on a character boundary when sent.
    pub message: String,
    /// At most `MAX_PAIR_BUNDLE` bytes; empty unless `status` is `Paired`.
    pub encrypted_bundle: Vec<u8>,
}

/// Fails only for a bundle over `MAX_PAIR_BUNDLE` bytes, which is never cut.
pub fn encode_pair_result(res: &PairResult) -> Result<Vec<u8>> {
    if res.encrypted_bundle.len() > MAX_PAIR_BUNDLE {
        bail!("pairing bundle of {} bytes, at most {MAX_PAIR_BUNDLE}", res.encrypted_bundle.len());
    }
    let mut buf = Vec::with_capacity(HEADER_LEN + 22 + 1 + MAX_PAIR_MESSAGE + 2 + res.encrypted_bundle.len());
    write_header(&mut buf, PacketType::PairResult, 0);
    buf.extend_from_slice(&res.client_nonce);
    buf.push(res.status as u8);
    buf.push(res.tries_left);
    buf.extend_from_slice(&res.retry_after_secs.to_le_bytes());
    put_short_str(&mut buf, &res.message, MAX_PAIR_MESSAGE);
    // At most MAX_PAIR_BUNDLE (1024), checked above.
    buf.extend_from_slice(&(res.encrypted_bundle.len() as u16).to_le_bytes());
    buf.extend_from_slice(&res.encrypted_bundle);
    Ok(buf)
}

pub fn decode_pair_result(body: &[u8]) -> Result<PairResult> {
    let mut r = Reader::new(body);
    let client_nonce = r.array()?;
    let status = PairResultStatus::from_u8(r.u8()?)?;
    let tries_left = r.u8()?;
    let retry_after_secs = r.u32()?;
    let message = r.short_str(MAX_PAIR_MESSAGE, "message")?;
    let bundle_len = usize::from(r.u16()?);
    if bundle_len > MAX_PAIR_BUNDLE {
        bail!("pairing bundle of {bundle_len} bytes, at most {MAX_PAIR_BUNDLE}");
    }
    let encrypted_bundle = r.take(bundle_len)?.to_vec();
    r.finish()?;
    Ok(PairResult { client_nonce, status, tries_left, retry_after_secs, message, encrypted_bundle })
}

const MAX_UPDATE_STRING: usize = 32;
const UPDATE_REQ_DOMAIN: &str = "streamdeck-update-req-v1";
const UPDATE_REPLY_DOMAIN: &str = "streamdeck-update-reply-v1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateInfoReqPayload {
    pub client_version: String,
    pub target: String,
    pub nonce: [u8; 16],
    pub auth_tag: [u8; 16],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateInfoReplyPayload {
    pub host_version: String,
    pub host_protocol: u8,
    pub latest_version: Option<String>,
    pub ota_available: bool,
    pub ota_port: u16,
    pub ota_size: u64,
    pub ota_blake3: [u8; 32],
    pub ota_cert_sha256: [u8; 32],
    pub nonce: [u8; 16],
    pub auth_tag: [u8; 16],
}

fn put_update_string(buf: &mut Vec<u8>, value: &str) -> Result<()> {
    if value.len() > MAX_UPDATE_STRING {
        bail!("update string exceeds {MAX_UPDATE_STRING} UTF-8 bytes");
    }
    put_short_str(buf, value, MAX_UPDATE_STRING);
    Ok(())
}

// Both packets carry nonce | signed fields | tag in a session-zero packet.
fn read_update_body<'a>(
    psk: &str, domain: &str, body: &'a [u8],
) -> Result<([u8; 16], Reader<'a>, [u8; 16])> {
    let mut envelope = Reader::new(body);
    let nonce = envelope.array()?;
    let signed = envelope.take(body.len().checked_sub(32).context("missing update tag")?)?;
    let tag = envelope.array()?;
    if !verify_handshake_tag(psk, domain, &nonce, signed, &tag) {
        bail!("update packet with a bad tag (another PSK?)");
    }
    Ok((nonce, Reader::new(signed), tag))
}

/// Encodes a request and computes its tag from the supplied PSK and nonce.
pub fn encode_update_info_req(psk: &str, req: &UpdateInfoReqPayload) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    write_header(&mut buf, PacketType::UpdateInfoReq, 0);
    buf.extend_from_slice(&req.nonce);
    let signed_from = buf.len();
    put_update_string(&mut buf, &req.client_version)?;
    put_update_string(&mut buf, &req.target)?;
    let tag = handshake_tag(psk, UPDATE_REQ_DOMAIN, &req.nonce, &buf[signed_from..]);
    buf.extend_from_slice(&tag);
    Ok(buf)
}

pub fn decode_update_info_req(psk: &str, body: &[u8]) -> Result<UpdateInfoReqPayload> {
    let (nonce, mut signed, auth_tag) = read_update_body(psk, UPDATE_REQ_DOMAIN, body)?;
    let client_version = signed.short_str(MAX_UPDATE_STRING, "client version")?;
    let target = signed.short_str(MAX_UPDATE_STRING, "update target")?;
    signed.finish()?;
    Ok(UpdateInfoReqPayload { client_version, target, nonce, auth_tag })
}

/// Encodes a reply and computes its tag from the supplied PSK and nonce.
pub fn encode_update_info_reply(psk: &str, reply: &UpdateInfoReplyPayload) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    write_header(&mut buf, PacketType::UpdateInfoReply, 0);
    buf.extend_from_slice(&reply.nonce);
    let signed_from = buf.len();
    put_update_string(&mut buf, &reply.host_version)?;
    buf.push(reply.host_protocol);
    buf.push(u8::from(reply.latest_version.is_some()));
    if let Some(version) = &reply.latest_version {
        put_update_string(&mut buf, version)?;
    }
    buf.push(u8::from(reply.ota_available));
    buf.extend_from_slice(&reply.ota_port.to_le_bytes());
    buf.extend_from_slice(&reply.ota_size.to_le_bytes());
    buf.extend_from_slice(&reply.ota_blake3);
    buf.extend_from_slice(&reply.ota_cert_sha256);
    let tag = handshake_tag(psk, UPDATE_REPLY_DOMAIN, &reply.nonce, &buf[signed_from..]);
    buf.extend_from_slice(&tag);
    Ok(buf)
}

/// Decodes an authenticated reply. The caller checks that the nonce matches its request.
pub fn decode_update_info_reply(psk: &str, body: &[u8]) -> Result<UpdateInfoReplyPayload> {
    let (nonce, mut signed, auth_tag) = read_update_body(psk, UPDATE_REPLY_DOMAIN, body)?;
    let host_version = signed.short_str(MAX_UPDATE_STRING, "host version")?;
    let host_protocol = signed.u8()?;
    let latest_version = match signed.u8()? {
        0 => None,
        1 => Some(signed.short_str(MAX_UPDATE_STRING, "latest version")?),
        _ => bail!("invalid latest version presence flag"),
    };
    let ota_available = match signed.u8()? {
        0 => false,
        1 => true,
        _ => bail!("invalid OTA availability flag"),
    };
    let ota_port = signed.u16()?;
    let ota_size = u64::from_le_bytes(signed.array()?);
    let ota_blake3 = signed.array()?;
    let ota_cert_sha256 = signed.array()?;
    signed.finish()?;
    Ok(UpdateInfoReplyPayload {
        host_version, host_protocol, latest_version, ota_available, ota_port, ota_size,
        ota_blake3, ota_cert_sha256, nonce, auth_tag,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_audio_preserves_redundancy_at_the_payload_limit() {
        let packet = encode_session_audio_frame_bounded(
            42, 0, u64::from(u32::MAX) + 3, &[1, 2], u32::MAX, Some(&[3]), HEADER_LEN + 13,
        )
        .unwrap();
        assert_eq!(packet.len(), HEADER_LEN + 13);
        let (kind, session, body) = parse_header(&packet).unwrap();
        assert_eq!((kind, session), (PacketType::AudioFrameRedundant, 42));
        assert_eq!(decode_audio_frame_redundant(body).unwrap(), (0, 2, &[1, 2][..], Some(&[3][..])));
    }

    #[test]
    fn bounded_audio_drops_redundancy_to_fit_the_primary_frame() {
        let limit = HEADER_LEN + 8 + 2;
        let packet = encode_audio_frame_bounded(7, 9, &[1, 2], 6, Some(&[3]), limit).unwrap();
        assert_eq!(packet.len(), limit);
        let (kind, _, body) = parse_header(&packet).unwrap();
        assert_eq!(kind, PacketType::AudioFrame);
        assert_eq!(decode_audio_frame(body).unwrap(), (7, 9, &[1, 2][..]));
    }

    #[test]
    fn bounded_audio_rejects_an_oversize_primary() {
        assert!(encode_audio_frame_bounded(7, 9, &[1, 2], 6, Some(&[3]), HEADER_LEN + 9).is_err());
    }

    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};

    #[test]
    fn held_input_survives_the_trip() {
        let mut held = HeldInput { mouse_buttons: 5, ..Default::default() };
        for code in [17, 42, 30, 17] {
            held.set_key(code, true);
        }
        held.set_key(42, false);
        held.set_key(99, false);
        assert_eq!(held.keys().collect::<Vec<_>>(), [17, 30]);
        let mut buf = Vec::new();
        InputEvent::Held(held).encode(&mut buf);
        let Ok(InputEvent::Held(back)) = InputEvent::decode(&buf) else { panic!("{buf:?}") };
        assert_eq!((back.mouse_buttons, back.keys().collect::<Vec<_>>()), (5, vec![17, 30]));
        // More fingers than anyone has, and nothing at all.
        (1..60).for_each(|code| held.set_key(code, true));
        assert_eq!(held.keys().count(), HeldInput::MAX_KEYS);
        assert_eq!(InputEvent::decode(&[4, 0]).unwrap(), InputEvent::Held(HeldInput::default()));
    }

    #[test]
    fn the_pointer_position_travels_behind_what_older_builds_read() {
        let mouse = |at| InputEvent::Mouse { dx: -3, dy: 7, wheel_y: -1, buttons: 1, at };
        for at in [None, Some((0, 65535)), Some((32768, 12))] {
            let mut buf = Vec::new();
            mouse(at).encode(&mut buf);
            assert_eq!(InputEvent::decode(&buf).unwrap(), mouse(at));
            // What a build before the position reads: the first seven bytes, the same as ever.
            assert_eq!(InputEvent::decode(&buf[..7]).unwrap(), mouse(None));
        }
    }

    #[test]
    fn nack_roundtrip() {
        let pkt = encode_nack(77, 1234, &[2, 5, 19]);
        let (pt, sid, body) = parse_header(&pkt).unwrap();
        assert_eq!(pt, PacketType::Nack);
        assert_eq!(sid, 77);
        let (fid, shards) = decode_nack(body).unwrap();
        assert_eq!(fid, 1234);
        assert_eq!(shards, vec![2, 5, 19]);
    }

    #[test]
    fn nack_accepts_both_the_repair_limit_and_legacy_wire_limit() {
        assert_eq!((EFFECTIVE_NACK_SHARDS, MAX_NACK_SHARDS), (48, 64));
        for count in [EFFECTIVE_NACK_SHARDS, MAX_NACK_SHARDS] {
            let wanted: Vec<u16> = (0..count as u16).collect();
            let pkt = encode_nack(1, 9, &wanted);
            assert_eq!(decode_nack(parse_header(&pkt).unwrap().2).unwrap(), (9, wanted));
        }
    }

    #[test]
    fn migrate_ping_authenticates_session_timestamp_and_flags() {
        let sid = 0x1234_5678;
        let ts = 0x0123_4567_89ab_cdef;
        let auth_key = "route key";
        let legacy = encode_ping(sid, ts);
        let (_, _, legacy_body) = parse_header(&legacy).unwrap();
        assert_eq!(legacy_body.len(), 8);
        assert_eq!(decode_ping_ex(legacy_body).unwrap(), (ts, 0, None));

        let pkt = encode_ping_migrate(sid, ts, auth_key);
        let (pt, actual_sid, body) = parse_header(&pkt).unwrap();
        assert_eq!((pt, actual_sid, body.len()), (PacketType::Ping, sid, 25));
        assert_eq!(decode_ping_pong(body).unwrap(), ts);
        assert_eq!(decode_ping_ex(&body[..9]).unwrap(), (ts, PING_FLAG_MIGRATE, None));
        let (actual_ts, flags, tag) = decode_ping_ex(body).unwrap();
        let tag = tag.unwrap();
        assert_eq!((actual_ts, flags), (ts, PING_FLAG_MIGRATE));
        let nonce = [0x78, 0x56, 0x34, 0x12, 0xef, 0xcd, 0xab, 0x89, 0x67, 0x45, 0x23, 0x01, 0, 0, 0, 0];
        assert_eq!(tag, handshake_tag(auth_key, "ROAM", &nonce, &[PING_FLAG_MIGRATE]));
        assert!(verify_ping_migrate(auth_key, sid, ts, flags, &tag));
        assert!(!verify_ping_migrate(auth_key, sid + 1, ts, flags, &tag));
        assert!(!verify_ping_migrate(auth_key, sid, ts + 1, flags, &tag));
        assert!(!verify_ping_migrate(auth_key, sid, ts, flags ^ 2, &tag));
        let mut forged = tag;
        forged[0] ^= 1;
        assert!(!verify_ping_migrate(auth_key, sid, ts, flags, &forged));
        for len in (0..8).chain(10..25) {
            assert!(decode_ping_ex(&body[..len]).is_err(), "accepted {len} bytes");
        }
        let mut extended = body.to_vec();
        extended.push(0xff);
        assert_eq!(decode_ping_ex(&extended).unwrap(), (ts, flags, Some(tag)));
    }

    #[test]
    fn pong_endpoints_roundtrip() {
        let eps = vec![
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 168, 5, 13), 47998)),
            SocketAddr::V6(SocketAddrV6::new(
                "2403:581b:8899::1".parse::<Ipv6Addr>().unwrap(),
                47998,
                0,
                0,
            )),
        ];
        let pkt = encode_pong_with_endpoints(0, 999_123, &eps);
        let (pt, _, body) = parse_header(&pkt).unwrap();
        assert_eq!(pt, PacketType::Pong);
        let (ts, decoded) = decode_pong_endpoints(body).unwrap();
        assert_eq!(ts, 999_123);
        assert_eq!(decoded, eps);
    }

    #[test]
    fn session_pong_carries_the_game_frame_rate() {
        for (fps, expected) in [(33, Some(33)), (0, None)] {
            let pkt = encode_pong(5, 77, fps);
            let (_, _, body) = parse_header(&pkt).unwrap();
            assert_eq!((decode_ping_pong(body).unwrap(), decode_pong_game_fps(body)), (77, expected));
            assert_eq!(decode_pong_endpoints(body).unwrap().1, vec![]);
            assert_eq!(decode_pong_game_fps(&body[..9]), None);
        }
    }

    #[test]
    fn pong_flags_roundtrip_and_legacy_defaults() {
        let legacy = encode_pong(5, 77, 90);
        let (_, _, body) = parse_header(&legacy).unwrap();
        assert_eq!(body.len(), 10);
        assert_eq!(decode_pong_flags(body), 0);
        assert_eq!(decode_pong_flags(&body[..8]), 0);

        let pkt = encode_pong_with_flags(5, 77, 901, PONG_FLAG_ROUTE_ACTIVE);
        let (pt, sid, body) = parse_header(&pkt).unwrap();
        assert_eq!((pt, sid, body.len()), (PacketType::Pong, 5, 11));
        assert_eq!(decode_ping_pong(body).unwrap(), 77);
        assert_eq!(&body[8..10], &901u16.to_le_bytes());
        assert_eq!(decode_pong_flags(body), PONG_FLAG_ROUTE_ACTIVE);
    }

    #[test]
    fn hello_probe_rtt_is_an_optional_trailing_field() {
        let hello = HelloPayload {
            width: 1920,
            height: 1080,
            fps: 90,
            preferred_codec: VideoCodec::Hevc,
            max_bitrate_kbps: 24_000,
            nonce: [7; 16],
            auth_tag: [9; 16],
        };
        let legacy = encode_hello(&hello);
        assert_eq!(legacy.len(), HEADER_LEN + 43);
        assert_eq!(legacy, encode_hello_with_rtt(&hello, None));

        let pkt = encode_hello_with_rtt(&hello, Some(140_000));
        let (pt, sid, body) = parse_header(&pkt).unwrap();
        assert_eq!((pt, sid, body.len()), (PacketType::Hello, 0, 47));
        assert_eq!(&pkt[..legacy.len()], &legacy);
        assert_eq!(&body[43..47], &140_000u32.to_le_bytes());
        assert_eq!(encode_hello(&decode_hello(body).unwrap()), legacy);
        let (decoded, rtt) = decode_hello_with_rtt(body).unwrap();
        assert_eq!(encode_hello_with_rtt(&decoded, rtt), pkt);
        for len in 43..47 {
            let (decoded, rtt) = decode_hello_with_rtt(&body[..len]).unwrap();
            assert_eq!(rtt, None);
            assert_eq!(encode_hello(&decoded), legacy);
        }
    }

    #[test]
    fn bitrate_cap_request_and_ack_roundtrip() {
        let legacy = encode_set_bitrate_cap(7, 12_000);
        let (pt, sid, legacy_body) = parse_header(&legacy).unwrap();
        assert_eq!((pt, sid, legacy_body.len()), (PacketType::SetBitrateCap, 7, 4));
        assert_eq!(decode_set_bitrate_cap_with_id(legacy_body).unwrap(), (12_000, 0));

        let pkt = encode_set_bitrate_cap_with_id(7, 12_000, 42);
        let (_, _, body) = parse_header(&pkt).unwrap();
        assert_eq!(body.len(), 8);
        assert_eq!(&pkt[..legacy.len()], &legacy);
        assert_eq!(decode_set_bitrate_cap(body).unwrap(), 12_000);
        assert_eq!(decode_set_bitrate_cap_with_id(body).unwrap(), (12_000, 42));
        for len in (0..4).chain(5..8) {
            assert!(decode_set_bitrate_cap_with_id(&body[..len]).is_err());
        }
        let mut extended = body.to_vec();
        extended.push(0xff);
        assert_eq!(decode_set_bitrate_cap_with_id(&extended).unwrap(), (12_000, 42));

        let ack = encode_bitrate_cap_ack(7, 42, 10_000, 2_500, 10_000);
        let (pt, sid, body) = parse_header(&ack).unwrap();
        assert_eq!((pt, sid, body.len()), (PacketType::BitrateCapAck, 7, 16));
        assert_eq!(ack[3], 29);
        assert_eq!(decode_bitrate_cap_ack(body).unwrap(), (42, 10_000, 2_500, 10_000));
        assert!(decode_bitrate_cap_ack(&body[..15]).is_err());
    }

    #[test]
    fn feedback_roundtrip_and_old_client_compat() {
        for queue_min_us in [Some(0), Some(12_345), None] {
            let fb = FeedbackPayload { rtt_us: 7, delay_delta_us: 900, queue_min_us, ..Default::default() };
            let pkt = encode_feedback(3, &fb);
            let (_, _, body) = parse_header(&pkt).unwrap();
            assert_eq!(decode_feedback(body).unwrap().queue_min_us, queue_min_us);
            // A client without the field falls back to its average queue delay.
            let old = decode_feedback(&body[..FeedbackPayload::BASE_LEN]).unwrap();
            assert_eq!(old.queue_min_us, Some(900));
        }
    }

    #[test]
    fn redundant_audio_roundtrip() {
        let pkt = encode_audio_frame_redundant(42, 10, 5000, &[1, 2, 3, 4], Some(&[9, 8, 7]));
        let (pt, sid, body) = parse_header(&pkt).unwrap();
        assert_eq!(pt, PacketType::AudioFrameRedundant);
        assert_eq!(sid, 42);
        let (seq, ts, cur, prev) = decode_audio_frame_redundant(body).unwrap();
        assert_eq!(seq, 10);
        assert_eq!(ts, 5000);
        assert_eq!(cur, &[1, 2, 3, 4]);
        assert_eq!(prev, Some(&[9u8, 8, 7][..]));
    }

    #[test]
    fn rumble_roundtrip() {
        let pkt = encode_rumble(99, 45_000, 18_500, 350);
        let (pt, sid, body) = parse_header(&pkt).unwrap();
        assert_eq!(pt, PacketType::Rumble);
        assert_eq!(sid, 99);
        assert_eq!(decode_rumble(body).unwrap(), (45_000, 18_500, 350));
    }

    #[test]
    fn launcher_protocol_roundtrip() {
        let list = LauncherAppList {
            host_name: "cachyos".to_string(),
            running_app_id: 730,
            apps: vec![
                LauncherApp {
                    app_id: 0,
                    name: "Desktop".to_string(),
                    last_played: 0,
                    has_cover: false,
                    is_running: false,
                },
                LauncherApp {
                    app_id: 730,
                    name: "Counter-Strike 2".to_string(),
                    last_played: 1_796_483_749,
                    has_cover: true,
                    is_running: true,
                },
            ],
        };
        let encoded = list.encode();
        let decoded = LauncherAppList::decode(&encoded).unwrap();
        assert_eq!(decoded, list);

        let nonce = [7u8; 16];
        let tag = [9u8; 16];
        let req = encode_app_list_req(&nonce, &tag);
        let (pt, _, body) = parse_header(&req).unwrap();
        assert_eq!(pt, PacketType::AppListReq);
        assert_eq!(decode_app_list_req(body).unwrap(), (nonce, tag));

        let ack = encode_launch_app_ack(730, true, &nonce, &tag, "Launching Counter-Strike 2");
        let (pt, _, body) = parse_header(&ack).unwrap();
        assert_eq!(pt, PacketType::LaunchAppAck);
        let (aid, ok, rn, rt, msg) = decode_launch_app_ack(body).unwrap();
        assert_eq!((aid, ok, rn, rt, msg.as_str()), (730, true, nonce, tag, "Launching Counter-Strike 2"));

        // Verify 10-bit HEVC10 codec wire roundtrip in Hello & Welcome
        let hello = HelloPayload {
            width: 1920,
            height: 1080,
            fps: 90,
            preferred_codec: VideoCodec::Hevc10,
            max_bitrate_kbps: 120_000,
            nonce,
            auth_tag: tag,
        };
        let hpkt = encode_hello(&hello);
        let (pt, _, hbody) = parse_header(&hpkt).unwrap();
        assert_eq!(pt, PacketType::Hello);
        let hdec = decode_hello(hbody).unwrap();
        assert_eq!(hdec.preferred_codec, VideoCodec::Hevc10);
        assert_eq!(hdec.max_bitrate_kbps, 120_000);
    }

    #[test]
    fn packets_from_another_build_are_recognised() {
        let mut ping = encode_ping(0, 1);
        assert_eq!(foreign_protocol_version(&ping), None);
        ping[2] = PROTOCOL_VERSION - 1;
        assert_eq!(foreign_protocol_version(&ping), Some(PROTOCOL_VERSION - 1));
        assert!(parse_header(&ping).is_err());
        ping[0] = 0;
        assert_eq!(foreign_protocol_version(&ping), None);
        assert_eq!(foreign_protocol_version(&[0x53, 0x44]), None);
    }

    #[test]
    fn nack_deduplicates_and_rejects_oversized_count() {
        let mut body = vec![0u8; 5 + 4];
        body[0..4].copy_from_slice(&12u32.to_le_bytes());
        body[4] = 2;
        body[5..7].copy_from_slice(&5u16.to_le_bytes());
        body[7..9].copy_from_slice(&5u16.to_le_bytes());
        let (fid, shards) = decode_nack(&body).unwrap();
        assert_eq!(fid, 12);
        assert_eq!(shards, vec![5]);

        let mut too_many = vec![0u8; 5 + (MAX_NACK_SHARDS + 1) * 2];
        too_many[4] = (MAX_NACK_SHARDS + 1) as u8;
        assert!(decode_nack(&too_many).is_err());
    }

    #[test]
    fn utf8_truncation_stays_valid_and_feedback_rejects_partial_extension() {
        let long_cjk = "あ".repeat(100); // 300 bytes
        let ack = encode_launch_app_ack(1, true, &[0; 16], &[0; 16], &long_cjk);
        let (_, _, body) = parse_header(&ack).unwrap();
        let (_, _, _, _, msg) = decode_launch_app_ack(body).unwrap();
        assert!(!msg.contains('\u{FFFD}'));
        assert!(msg.len() <= 256);

        let partial_fb = vec![0u8; FeedbackPayload::BASE_LEN + 2];
        assert!(decode_feedback(&partial_fb).is_err());
    }

    const PSK: &str = "correct horse";

    fn settings_body(pkt: &[u8], expected: PacketType) -> &[u8] {
        let (pt, sid, body) = parse_header(pkt).unwrap();
        assert_eq!((pt, sid), (expected, 0));
        body
    }

    /// A request body with `action` and `value` as given, tagged correctly, as a client with the key could build.
    fn tagged_req_body(action: u8, value: u8) -> Vec<u8> {
        let mut signed = vec![action, value];
        signed.extend_from_slice(&[3; 16]);
        let nonce = [4u8; 16];
        let tag = handshake_tag(PSK, "SETTINGS", &nonce, &signed);
        [signed, nonce.to_vec(), tag.to_vec()].concat()
    }

    /// A reply body with the reason bytes and their stated length as given, tagged correctly.
    fn tagged_reply_body(flags: u8, reason_len: u8, reason: &[u8]) -> Vec<u8> {
        let nonce = [5u8; 16];
        let mut signed = vec![flags];
        signed.extend_from_slice(&[6; 16]);
        signed.push(reason_len);
        signed.extend_from_slice(reason);
        let tag = handshake_tag(PSK, "SETTINGS_REPLY", &nonce, &signed);
        [nonce.to_vec(), signed, tag.to_vec()].concat()
    }

    #[test]
    fn settings_request_roundtrip_for_every_action() {
        for action in [
            SettingsAction::Get,
            SettingsAction::Web(true),
            SettingsAction::Web(false),
            SettingsAction::Virtual(true),
            SettingsAction::Virtual(false),
        ] {
            let req = SettingsRequest { action, challenge: [9; 16], nonce: [1; 16] };
            let pkt = encode_settings_req(PSK, &req);
            assert_eq!(pkt.len(), HEADER_LEN + SETTINGS_REQ_LEN);
            assert_eq!(decode_settings_req(PSK, settings_body(&pkt, PacketType::SettingsReq)).unwrap(), req);
        }
    }

    #[test]
    fn settings_reply_roundtrip_with_and_without_a_reason() {
        for (web, virtual_display, failed, stale, reason) in [
            (true, false, false, false, ""),
            (false, true, true, false, "the browser server did not start: port 47990 is taken"),
            (true, true, false, true, "expired"),
        ] {
            let reply = SettingsReply {
                nonce: [2; 16],
                web,
                virtual_display,
                failed,
                stale,
                challenge: [8; 16],
                reason: reason.to_string(),
            };
            let pkt = encode_settings_reply(PSK, &reply);
            assert_eq!(decode_settings_reply(PSK, settings_body(&pkt, PacketType::SettingsReply)).unwrap(), reply);
        }
    }

    #[test]
    fn settings_reply_cuts_a_long_reason_on_a_character_boundary() {
        let reply = SettingsReply {
            nonce: [2; 16],
            web: false,
            virtual_display: false,
            failed: true,
            stale: false,
            challenge: [0; 16],
            reason: "é".repeat(100), // 200 bytes, two each
        };
        let pkt = encode_settings_reply(PSK, &reply);
        let back = decode_settings_reply(PSK, settings_body(&pkt, PacketType::SettingsReply)).unwrap();
        assert_eq!(back.reason, "é".repeat(MAX_SETTINGS_REASON / 2));
        let odd = SettingsReply { reason: format!("x{}", "é".repeat(100)), ..reply };
        let pkt = encode_settings_reply(PSK, &odd);
        let back = decode_settings_reply(PSK, settings_body(&pkt, PacketType::SettingsReply)).unwrap();
        assert_eq!(back.reason, format!("x{}", "é".repeat(MAX_SETTINGS_REASON / 2 - 1)));
    }

    #[test]
    fn settings_packets_refuse_another_key_and_any_changed_byte() {
        let req = SettingsRequest { action: SettingsAction::Web(false), challenge: [9; 16], nonce: [1; 16] };
        let pkt = encode_settings_req(PSK, &req);
        let body = settings_body(&pkt, PacketType::SettingsReq);
        assert!(decode_settings_req("another key", body).is_err());
        for i in 0..body.len() {
            let mut bent = body.to_vec();
            bent[i] ^= 0x01;
            assert!(decode_settings_req(PSK, &bent).is_err(), "request byte {i} changed and still accepted");
        }

        let reply = SettingsReply {
            nonce: [2; 16],
            web: true,
            virtual_display: false,
            failed: false,
            stale: false,
            challenge: [8; 16],
            reason: "ok".into(),
        };
        let pkt = encode_settings_reply(PSK, &reply);
        let body = settings_body(&pkt, PacketType::SettingsReply);
        assert!(decode_settings_reply("another key", body).is_err());
        for i in 0..body.len() {
            let mut bent = body.to_vec();
            bent[i] ^= 0x01;
            assert!(decode_settings_reply(PSK, &bent).is_err(), "reply byte {i} changed and still accepted");
        }
    }

    #[test]
    fn settings_tags_do_not_cross_domains() {
        // A launch request's tag over the same bytes does not make a settings request, and a request is no reply.
        let mut body = tagged_req_body(1, 1);
        let launch_tag = handshake_tag(PSK, "LAUNCH", &[4; 16], &body[..18]);
        body[34..].copy_from_slice(&launch_tag);
        assert!(decode_settings_req(PSK, &body).is_err());
        let req = encode_settings_req(PSK, &SettingsRequest {
            action: SettingsAction::Get,
            challenge: [0; 16],
            nonce: [1; 16],
        });
        assert!(decode_settings_reply(PSK, &req[HEADER_LEN..]).is_err());
    }

    #[test]
    fn settings_packets_refuse_truncated_and_oversized_bodies() {
        let req = encode_settings_req(PSK, &SettingsRequest {
            action: SettingsAction::Virtual(true),
            challenge: [9; 16],
            nonce: [1; 16],
        });
        let body = settings_body(&req, PacketType::SettingsReq);
        for len in 0..body.len() {
            assert!(decode_settings_req(PSK, &body[..len]).is_err(), "request cut to {len} bytes accepted");
        }
        assert!(decode_settings_req(PSK, &[body, &[0]].concat()).is_err());

        let reply = encode_settings_reply(PSK, &SettingsReply {
            nonce: [2; 16],
            web: true,
            virtual_display: true,
            failed: true,
            stale: false,
            challenge: [8; 16],
            reason: "no".into(),
        });
        let body = settings_body(&reply, PacketType::SettingsReply);
        for len in 0..body.len() {
            assert!(decode_settings_reply(PSK, &body[..len]).is_err(), "reply cut to {len} bytes accepted");
        }
        assert!(decode_settings_reply(PSK, &[body, &[0]].concat()).is_err());
        // A stated reason past the limit is refused even when the bytes and a valid tag are there.
        let long = vec![b'a'; MAX_SETTINGS_REASON + 1];
        assert!(decode_settings_reply(PSK, &tagged_reply_body(0, long.len() as u8, &long)).is_err());
        let longest = vec![b'a'; MAX_SETTINGS_REASON];
        assert!(decode_settings_reply(PSK, &tagged_reply_body(0, longest.len() as u8, &longest)).is_ok());
    }

    #[test]
    fn settings_packets_refuse_malformed_fields_even_when_tagged() {
        assert_eq!(decode_settings_req(PSK, &tagged_req_body(2, 0)).unwrap().action, SettingsAction::Virtual(false));
        // Unknown action, a value other than 0 and 1, and a read that carries a value.
        for (action, value) in [(3, 0), (255, 1), (1, 2), (2, 255), (0, 1)] {
            assert!(decode_settings_req(PSK, &tagged_req_body(action, value)).is_err(), "{action}/{value}");
        }
        // A reason that is not UTF-8.
        assert!(decode_settings_reply(PSK, &tagged_reply_body(0, 2, &[0xC3, 0x28])).is_err());
        // Flags a later host may add are ignored, the known ones still read.
        let reply = decode_settings_reply(PSK, &tagged_reply_body(0xF0 | SETTINGS_FLAG_VIRTUAL, 0, &[])).unwrap();
        assert!(reply.virtual_display && !reply.web && !reply.failed && !reply.stale);
    }

    #[test]
    fn settings_types_are_new_numbers_and_older_types_keep_theirs() {
        assert_eq!(PacketType::from_u8(20).unwrap(), PacketType::LaunchAppAck);
        assert_eq!(PacketType::from_u8(21).unwrap(), PacketType::SettingsReq);
        assert_eq!(PacketType::from_u8(22).unwrap(), PacketType::SettingsReply);
        assert_eq!(PacketType::from_u8(23).unwrap(), PacketType::DiscoverReq);
        assert!(PacketType::from_u8(32).is_err());
    }

    /// The body of `pkt`, checking its header.
    fn lan_body(pkt: &[u8], expected: PacketType) -> &[u8] {
        let (pt, sid, body) = parse_header(pkt).unwrap();
        assert_eq!((pt, sid), (expected, 0));
        body
    }

    /// Every shorter cut of `body`, and `body` with a byte more, is refused by `decode`.
    fn refuses_cuts_and_extras<T>(body: &[u8], decode: impl Fn(&[u8]) -> Result<T>) {
        for len in 0..body.len() {
            assert!(decode(&body[..len]).is_err(), "cut to {len} of {} bytes accepted", body.len());
        }
        assert!(decode(&[body, &[0]].concat()).is_err(), "a trailing byte accepted");
    }

    fn refuses_bad_update_tags<T>(body: &[u8], decode: impl Fn(&str, &[u8]) -> Result<T>, other_domain: &str) {
        assert!(decode("wrong PSK", body).is_err());
        for i in 0..body.len() {
            let mut tampered = body.to_vec();
            tampered[i] ^= 1;
            assert!(decode(PSK, &tampered).is_err(), "changed update byte {i} accepted");
        }
        let tag_at = body.len() - 16;
        let tag = handshake_tag(PSK, other_domain, body[..16].try_into().unwrap(), &body[16..tag_at]);
        assert!(decode(PSK, &[&body[..tag_at], &tag].concat()).is_err());
    }

    #[test]
    fn update_info_packets_round_trip_and_authenticate_all_fields() {
        assert_eq!(PacketType::from_u8(30).unwrap(), PacketType::UpdateInfoReq);
        assert_eq!(PacketType::from_u8(31).unwrap(), PacketType::UpdateInfoReply);
        let mut req = UpdateInfoReqPayload {
            client_version: "é".repeat(16), target: "linux-aarch64".into(), nonce: [2; 16], auth_tag: [0; 16],
        };
        let pkt = encode_update_info_req(PSK, &req).unwrap();
        let body = lan_body(&pkt, PacketType::UpdateInfoReq);
        req.auth_tag = body[body.len() - 16..].try_into().unwrap();
        assert_eq!(decode_update_info_req(PSK, body).unwrap(), req);
        refuses_cuts_and_extras(body, |b| decode_update_info_req(PSK, b));
        refuses_bad_update_tags(body, decode_update_info_req, UPDATE_REPLY_DOMAIN);
        req.target = "a".repeat(33);
        assert!(encode_update_info_req(PSK, &req).is_err());

        let mut reply = UpdateInfoReplyPayload {
            host_version: "0.2.0".into(), host_protocol: PROTOCOL_VERSION, latest_version: Some("0.3.0".into()),
            ota_available: true, ota_port: 47990, ota_size: 0x123456789, ota_blake3: [3; 32],
            ota_cert_sha256: [4; 32], nonce: req.nonce, auth_tag: [0; 16],
        };
        for (latest_version, ota_available) in [(Some("0.3.0".into()), true), (None, false)] {
            reply.latest_version = latest_version;
            reply.ota_available = ota_available;
            let pkt = encode_update_info_reply(PSK, &reply).unwrap();
            let body = lan_body(&pkt, PacketType::UpdateInfoReply);
            reply.auth_tag = body[body.len() - 16..].try_into().unwrap();
            assert_eq!(decode_update_info_reply(PSK, body).unwrap(), reply);
            refuses_cuts_and_extras(body, |b| decode_update_info_reply(PSK, b));
            refuses_bad_update_tags(body, decode_update_info_reply, UPDATE_REQ_DOMAIN);
        }
        reply.latest_version = Some("é".repeat(17));
        assert!(encode_update_info_reply(PSK, &reply).is_err());
    }

    #[test]
    fn update_info_packets_reject_malformed_signed_fields() {
        let tagged = |domain: &str, fields: &[u8]| {
            let nonce = [1; 16];
            let tag = handshake_tag(PSK, domain, &nonce, fields);
            [&nonce[..], fields, &tag].concat()
        };
        let oversized = [33; 35];
        for fields in [&[1, 0xff, 0][..], &oversized, &[0, 0, 9]] {
            assert!(decode_update_info_req(PSK, &tagged(UPDATE_REQ_DOMAIN, fields)).is_err());
        }
        let mut reply = [0; 4 + 2 + 8 + 32 + 32];
        for index in [2, 3] {
            reply[index] = 2;
            assert!(decode_update_info_reply(PSK, &tagged(UPDATE_REPLY_DOMAIN, &reply)).is_err());
            reply[index] = 0;
        }
        assert!(decode_update_info_reply(PSK, &tagged(UPDATE_REPLY_DOMAIN, &[1, 0xff])).is_err());
        assert!(decode_update_info_reply(PSK, &tagged(UPDATE_REPLY_DOMAIN, &[&reply[..], &[0]].concat())).is_err());
    }

    fn sample_endpoints() -> Vec<SocketAddr> {
        vec![
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 168, 5, 13), 47998)),
            SocketAddr::V6(SocketAddrV6::new("2403:581b:8899::1".parse::<Ipv6Addr>().unwrap(), 47998, 0, 0)),
        ]
    }

    #[test]
    fn discovery_packets_round_trip_and_refuse_malformed_bodies() {
        let req = encode_discover_req(&[7; 16]);
        assert_eq!(req.len(), HEADER_LEN + 16);
        let body = lan_body(&req, PacketType::DiscoverReq);
        assert_eq!(decode_discover_req(body).unwrap(), [7; 16]);
        refuses_cuts_and_extras(body, decode_discover_req);

        let reply = DiscoverReply {
            nonce: [7; 16],
            host_id: [8; 16],
            udp_port: 47998,
            web_port: 47990,
            flags: DISCOVER_FLAG_WEB_ENABLED | DISCOVER_FLAG_PAIRING_AVAILABLE,
            host_name: "Den PC".into(),
            endpoints: sample_endpoints(),
        };
        let pkt = encode_discover_reply(&reply);
        let body = lan_body(&pkt, PacketType::DiscoverReply);
        assert_eq!(decode_discover_reply(body).unwrap(), reply);
        refuses_cuts_and_extras(body, decode_discover_reply);

        // A long name is cut on a character boundary, endpoints past six are left out.
        let long = DiscoverReply {
            host_name: "é".repeat(40),
            endpoints: vec![sample_endpoints()[0]; MAX_DISCOVER_ENDPOINTS + 3],
            ..reply.clone()
        };
        let back = decode_discover_reply(lan_body(&encode_discover_reply(&long), PacketType::DiscoverReply)).unwrap();
        assert_eq!(back.host_name, "é".repeat(MAX_DISCOVER_HOST_NAME / 2));
        assert_eq!(back.endpoints.len(), MAX_DISCOVER_ENDPOINTS);

        // Hand-built bodies over the limits, an unknown address family, and a name that is not UTF-8.
        let head = |name: &[u8]| {
            let mut b = vec![0u8; 16 + 16 + 2 + 2 + 1];
            b.push(name.len() as u8);
            b.extend_from_slice(name);
            b
        };
        let mut long_name = head(&[b'a'; MAX_DISCOVER_HOST_NAME + 1]);
        long_name.push(0);
        assert!(decode_discover_reply(&long_name).is_err());
        let mut bad_utf8 = head(&[0xC3, 0x28]);
        bad_utf8.push(0);
        assert!(decode_discover_reply(&bad_utf8).is_err());
        let mut seven = head(b"pc");
        seven.push(7);
        for _ in 0..7 {
            seven.extend_from_slice(&[4, 10, 0, 0, 1, 0x7e, 0xbb]);
        }
        assert!(decode_discover_reply(&seven).is_err(), "more than six endpoints");
        let mut family = head(b"pc");
        family.extend_from_slice(&[1, 5, 10, 0, 0, 1, 0x7e, 0xbb]);
        assert!(decode_discover_reply(&family).is_err(), "unknown family");
    }

    #[test]
    fn pair_init_and_confirm_round_trip_and_refuse_malformed_bodies() {
        for kind in [PairDeviceKind::SteamDeck, PairDeviceKind::Desktop, PairDeviceKind::Other] {
            let init = PairInit { client_nonce: [1; 16], client_pubkey: [2; 32], device_kind: kind, device_name: "Deck".into() };
            let pkt = encode_pair_init(&init);
            let body = lan_body(&pkt, PacketType::PairInit);
            assert_eq!(decode_pair_init(body).unwrap(), init);
            refuses_cuts_and_extras(body, decode_pair_init);
        }
        let init = PairInit {
            client_nonce: [1; 16],
            client_pubkey: [2; 32],
            device_kind: PairDeviceKind::Other,
            device_name: "あ".repeat(20),
        };
        let back = decode_pair_init(lan_body(&encode_pair_init(&init), PacketType::PairInit)).unwrap();
        assert_eq!(back.device_name, "あ".repeat(MAX_PAIR_DEVICE_NAME / 3));
        let mut body = vec![0u8; 16 + 32];
        body.push(3);
        body.push(0);
        assert!(decode_pair_init(&body).is_err(), "unknown device kind");
        let mut body = vec![0u8; 16 + 32 + 1];
        body.push((MAX_PAIR_DEVICE_NAME + 1) as u8);
        body.extend(std::iter::repeat_n(b'a', MAX_PAIR_DEVICE_NAME + 1));
        assert!(decode_pair_init(&body).is_err(), "name over the limit");

        let confirm = PairConfirm { client_nonce: [3; 16], client_proof: [4; 32] };
        let pkt = encode_pair_confirm(&confirm);
        assert_eq!(pkt.len(), HEADER_LEN + 48);
        let body = lan_body(&pkt, PacketType::PairConfirm);
        assert_eq!(decode_pair_confirm(body).unwrap(), confirm);
        refuses_cuts_and_extras(body, decode_pair_confirm);
    }

    #[test]
    fn pair_challenge_and_result_round_trip_and_refuse_malformed_bodies() {
        use PairChallengeStatus as C;
        for status in [C::Ok, C::Locked, C::TooSoon, C::Busy, C::Disabled, C::BadRequest] {
            let ch = PairChallenge {
                client_nonce: [1; 16],
                status,
                retry_after_secs: 90,
                host_id: [2; 16],
                host_pubkey: [3; 32],
                salt: [4; 16],
                host_name: "Den PC".into(),
                message: "Enter the code shown on the PC".into(),
            };
            let pkt = encode_pair_challenge(&ch);
            let body = lan_body(&pkt, PacketType::PairChallenge);
            assert_eq!(decode_pair_challenge(body).unwrap(), ch);
            refuses_cuts_and_extras(body, decode_pair_challenge);
        }
        let mut body = lan_body(
            &encode_pair_challenge(&PairChallenge {
                client_nonce: [1; 16],
                status: C::Ok,
                retry_after_secs: 0,
                host_id: [0; 16],
                host_pubkey: [0; 32],
                salt: [0; 16],
                host_name: String::new(),
                message: "x".repeat(MAX_PAIR_MESSAGE + 50),
            }),
            PacketType::PairChallenge,
        )
        .to_vec();
        assert_eq!(decode_pair_challenge(&body).unwrap().message.len(), MAX_PAIR_MESSAGE, "cut when sent");
        body[16] = 6;
        assert!(decode_pair_challenge(&body).is_err(), "unknown status");

        use PairResultStatus as R;
        for (status, bundle) in [(R::Paired, vec![9u8; 300]), (R::WrongCode, vec![]), (R::NoCode, vec![]), (R::Locked, vec![]), (R::Error, vec![])] {
            let res = PairResult {
                client_nonce: [5; 16],
                status,
                tries_left: 3,
                retry_after_secs: 600,
                message: "Wrong code".into(),
                encrypted_bundle: bundle,
            };
            let pkt = encode_pair_result(&res).unwrap();
            let body = lan_body(&pkt, PacketType::PairResult);
            assert_eq!(decode_pair_result(body).unwrap(), res);
            refuses_cuts_and_extras(body, decode_pair_result);
        }
        let largest = PairResult {
            client_nonce: [5; 16],
            status: R::Paired,
            tries_left: 0,
            retry_after_secs: 0,
            message: String::new(),
            encrypted_bundle: vec![1; MAX_PAIR_BUNDLE],
        };
        assert!(encode_pair_result(&largest).is_ok());
        let over = PairResult { encrypted_bundle: vec![1; MAX_PAIR_BUNDLE + 1], ..largest };
        assert!(encode_pair_result(&over).is_err());
        // A stated bundle length past the limit is refused even when the bytes are there.
        let mut body = vec![0u8; 16 + 1 + 1 + 4 + 1];
        body.extend_from_slice(&((MAX_PAIR_BUNDLE + 1) as u16).to_le_bytes());
        body.extend(std::iter::repeat_n(0, MAX_PAIR_BUNDLE + 1));
        assert!(decode_pair_result(&body).is_err());
        let mut body = vec![0u8; 16];
        body.extend_from_slice(&[5, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert!(decode_pair_result(&body).is_err(), "unknown status");
    }

    #[test]
    fn lan_types_are_new_numbers() {
        for (n, t) in [
            (23, PacketType::DiscoverReq),
            (24, PacketType::DiscoverReply),
            (25, PacketType::PairInit),
            (26, PacketType::PairChallenge),
            (27, PacketType::PairConfirm),
            (28, PacketType::PairResult),
        ] {
            assert_eq!(PacketType::from_u8(n).unwrap(), t);
            assert_eq!(t as u8, n);
        }
    }

    #[test]
    fn hello_ex_supports_legacy_rtt_and_caps() {
        let hello = HelloPayload {
            width: 1920,
            height: 1080,
            fps: 60,
            preferred_codec: VideoCodec::Hevc10,
            max_bitrate_kbps: 40_000,
            nonce: [3u8; 16],
            auth_tag: [7u8; 16],
        };
        let p43 = encode_hello(&hello);
        let (_, _, b43) = parse_header(&p43).unwrap();
        assert_eq!(b43.len(), 43);
        assert_eq!(decode_hello_ex(b43).unwrap().1, None);
        assert_eq!(decode_hello_ex(b43).unwrap().2, 0);

        let p47 = encode_hello_with_rtt(&hello, Some(15_000));
        let (_, _, b47) = parse_header(&p47).unwrap();
        assert_eq!(b47.len(), 47);
        assert_eq!(decode_hello_ex(b47).unwrap().1, Some(15_000));
        assert_eq!(decode_hello_ex(b47).unwrap().2, 0);

        let p48 = encode_hello_ex(&hello, None, HELLO_CAP_AUTH_CTRL);
        let (_, _, b48) = parse_header(&p48).unwrap();
        assert_eq!(b48.len(), 48);
        let (_, rtt, caps) = decode_hello_ex(b48).unwrap();
        assert_eq!((rtt, caps), (None, HELLO_CAP_AUTH_CTRL));
    }

    #[test]
    fn auth_session_control_packets_round_trip() {
        let cn = [1u8; 16];
        let sn = [2u8; 16];
        let pkt = encode_disconnect_auth(55, "psk", &cn, &sn);
        let (_, sid, body) = parse_header(&pkt).unwrap();
        assert_eq!(sid, 55);
        let tag = decode_disconnect_tag(body).unwrap().unwrap();
        assert!(crate::crypto::verify_session_control_tag("psk", "DISCONNECT", 55, &cn, &sn, b"", &tag));
        assert!(decode_disconnect_tag(&[0u8; 4]).is_err());

        let pkt = encode_keyframe_req_auth(55, 123, "psk", &cn, &sn);
        let (_, _, body) = parse_header(&pkt).unwrap();
        let (frame, tag) = decode_keyframe_req_auth(body).unwrap();
        assert_eq!(frame, 123);
        assert!(crate::crypto::verify_session_control_tag("psk", "KEYFRAME", 55, &cn, &sn, &123u32.to_le_bytes(), &tag.unwrap()));
        assert!(decode_keyframe_req_auth(&[0u8; 8]).is_err());

        let pkt = encode_set_bitrate_cap_auth(55, 25_000, 9, "psk", &cn, &sn);
        let (_, _, body) = parse_header(&pkt).unwrap();
        let (kbps, req_id, tag) = decode_set_bitrate_cap_auth(body).unwrap();
        assert_eq!((kbps, req_id), (25_000, 9));
        assert!(crate::crypto::verify_session_control_tag("psk", "BITRATE_CAP", 55, &cn, &sn, &body[..8], &tag.unwrap()));
        assert!(decode_set_bitrate_cap_auth(&[0u8; 12]).is_err());
    }
}
