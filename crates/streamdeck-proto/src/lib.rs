pub mod abr;
pub mod crypto;
pub mod fec;
pub mod pacer;
pub mod packet;
pub mod pairing;
pub mod wifi;

pub const DEFAULT_PORT: u16 = 47998;
/// Keeps total UDP datagram well under 1232 bytes (IPv6 + WireGuard/Tailscale safe, zero fragmentation).
pub const MAX_SHARD_PAYLOAD: usize = 1140;
/// Bumped whenever host and client of different builds can no longer talk (v2: domain-separated
/// handshake tags, input key bound to both nonces), so a mismatch is reported as such, not as a bad PSK.
pub const PROTOCOL_VERSION: u8 = 2;
/// StreamDeck header + video shard header in front of every payload.
pub const VIDEO_SHARD_OVERHEAD: usize = packet::HEADER_LEN + packet::VideoShardHeader::LEN;
