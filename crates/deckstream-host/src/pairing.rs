//! LAN discovery and native pairing on the host's UDP port: a Deck (or desktop app) finds the host without being told
//! its address, and pairs with a six-digit code that the PC shows, getting a key of its own (`devices.json`).
//!
//! The protocol is in `deckstream_proto::pairing`. Here are the host's limits, the same as the browser's
//! (`web/auth.rs`): a code belongs to the address that asked for it (only that address can confirm it, so someone who
//! reads it off the screen cannot pair from elsewhere, nor use up its tries); it lives five minutes and takes five
//! tries; each address gets five wrong tries an hour and all addresses together fifty, after which pairing stops for
//! the rest of the hour; at most three codes wait at once; and one address gets at most one notification every thirty
//! seconds. Only local addresses (`web::is_local_peer`: LAN, link-local, loopback, Tailscale) may discover or pair.
//!
//! A wrong guess costs one try and leaks nothing: the code only enters a key derivation together with the X25519
//! secret, and the client proves it with a keyed hash the host checks in constant time.
//!
//! Codes and keys never reach the log. A code is shown as a desktop notification (and the terminal, when there is
//! one), and listed on the local control socket for the desktop app.

use crate::devices::{DeviceKind, DeviceStore, HostIdentity};
use deckstream_proto::packet::{
    DISCOVER_FLAG_PAIRING_AVAILABLE, DISCOVER_FLAG_STREAMING, DISCOVER_FLAG_WEB_ENABLED, DiscoverReply,
    MAX_DISCOVER_ENDPOINTS, MAX_DISCOVER_HOST_NAME, PacketType, PairChallenge, PairChallengeStatus, PairDeviceKind,
    PairInit, PairResult, PairResultStatus, decode_discover_req, decode_pair_confirm, decode_pair_init, encode_discover_reply,
    encode_pair_challenge, encode_pair_result,
};
use deckstream_proto::pairing::{
    PairBundle, PairKeypair, PairKeys, PairTranscriptParams, derive_pair_keys, encrypt_pair_bundle, generate_pin,
    random_bytes,
};
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

const CODE_LIFETIME: Duration = Duration::from_secs(5 * 60);
const TRIES_PER_CODE: u8 = 5;
const FAILURE_WINDOW: Duration = Duration::from_secs(60 * 60);
const FAILURES_PER_PEER: usize = 5;
/// A backstop for an attacker with many addresses (IPv6 hands out plenty).
const FAILURES_IN_ALL: usize = 50;
/// Each code is a notification over whatever runs on the PC, so one address gets at most one every this long.
const ANNOUNCE_EVERY: Duration = Duration::from_secs(30);
/// Codes waiting at once, one per address.
const LIVE_CODES: usize = 3;

/// Discovery replies (and refusals to addresses that may not pair) per second, per address and in all, so that the
/// host cannot be used to flood a forged source address.
const REPLIES_PER_PEER: f64 = 4.0;
const REPLIES_IN_ALL: f64 = 20.0;
/// Addresses the limiter remembers at once; an address whose bucket has refilled is forgotten first.
const TRACKED_PEERS: usize = 64;

/// A result is sent again, as it was, to a repeat of the confirm that earned it (its reply may have been lost on the
/// Wi-Fi, and the code is used up by then). Kept this long, this many at once.
const RESULT_KEPT: Duration = Duration::from_secs(60);
const RESULTS_KEPT: usize = 4;

fn wipe(bytes: &mut [u8]) {
    bytes.iter_mut().for_each(|b| *b = 0);
    std::hint::black_box(bytes);
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && std::hint::black_box(a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y))) == 0
}

impl From<PairDeviceKind> for DeviceKind {
    fn from(kind: PairDeviceKind) -> Self {
        match kind {
            PairDeviceKind::SteamDeck => Self::SteamDeck,
            PairDeviceKind::Desktop => Self::Desktop,
            PairDeviceKind::Other => Self::Other,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativePairError {
    /// The request itself is unusable (a bad name or public key). Costs no try.
    BadRequest(&'static str),
    /// No code is waiting for this address and exchange: start again.
    NoCode,
    WrongCode { tries_left: u8 },
    /// Too many wrong tries lately, from this address or all of them; pairing opens again after this long.
    Locked(Duration),
    /// The last notification for this address was too recent; a new code may be asked for after this long.
    TooSoon(Duration),
    /// Other devices' codes are waiting.
    Busy,
    /// The host failed (its random generator, say).
    Internal,
}

impl std::fmt::Display for NativePairError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadRequest(why) => write!(f, "Bad pairing request: {why}."),
            Self::NoCode => write!(f, "No code is waiting. Start pairing again."),
            Self::WrongCode { tries_left: 0 } => write!(f, "Wrong code. Start pairing again."),
            Self::WrongCode { tries_left } => write!(f, "Wrong code, {tries_left} tries left."),
            Self::Locked(d) => {
                write!(f, "Too many wrong codes. Pairing opens again in {} minutes.", d.as_secs().div_ceil(60).max(1))
            }
            Self::TooSoon(d) => write!(f, "Wait {} seconds before asking for a new code.", d.as_secs().max(1)),
            Self::Busy => write!(f, "Other devices are pairing. Try again in a few minutes."),
            Self::Internal => write!(f, "The PC could not start pairing."),
        }
    }
}

impl NativePairError {
    fn retry_after_secs(&self) -> u32 {
        match self {
            Self::Locked(d) | Self::TooSoon(d) => u32::try_from(d.as_secs().max(1)).unwrap_or(u32::MAX),
            _ => 0,
        }
    }
}

/// What `init` hands back: the host's half of the exchange, and the code to show on the PC if `announce`.
pub struct InitOutcome {
    pub host_pubkey: [u8; 32],
    pub salt: [u8; 16],
    pub code: String,
    pub announce: bool,
}

impl std::fmt::Debug for InitOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InitOutcome")
            .field("host_pubkey", &self.host_pubkey)
            .field("salt", &self.salt)
            .field("code", &"<redacted>")
            .field("announce", &self.announce)
            .finish()
    }
}

/// A confirmed exchange: the caller pairs the device and seals its bundle with `keys` and `transcript`.
#[derive(Debug)]
pub struct ConfirmedPair {
    pub device_name: String,
    pub device_kind: DeviceKind,
    pub keys: PairKeys,
    pub transcript: [u8; 32],
}

/// A code waiting for a device, for the local control socket only: whoever reads it could pair from that address.
#[derive(Clone, PartialEq, Eq, Serialize)]
pub struct PendingNativePairing {
    pub peer_ip: String,
    pub code: String,
    pub expires_in_secs: u64,
    pub device_name: String,
    pub device_kind: DeviceKind,
}

impl std::fmt::Debug for PendingNativePairing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingNativePairing")
            .field("peer_ip", &self.peer_ip)
            .field("code", &"<redacted>")
            .field("expires_in_secs", &self.expires_in_secs)
            .field("device_name", &self.device_name)
            .field("device_kind", &self.device_kind)
            .finish()
    }
}

/// The exchange waiting for one address. Its `Debug` leaves the code and the secret out; dropping it wipes them.
struct ActiveNativePair {
    client_nonce: [u8; 16],
    shared_secret: [u8; 32],
    transcript: [u8; 32],
    code: String,
    device_kind: DeviceKind,
    device_name: String,
    created: Instant,
    tries: u8,
}

impl std::fmt::Debug for ActiveNativePair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActiveNativePair")
            .field("client_nonce", &self.client_nonce)
            .field("shared_secret", &"<redacted>")
            .field("transcript", &self.transcript)
            .field("code", &"<redacted>")
            .field("device_kind", &self.device_kind)
            .field("device_name", &self.device_name)
            .field("created", &self.created)
            .field("tries", &self.tries)
            .finish()
    }
}

impl Drop for ActiveNativePair {
    fn drop(&mut self) {
        wipe(&mut self.shared_secret);
        let mut code = std::mem::take(&mut self.code).into_bytes();
        wipe(&mut code);
    }
}

#[derive(Debug, Default)]
struct Peer {
    pair: Option<ActiveNativePair>,
    failures: VecDeque<Instant>,
    announced: Option<Instant>,
}

/// Native pairing codes waiting, and the failures that limit guessing.
#[derive(Debug, Default)]
pub struct NativePairing {
    peers: HashMap<IpAddr, Peer>,
    failures: VecDeque<Instant>,
}

impl NativePairing {
    /// Starts (or refreshes) the exchange for the device at `peer_ip`. A request from an address that already has a
    /// code waiting gets a fresh exchange with the same code, announced again at most every thirty seconds; an
    /// unusable name or public key changes nothing and costs nothing.
    pub fn init(
        &mut self,
        peer_ip: IpAddr,
        request: &PairInit,
        host_id: [u8; 16],
        now: Instant,
    ) -> Result<InitOutcome, NativePairError> {
        let PairInit { client_nonce, ref client_pubkey, device_kind, ref device_name } = *request;
        let device_kind = DeviceKind::from(device_kind);
        let ip = peer_ip.to_canonical();
        self.tidy(now);
        self.check_lock(ip, now)?;
        let device_name =
            crate::devices::valid_name(device_name).map_err(|_| NativePairError::BadRequest("unusable device name"))?;
        // The exchange first: a key of small order is refused before anything is remembered.
        let keypair = PairKeypair::generate().map_err(|_| NativePairError::Internal)?;
        let host_pubkey = keypair.public_bytes();
        let mut shared_secret =
            keypair.agree(client_pubkey).map_err(|_| NativePairError::BadRequest("unusable public key"))?;
        let salt: [u8; 16] = match random_bytes() {
            Ok(salt) => salt,
            Err(_) => {
                wipe(&mut shared_secret);
                return Err(NativePairError::Internal);
            }
        };
        let transcript =
            PairTranscriptParams { client_nonce, host_id, client_pubkey: *client_pubkey, host_pubkey, salt }
                .transcript_hash();

        let live = self.peers.values().filter(|p| p.pair.is_some()).count();
        if let Some(peer) = self.peers.get_mut(&ip) {
            let since_announced = peer.announced.map(|t| now.saturating_duration_since(t));
            let may_announce = since_announced.is_none_or(|d| d >= ANNOUNCE_EVERY);
            if let Some(active) = peer.pair.as_mut() {
                // Same code, same lifetime and tries; a fresh exchange.
                active.client_nonce = client_nonce;
                active.shared_secret = shared_secret;
                active.transcript = transcript;
                active.device_kind = device_kind;
                active.device_name = device_name;
                let code = active.code.clone();
                wipe(&mut shared_secret);
                if may_announce {
                    peer.announced = Some(now);
                }
                return Ok(InitOutcome { host_pubkey, salt, code, announce: may_announce });
            }
            if let Some(since) = since_announced.filter(|_| !may_announce) {
                wipe(&mut shared_secret);
                return Err(NativePairError::TooSoon(ANNOUNCE_EVERY.saturating_sub(since)));
            }
        }
        if live >= LIVE_CODES {
            wipe(&mut shared_secret);
            return Err(NativePairError::Busy);
        }
        let code = match generate_pin() {
            Ok(code) => code,
            Err(_) => {
                wipe(&mut shared_secret);
                return Err(NativePairError::Internal);
            }
        };
        let peer = self.peers.entry(ip).or_default();
        peer.pair = Some(ActiveNativePair {
            client_nonce,
            shared_secret,
            transcript,
            code: code.clone(),
            device_kind,
            device_name,
            created: now,
            tries: 0,
        });
        wipe(&mut shared_secret);
        peer.announced = Some(now);
        Ok(InitOutcome { host_pubkey, salt, code, announce: true })
    }

    /// Whether `client_proof` from `peer_ip` proves the code and secret of the exchange `client_nonce` started there.
    /// A right proof uses the code up.
    pub fn confirm(
        &mut self,
        peer_ip: IpAddr,
        client_nonce: [u8; 16],
        client_proof: &[u8; 32],
        now: Instant,
    ) -> Result<ConfirmedPair, NativePairError> {
        let ip = peer_ip.to_canonical();
        self.tidy(now);
        self.check_lock(ip, now)?;
        let others_waiting = self.peers.iter().any(|(&other, p)| other != ip && p.pair.is_some());
        let Some(peer) = self.peers.get_mut(&ip).filter(|p| p.pair.is_some()) else {
            // A guess at someone else's code: it could never pair, so it only counts against this address.
            if others_waiting {
                self.peers.entry(ip).or_default().failures.push_back(now);
                self.check_lock(ip, now)?;
            }
            return Err(NativePairError::NoCode);
        };
        let Some(active) = peer.pair.as_mut() else { return Err(NativePairError::NoCode) };
        if active.client_nonce != client_nonce {
            // An earlier exchange of this address (refreshed since): nothing to check the proof against.
            return Err(NativePairError::NoCode);
        }
        let keys = derive_pair_keys(&active.shared_secret, &active.code, &active.transcript)
            .map_err(|_| NativePairError::Internal)?;
        if keys.verify_client_proof(&active.transcript, client_proof) {
            let transcript = active.transcript;
            let device_kind = active.device_kind;
            let device_name = std::mem::take(&mut active.device_name);
            peer.pair = None;
            return Ok(ConfirmedPair { device_name, device_kind, keys, transcript });
        }
        active.tries = active.tries.saturating_add(1);
        let tries_left = TRIES_PER_CODE.saturating_sub(active.tries);
        if tries_left == 0 {
            peer.pair = None;
        }
        peer.failures.push_back(now);
        self.failures.push_back(now);
        self.check_lock(ip, now)?;
        Err(NativePairError::WrongCode { tries_left })
    }

    /// The codes waiting now, by address.
    pub fn pending(&self, now: Instant) -> Vec<PendingNativePairing> {
        let mut pending: Vec<_> = self
            .peers
            .iter()
            .filter_map(|(ip, peer)| {
                let active = peer.pair.as_ref()?;
                let left = CODE_LIFETIME.checked_sub(now.saturating_duration_since(active.created))?;
                (!left.is_zero()).then(|| PendingNativePairing {
                    peer_ip: ip.to_string(),
                    code: active.code.clone(),
                    expires_in_secs: left.as_secs().max(1),
                    device_name: active.device_name.clone(),
                    device_kind: active.device_kind,
                })
            })
            .collect();
        pending.sort_by(|a, b| a.peer_ip.cmp(&b.peer_ip));
        pending
    }

    /// Ends the code waiting for `ip`, if one is; true when there was one. Failures stay counted.
    pub fn cancel(&mut self, ip: IpAddr) -> bool {
        self.peers.get_mut(&ip.to_canonical()).and_then(|peer| peer.pair.take()).is_some()
    }

    /// Forgets expired codes, failures older than the window and addresses with nothing left to remember.
    fn tidy(&mut self, now: Instant) {
        let old = |t: &Instant| now.saturating_duration_since(*t) >= FAILURE_WINDOW;
        while self.failures.front().is_some_and(old) {
            self.failures.pop_front();
        }
        self.peers.retain(|_, peer| {
            if peer.pair.as_ref().is_some_and(|c| now.saturating_duration_since(c.created) >= CODE_LIFETIME) {
                peer.pair = None;
            }
            while peer.failures.front().is_some_and(old) {
                peer.failures.pop_front();
            }
            peer.pair.is_some()
                || !peer.failures.is_empty()
                || peer.announced.is_some_and(|t| now.saturating_duration_since(t) < ANNOUNCE_EVERY)
        });
    }

    fn check_lock(&mut self, ip: IpAddr, now: Instant) -> Result<(), NativePairError> {
        let locked_for = |failures: &VecDeque<Instant>, limit: usize| {
            let nth = failures.len().checked_sub(limit).and_then(|i| failures.get(i))?;
            Some(FAILURE_WINDOW.saturating_sub(now.saturating_duration_since(*nth)))
        };
        if let Some(wait) = locked_for(&self.failures, FAILURES_IN_ALL) {
            self.peers.values_mut().for_each(|p| p.pair = None);
            return Err(NativePairError::Locked(wait));
        }
        if let Some(peer) = self.peers.get_mut(&ip)
            && let Some(wait) = locked_for(&peer.failures, FAILURES_PER_PEER)
        {
            peer.pair = None;
            return Err(NativePairError::Locked(wait));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
struct Bucket {
    tokens: f64,
    at: Instant,
}

impl Bucket {
    fn full(capacity: f64, now: Instant) -> Self {
        Self { tokens: capacity, at: now }
    }

    fn refill(&mut self, rate: f64, now: Instant) {
        let elapsed = now.saturating_duration_since(self.at).as_secs_f64();
        self.tokens = (self.tokens + elapsed * rate).min(rate);
        self.at = now;
    }
}

/// Token buckets for replies to unauthenticated packets: `REPLIES_PER_PEER` a second per address and
/// `REPLIES_IN_ALL` a second in all, remembering at most `TRACKED_PEERS` addresses.
#[derive(Debug)]
pub struct DiscoveryRateLimiter {
    peers: HashMap<IpAddr, Bucket>,
    global: Bucket,
}

impl DiscoveryRateLimiter {
    pub fn new(now: Instant) -> Self {
        Self { peers: HashMap::new(), global: Bucket::full(REPLIES_IN_ALL, now) }
    }

    /// Whether a reply to `ip` may go out now; takes a token from both buckets when it may.
    pub fn allow(&mut self, ip: IpAddr, now: Instant) -> bool {
        let ip = ip.to_canonical();
        if !self.peers.contains_key(&ip) && self.peers.len() >= TRACKED_PEERS {
            // A bucket untouched for a second has refilled, which is the same as a forgotten one.
            self.peers.retain(|_, b| now.saturating_duration_since(b.at) < Duration::from_secs(1));
            if self.peers.len() >= TRACKED_PEERS {
                return false;
            }
        }
        self.global.refill(REPLIES_IN_ALL, now);
        let peer = self.peers.entry(ip).or_insert_with(|| Bucket::full(REPLIES_PER_PEER, now));
        peer.refill(REPLIES_PER_PEER, now);
        if peer.tokens < 1.0 || self.global.tokens < 1.0 {
            return false;
        }
        peer.tokens -= 1.0;
        self.global.tokens -= 1.0;
        true
    }
}

/// What the PC should show the user about a pairing.
#[derive(Clone, PartialEq, Eq)]
pub enum Notice {
    /// A device asks to pair: show its code.
    Code { code: String, device_name: String, ip: IpAddr },
    /// A device was paired.
    Paired { device_name: String, ip: IpAddr },
}

impl std::fmt::Debug for Notice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Code { device_name, ip, .. } => {
                f.debug_struct("Code").field("code", &"<redacted>").field("device_name", device_name).field("ip", ip).finish()
            }
            Self::Paired { device_name, ip } => {
                f.debug_struct("Paired").field("device_name", device_name).field("ip", ip).finish()
            }
        }
    }
}

/// `text` safe to put in a notification body, which some daemons read as markup.
fn escape_markup(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

impl Notice {
    /// The notification's summary and body.
    pub fn text(&self) -> (&'static str, String) {
        match self {
            Self::Code { code, device_name, ip } => {
                ("DeckStream pairing code", format!("Enter {code} on {} ({ip}) to pair", escape_markup(device_name)))
            }
            Self::Paired { device_name, ip } => ("DeckStream pairing", format!("Paired {} at {ip}", escape_markup(device_name))),
        }
    }
}

/// What the host is, as discovery and pairing report it.
#[derive(Debug, Clone, Copy)]
pub struct LanHost<'a> {
    /// Answer discovery requests (host.conf `discoverable`, read for every request so a change applies at once).
    pub discoverable: bool,
    pub identity: &'a HostIdentity,
    pub host_name: &'a str,
    pub udp_port: u16,
    pub web_port: u16,
    pub web_enabled: bool,
    pub streaming: bool,
    pub endpoints: &'a [SocketAddr],
}

/// The reply to send, and what to show on the PC.
#[derive(Debug, Default)]
pub struct LanAnswer {
    pub reply: Option<Vec<u8>>,
    pub notice: Option<Notice>,
}

struct SentResult {
    ip: IpAddr,
    client_nonce: [u8; 16],
    client_proof: [u8; 32],
    packet: Vec<u8>,
    at: Instant,
}

/// Discovery and native pairing as the main loop runs them.
pub struct LanPairing {
    pub native: NativePairing,
    limiter: DiscoveryRateLimiter,
    results: VecDeque<SentResult>,
}

impl std::fmt::Debug for LanPairing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LanPairing").field("native", &self.native).field("results", &self.results.len()).finish()
    }
}

/// `name` cut to what a packet or bundle carries.
fn short_host_name(name: &str) -> &str {
    &name[..name.floor_char_boundary(MAX_DISCOVER_HOST_NAME)]
}

impl LanPairing {
    pub fn new(now: Instant) -> Self {
        Self { native: NativePairing::default(), limiter: DiscoveryRateLimiter::new(now), results: VecDeque::new() }
    }

    /// Answers a discovery or pairing packet from `peer`; other types get nothing. A new device is added to `devices`.
    pub fn handle(
        &mut self,
        ptype: PacketType,
        body: &[u8],
        peer: SocketAddr,
        host: &LanHost<'_>,
        devices: &mut DeviceStore,
        now: Instant,
    ) -> LanAnswer {
        match ptype {
            PacketType::DiscoverReq => LanAnswer { reply: self.discover(body, peer, host, now), notice: None },
            PacketType::PairInit => self.pair_init(body, peer, host, now),
            PacketType::PairConfirm => self.pair_confirm(body, peer, host, devices, now),
            _ => LanAnswer::default(),
        }
    }

    fn discover(&mut self, body: &[u8], peer: SocketAddr, host: &LanHost<'_>, now: Instant) -> Option<Vec<u8>> {
        let nonce = match decode_discover_req(body) {
            Ok(nonce) => nonce,
            Err(e) => {
                log::debug!("Malformed discovery request from {peer}: {e}");
                return None;
            }
        };
        if !host.discoverable || !crate::web::is_local_peer(peer.ip()) || !self.limiter.allow(peer.ip(), now) {
            return None;
        }
        let mut flags = DISCOVER_FLAG_PAIRING_AVAILABLE;
        if host.web_enabled {
            flags |= DISCOVER_FLAG_WEB_ENABLED;
        }
        if host.streaming {
            flags |= DISCOVER_FLAG_STREAMING;
        }
        Some(encode_discover_reply(&DiscoverReply {
            nonce,
            host_id: host.identity.host_id_bytes(),
            udp_port: host.udp_port,
            web_port: host.web_port,
            flags,
            host_name: short_host_name(host.host_name).to_string(),
            endpoints: host.endpoints.iter().take(MAX_DISCOVER_ENDPOINTS).copied().collect(),
        }))
    }

    fn challenge(
        host: &LanHost<'_>,
        client_nonce: [u8; 16],
        status: PairChallengeStatus,
        retry_after_secs: u32,
        keys: Option<([u8; 32], [u8; 16])>,
        message: &str,
    ) -> Vec<u8> {
        let (host_pubkey, salt) = keys.unwrap_or(([0; 32], [0; 16]));
        encode_pair_challenge(&PairChallenge {
            client_nonce,
            status,
            retry_after_secs,
            host_id: host.identity.host_id_bytes(),
            host_pubkey,
            salt,
            host_name: short_host_name(host.host_name).to_string(),
            message: message.to_string(),
        })
    }

    fn pair_init(&mut self, body: &[u8], peer: SocketAddr, host: &LanHost<'_>, now: Instant) -> LanAnswer {
        let init = match decode_pair_init(body) {
            Ok(init) => init,
            Err(e) => {
                log::debug!("Malformed pairing request from {peer}: {e}");
                return LanAnswer::default();
            }
        };
        // Every reply here goes to an unauthenticated (possibly forged) address: limited like discovery.
        if !self.limiter.allow(peer.ip(), now) {
            log::debug!("Pairing request from {peer} dropped (rate limit)");
            return LanAnswer::default();
        }
        if !crate::web::is_local_peer(peer.ip()) {
            log::debug!("Refused a pairing request from {peer}: not on the local network");
            let reply = Self::challenge(
                host,
                init.client_nonce,
                PairChallengeStatus::Disabled,
                0,
                None,
                "Pairing is only open to devices on the local network.",
            );
            return LanAnswer { reply: Some(reply), notice: None };
        }
        let result = self.native.init(peer.ip(), &init, host.identity.host_id_bytes(), now);
        match result {
            Ok(outcome) => {
                let notice = outcome.announce.then(|| {
                    log::info!("Native pairing: {peer} ({}) asks to pair; the code is shown on the PC", init.device_name.trim());
                    Notice::Code {
                        code: outcome.code.clone(),
                        device_name: init.device_name.trim().to_string(),
                        ip: peer.ip().to_canonical(),
                    }
                });
                let reply = Self::challenge(
                    host,
                    init.client_nonce,
                    PairChallengeStatus::Ok,
                    0,
                    Some((outcome.host_pubkey, outcome.salt)),
                    "Enter the code shown on the PC.",
                );
                LanAnswer { reply: Some(reply), notice }
            }
            Err(e) => {
                let status = match &e {
                    NativePairError::Locked(_) => PairChallengeStatus::Locked,
                    NativePairError::TooSoon(_) => PairChallengeStatus::TooSoon,
                    NativePairError::Busy => PairChallengeStatus::Busy,
                    NativePairError::BadRequest(_) => PairChallengeStatus::BadRequest,
                    // Not reachable from `init`; the closest a client can act on.
                    NativePairError::NoCode | NativePairError::WrongCode { .. } | NativePairError::Internal => {
                        PairChallengeStatus::Busy
                    }
                };
                log::warn!("Native pairing: refused a request from {peer}: {e}");
                let reply = Self::challenge(host, init.client_nonce, status, e.retry_after_secs(), None, &e.to_string());
                LanAnswer { reply: Some(reply), notice: None }
            }
        }
    }

    fn result(client_nonce: [u8; 16], status: PairResultStatus, tries_left: u8, retry: u32, message: &str) -> Option<Vec<u8>> {
        let res = PairResult {
            client_nonce,
            status,
            tries_left,
            retry_after_secs: retry,
            message: message.to_string(),
            encrypted_bundle: Vec::new(),
        };
        match encode_pair_result(&res) {
            Ok(pkt) => Some(pkt),
            Err(e) => {
                log::error!("Native pairing: could not encode a result: {e:#}");
                None
            }
        }
    }

    fn pair_confirm(
        &mut self,
        body: &[u8],
        peer: SocketAddr,
        host: &LanHost<'_>,
        devices: &mut DeviceStore,
        now: Instant,
    ) -> LanAnswer {
        let confirm = match decode_pair_confirm(body) {
            Ok(confirm) => confirm,
            Err(e) => {
                log::debug!("Malformed pairing confirmation from {peer}: {e}");
                return LanAnswer::default();
            }
        };
        let ip = peer.ip().to_canonical();
        if !crate::web::is_local_peer(ip) {
            if !self.limiter.allow(ip, now) {
                return LanAnswer::default();
            }
            log::debug!("Refused a pairing confirmation from {peer}: not on the local network");
            let reply = Self::result(
                confirm.client_nonce,
                PairResultStatus::Error,
                0,
                0,
                "Pairing is only open to devices on the local network.",
            );
            return LanAnswer { reply, notice: None };
        }
        self.results.retain(|r| now.saturating_duration_since(r.at) < RESULT_KEPT);
        if let Some(sent) = self.results.iter().find(|r| {
            r.ip == ip && r.client_nonce == confirm.client_nonce && ct_eq(&r.client_proof, &confirm.client_proof)
        }) {
            return LanAnswer { reply: Some(sent.packet.clone()), notice: None };
        }
        let confirmed = match self.native.confirm(ip, confirm.client_nonce, &confirm.client_proof, now) {
            Ok(confirmed) => confirmed,
            Err(e) => {
                log::warn!("Native pairing: {peer} failed to pair: {e}");
                let (status, tries_left) = match &e {
                    NativePairError::WrongCode { tries_left } => (PairResultStatus::WrongCode, *tries_left),
                    NativePairError::NoCode => (PairResultStatus::NoCode, 0),
                    NativePairError::Locked(_) => (PairResultStatus::Locked, 0),
                    _ => (PairResultStatus::Error, 0),
                };
                let reply = Self::result(confirm.client_nonce, status, tries_left, e.retry_after_secs(), &e.to_string());
                return LanAnswer { reply, notice: None };
            }
        };
        let Some(packet) = Self::seal_new_device(&confirmed, confirm.client_nonce, peer, host, devices) else {
            let reply =
                Self::result(confirm.client_nonce, PairResultStatus::Error, 0, 0, "The PC could not store the pairing.");
            return LanAnswer { reply, notice: None };
        };
        if self.results.len() >= RESULTS_KEPT {
            self.results.pop_front();
        }
        self.results.push_back(SentResult {
            ip,
            client_nonce: confirm.client_nonce,
            client_proof: confirm.client_proof,
            packet: packet.clone(),
            at: now,
        });
        LanAnswer { reply: Some(packet), notice: Some(Notice::Paired { device_name: confirmed.device_name, ip }) }
    }

    /// Adds the device and seals its bundle into a `PairResult`; the device is removed again when sealing fails, so a
    /// pairing is stored only with a result to send.
    fn seal_new_device(
        confirmed: &ConfirmedPair,
        client_nonce: [u8; 16],
        peer: SocketAddr,
        host: &LanHost<'_>,
        devices: &mut DeviceStore,
    ) -> Option<Vec<u8>> {
        let (info, device_key) = match devices.add_device(&confirmed.device_name, confirmed.device_kind, Some(&peer.to_string())) {
            Ok(added) => added,
            Err(e) => {
                log::error!("Native pairing: could not store the device from {peer}: {e:#}");
                return None;
            }
        };
        let bundle = PairBundle {
            device_id: info.id.clone(),
            device_key,
            host_id: host.identity.host_id.clone(),
            host_name: short_host_name(host.host_name).to_string(),
            endpoints: host.endpoints.iter().take(MAX_DISCOVER_ENDPOINTS).copied().collect(),
        };
        let packet = encrypt_pair_bundle(&confirmed.keys, &confirmed.transcript, &bundle).and_then(|sealed| {
            encode_pair_result(&PairResult {
                client_nonce,
                status: PairResultStatus::Paired,
                tries_left: 0,
                retry_after_secs: 0,
                message: "Paired.".into(),
                encrypted_bundle: sealed,
            })
        });
        match packet {
            Ok(packet) => {
                log::info!("Native pairing: paired {peer} as {} (device {})", info.name, info.id);
                Some(packet)
            }
            Err(e) => {
                log::error!("Native pairing: could not seal the new key for {peer}: {e:#}");
                if let Err(undo) = devices.remove_device(&info.id) {
                    log::error!("Native pairing: could not take back device {}: {undo:#}", info.id);
                }
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deckstream_proto::pairing::{PairKeypair, decrypt_pair_bundle};

    fn ip(last: u8) -> IpAddr {
        IpAddr::from([192, 168, 5, last])
    }

    const HOST_ID: [u8; 16] = [0xab; 16];

    /// A client's side of one exchange.
    struct Client {
        nonce: [u8; 16],
        keypair: Option<PairKeypair>,
        pubkey: [u8; 32],
    }

    impl Client {
        fn new(n: u8) -> Self {
            let keypair = PairKeypair::generate().unwrap();
            Self { nonce: [n; 16], pubkey: keypair.public_bytes(), keypair: Some(keypair) }
        }

        fn request(&self, name: &str) -> PairInit {
            PairInit {
                client_nonce: self.nonce,
                client_pubkey: self.pubkey,
                device_kind: PairDeviceKind::SteamDeck,
                device_name: name.into(),
            }
        }

        fn init(&self, p: &mut NativePairing, at: IpAddr, now: Instant) -> Result<InitOutcome, NativePairError> {
            p.init(at, &self.request("Steam Deck"), HOST_ID, now)
        }

        /// The proof for `code`, and the keys and transcript to open the bundle with.
        fn prove(&mut self, outcome: &InitOutcome, code: &str) -> ([u8; 32], PairKeys, [u8; 32]) {
            let transcript = PairTranscriptParams {
                client_nonce: self.nonce,
                host_id: HOST_ID,
                client_pubkey: self.pubkey,
                host_pubkey: outcome.host_pubkey,
                salt: outcome.salt,
            }
            .transcript_hash();
            let secret = self.keypair.take().unwrap().agree(&outcome.host_pubkey).unwrap();
            let keys = derive_pair_keys(&secret, code, &transcript).unwrap();
            (keys.client_proof(&transcript), keys, transcript)
        }
    }

    fn wrong(code: &str) -> &'static str {
        if code == "000000" { "000001" } else { "000000" }
    }

    #[test]
    fn the_right_code_pairs_once() {
        let mut p = NativePairing::default();
        let now = Instant::now();
        let mut c = Client::new(1);
        let outcome = c.init(&mut p, ip(1), now).unwrap();
        assert!(outcome.announce && deckstream_proto::pairing::is_valid_pin(&outcome.code));
        let code = outcome.code.clone();
        let (proof, _, transcript) = c.prove(&outcome, &code);
        let confirmed = p.confirm(ip(1), c.nonce, &proof, now).unwrap();
        assert_eq!((confirmed.device_name.as_str(), confirmed.device_kind), ("Steam Deck", DeviceKind::SteamDeck));
        assert_eq!(confirmed.transcript, transcript);
        assert_eq!(p.confirm(ip(1), c.nonce, &proof, now).unwrap_err(), NativePairError::NoCode, "used up");
    }

    #[test]
    fn wrong_codes_count_down_then_lock_that_address() {
        let mut p = NativePairing::default();
        let now = Instant::now();
        let mut c = Client::new(1);
        let outcome = c.init(&mut p, ip(1), now).unwrap();
        let code = outcome.code.clone();
        let (bad, _, _) = c.prove(&outcome, wrong(&code));
        for left in (1..TRIES_PER_CODE).rev() {
            assert_eq!(p.confirm(ip(1), c.nonce, &bad, now).unwrap_err(), NativePairError::WrongCode { tries_left: left });
        }
        assert!(matches!(p.confirm(ip(1), c.nonce, &bad, now), Err(NativePairError::Locked(_))), "five wrong tries lock");
        assert!(matches!(Client::new(2).init(&mut p, ip(1), now + ANNOUNCE_EVERY), Err(NativePairError::Locked(_))));
        // Everyone else can still pair; the lock lifts after an hour.
        let mut other = Client::new(3);
        let o = other.init(&mut p, ip(2), now).unwrap();
        let code2 = o.code.clone();
        let (proof, _, _) = other.prove(&o, &code2);
        assert!(p.confirm(ip(2), other.nonce, &proof, now).is_ok());
        let later = now + FAILURE_WINDOW;
        let mut again = Client::new(4);
        let o = again.init(&mut p, ip(1), later).unwrap();
        let code3 = o.code.clone();
        let (proof, _, _) = again.prove(&o, &code3);
        assert!(p.confirm(ip(1), again.nonce, &proof, later).is_ok());
    }

    #[test]
    fn many_addresses_together_lock_pairing_for_everyone() {
        let mut p = NativePairing::default();
        let now = Instant::now();
        let mut failures = 0;
        let mut last = Ok(());
        'peers: for peer in 10..=100u8 {
            let t = now + Duration::from_secs(u64::from(peer));
            for n in 0..FAILURES_PER_PEER as u8 {
                let mut c = Client::new(n);
                let Ok(o) = c.init(&mut p, ip(peer), t) else { break };
                let code = o.code.clone();
                let (bad, _, _) = c.prove(&o, wrong(&code));
                last = p.confirm(ip(peer), c.nonce, &bad, t).map(|_| ());
                failures += 1;
                if failures == FAILURES_IN_ALL {
                    break 'peers;
                }
            }
        }
        assert!(matches!(last, Err(NativePairError::Locked(_))), "{last:?}");
        let t = now + Duration::from_secs(200);
        assert!(matches!(Client::new(9).init(&mut p, ip(1), t), Err(NativePairError::Locked(_))), "the backstop");
        assert!(Client::new(9).init(&mut p, ip(1), now + FAILURE_WINDOW + Duration::from_secs(200)).is_ok(), "an hour");
    }

    #[test]
    fn another_address_can_neither_use_nor_burn_the_code() {
        let mut p = NativePairing::default();
        let now = Instant::now();
        let mut owner = Client::new(1);
        let outcome = owner.init(&mut p, ip(1), now).unwrap();
        let code = outcome.code.clone();
        let (right, _, _) = owner.prove(&outcome, &code);
        // The owner's exact confirmation, replayed from elsewhere.
        assert_eq!(p.confirm(ip(2), owner.nonce, &right, now).unwrap_err(), NativePairError::NoCode);
        for _ in 0..FAILURES_PER_PEER - 2 {
            assert_eq!(p.confirm(ip(2), owner.nonce, &[0; 32], now).unwrap_err(), NativePairError::NoCode);
        }
        assert!(matches!(p.confirm(ip(2), owner.nonce, &right, now), Err(NativePairError::Locked(_))), "counts there");
        assert!(p.confirm(ip(1), owner.nonce, &right, now).is_ok(), "the owner's code and tries were left alone");
    }

    #[test]
    fn the_same_address_as_ipv4_mapped_ipv6_is_the_same_peer() {
        let mut p = NativePairing::default();
        let now = Instant::now();
        let mapped: IpAddr = "::ffff:192.168.5.1".parse().unwrap();
        let mut c = Client::new(1);
        let outcome = c.init(&mut p, mapped, now).unwrap();
        let code = outcome.code.clone();
        let (proof, _, _) = c.prove(&outcome, &code);
        assert_eq!(p.pending(now)[0].peer_ip, "192.168.5.1");
        assert!(p.confirm(ip(1), c.nonce, &proof, now).is_ok());
    }

    #[test]
    fn codes_expire() {
        let mut p = NativePairing::default();
        let now = Instant::now();
        let mut c = Client::new(1);
        let outcome = c.init(&mut p, ip(1), now).unwrap();
        let code = outcome.code.clone();
        let (proof, _, _) = c.prove(&outcome, &code);
        assert_eq!(p.confirm(ip(1), c.nonce, &proof, now + CODE_LIFETIME).unwrap_err(), NativePairError::NoCode);
        assert!(p.pending(now + CODE_LIFETIME).is_empty());
        assert!(Client::new(2).init(&mut p, ip(1), now + CODE_LIFETIME).unwrap().announce, "a new code");
    }

    #[test]
    fn asking_again_keeps_the_code_announces_every_thirty_seconds_and_refreshes_the_exchange() {
        let mut p = NativePairing::default();
        let now = Instant::now();
        let first = Client::new(1).init(&mut p, ip(1), now).unwrap();
        let mut second = Client::new(2);
        let quiet = second.init(&mut p, ip(1), now + Duration::from_secs(1)).unwrap();
        assert_eq!(quiet.code, first.code, "the same code");
        assert!(!quiet.announce);
        assert_ne!((quiet.host_pubkey, quiet.salt), (first.host_pubkey, first.salt), "a fresh exchange");
        assert!(Client::new(3).init(&mut p, ip(1), now + ANNOUNCE_EVERY).unwrap().announce);
        assert!(!Client::new(4).init(&mut p, ip(1), now + ANNOUNCE_EVERY + Duration::from_secs(29)).unwrap().announce);
        // Only the latest exchange can be confirmed: the second client's nonce is no longer the one waiting.
        let code = quiet.code.clone();
        let (proof, _, _) = second.prove(&quiet, &code);
        assert_eq!(p.confirm(ip(1), second.nonce, &proof, now).unwrap_err(), NativePairError::NoCode);

        // After a pairing, a new code waits for the cooldown.
        let mut q = NativePairing::default();
        let mut c = Client::new(5);
        let o = c.init(&mut q, ip(1), now).unwrap();
        let code = o.code.clone();
        let (proof, _, _) = c.prove(&o, &code);
        q.confirm(ip(1), c.nonce, &proof, now).unwrap();
        assert_eq!(
            Client::new(6).init(&mut q, ip(1), now + Duration::from_secs(10)).unwrap_err(),
            NativePairError::TooSoon(Duration::from_secs(20))
        );
    }

    #[test]
    fn only_three_codes_wait_at_once() {
        let mut p = NativePairing::default();
        let now = Instant::now();
        for peer in 0..LIVE_CODES as u8 {
            assert!(Client::new(peer).init(&mut p, ip(peer), now).unwrap().announce);
        }
        assert_eq!(Client::new(9).init(&mut p, ip(200), now).unwrap_err(), NativePairError::Busy);
        assert!(Client::new(9).init(&mut p, ip(200), now + CODE_LIFETIME).is_ok(), "until the others expire");
    }

    #[test]
    fn bad_names_and_keys_are_refused_without_cost() {
        let mut p = NativePairing::default();
        let now = Instant::now();
        let c = Client::new(1);
        for name in ["", "   ", "a\nb", &"x".repeat(49)] {
            let e = p.init(ip(1), &c.request(name), HOST_ID, now).unwrap_err();
            assert!(matches!(e, NativePairError::BadRequest(_)), "{name:?}");
        }
        let zero_key = PairInit { client_pubkey: [0; 32], ..c.request("Deck") };
        for _ in 0..10 {
            let e = p.init(ip(1), &zero_key, HOST_ID, now).unwrap_err();
            assert_eq!(e, NativePairError::BadRequest("unusable public key"));
        }
        assert!(p.peers.is_empty() && p.failures.is_empty(), "nothing remembered");
        assert!(c.init(&mut p, ip(1), now).unwrap().announce, "and nothing held against the address");
    }

    #[test]
    fn pending_codes_are_listed_and_can_be_cancelled() {
        let mut p = NativePairing::default();
        let now = Instant::now();
        assert!(p.pending(now).is_empty());
        let mut c = Client::new(1);
        let outcome = c.init(&mut p, ip(1), now).unwrap();
        let later = now + Duration::from_secs(60);
        assert_eq!(
            p.pending(later),
            vec![PendingNativePairing {
                peer_ip: "192.168.5.1".into(),
                code: outcome.code.clone(),
                expires_in_secs: 240,
                device_name: "Steam Deck".into(),
                device_kind: DeviceKind::SteamDeck,
            }]
        );
        let mapped: IpAddr = "::ffff:192.168.5.1".parse().unwrap();
        assert!(!p.cancel(ip(2)));
        assert!(p.cancel(mapped));
        assert!(!p.cancel(ip(1)), "already gone");
        let code = outcome.code.clone();
        let (proof, _, _) = c.prove(&outcome, &code);
        assert_eq!(p.confirm(ip(1), c.nonce, &proof, now).unwrap_err(), NativePairError::NoCode);
    }

    #[test]
    fn debug_never_shows_codes_or_secrets() {
        let mut p = NativePairing::default();
        let now = Instant::now();
        let outcome = Client::new(1).init(&mut p, ip(1), now).unwrap();
        let secret = p.peers[&ip(1)].pair.as_ref().unwrap().shared_secret;
        let secret_text = format!("{secret:?}");
        for text in [
            format!("{p:?}"),
            format!("{outcome:?}"),
            format!("{:?}", p.pending(now)),
            format!("{:?}", Notice::Code { code: outcome.code.clone(), device_name: "Deck".into(), ip: ip(1) }),
            format!("{:?}", LanPairing { native: p, limiter: DiscoveryRateLimiter::new(now), results: VecDeque::new() }),
        ] {
            assert!(!text.contains(&format!("\"{}\"", outcome.code)), "{text}");
            assert!(!text.contains(&secret_text), "{text}");
            assert!(text.contains("<redacted>"), "{text}");
        }
    }

    #[test]
    fn notices_escape_markup_in_device_names() {
        let (summary, body) =
            Notice::Code { code: "123456".into(), device_name: "<b>Deck</b> & co".into(), ip: ip(9) }.text();
        assert_eq!(summary, "DeckStream pairing code");
        assert_eq!(body, "Enter 123456 on &lt;b&gt;Deck&lt;/b&gt; &amp; co (192.168.5.9) to pair");
        assert_eq!(Notice::Paired { device_name: "Deck".into(), ip: ip(9) }.text().1, "Paired Deck at 192.168.5.9");
    }

    #[test]
    fn discovery_replies_are_rate_limited_per_address_and_in_all() {
        let now = Instant::now();
        let mut l = DiscoveryRateLimiter::new(now);
        for _ in 0..4 {
            assert!(l.allow(ip(1), now));
        }
        assert!(!l.allow(ip(1), now), "four a second per address");
        let mapped: IpAddr = "::ffff:192.168.5.1".parse().unwrap();
        assert!(!l.allow(mapped, now), "in either form");
        assert!(l.allow(ip(1), now + Duration::from_millis(250)), "a token back after a quarter second");

        // Five addresses at four each use up the twenty of all addresses together.
        let mut l = DiscoveryRateLimiter::new(now);
        for n in 0..20u8 {
            assert!(l.allow(ip(10 + n / 4), now), "{n}");
        }
        assert!(!l.allow(ip(50), now), "twenty a second in all");
        assert!(l.allow(ip(50), now + Duration::from_millis(50)), "one back after a twentieth of a second");

        // At most 64 addresses are remembered; a full table refuses newcomers until some have refilled.
        let mut l = DiscoveryRateLimiter::new(now);
        for n in 0..TRACKED_PEERS {
            let t = now + Duration::from_millis(60 * n as u64);
            assert!(l.allow(IpAddr::from([10, 0, (n / 256) as u8, n as u8]), t), "{n}");
        }
        let t = now + Duration::from_millis(60 * TRACKED_PEERS as u64);
        assert!(l.allow(ip(1), t), "the oldest, refilled, are forgotten to make room");
        assert!(l.peers.len() <= TRACKED_PEERS);
        let mut crowded = DiscoveryRateLimiter::new(now);
        for n in 0..TRACKED_PEERS {
            crowded.peers.insert(IpAddr::from([10, 1, 0, n as u8]), Bucket::full(REPLIES_PER_PEER, now));
        }
        assert!(!crowded.allow(ip(1), now), "a table of live addresses is not grown");
        assert_eq!(crowded.peers.len(), TRACKED_PEERS);
    }

    fn host<'a>(identity: &'a HostIdentity, endpoints: &'a [SocketAddr], discoverable: bool) -> LanHost<'a> {
        LanHost {
            discoverable,
            identity,
            host_name: "Den PC",
            udp_port: 47998,
            web_port: 47990,
            web_enabled: true,
            streaming: false,
            endpoints,
        }
    }

    #[test]
    fn remote_addresses_can_neither_discover_nor_pair() {
        use deckstream_proto::packet::*;
        let identity = HostIdentity { host_id: "ab".repeat(16) };
        let endpoints = ["192.168.5.13:47998".parse().unwrap()];
        let h = host(&identity, &endpoints, true);
        let mut lan = LanPairing::new(Instant::now());
        let mut devices = DeviceStore::default();
        let now = Instant::now();
        let public: SocketAddr = "203.0.113.7:40000".parse().unwrap();
        let req = encode_discover_req(&[1; 16]);
        assert!(lan.handle(PacketType::DiscoverReq, &req[HEADER_LEN..], public, &h, &mut devices, now).reply.is_none());

        let c = Client::new(1);
        let init = encode_pair_init(&PairInit {
            client_nonce: c.nonce,
            client_pubkey: c.pubkey,
            device_kind: PairDeviceKind::SteamDeck,
            device_name: "Deck".into(),
        });
        let answer = lan.handle(PacketType::PairInit, &init[HEADER_LEN..], public, &h, &mut devices, now);
        let reply = answer.reply.unwrap();
        let ch = decode_pair_challenge(&reply[HEADER_LEN..]).unwrap();
        assert_eq!((ch.status, ch.host_pubkey, ch.salt), (PairChallengeStatus::Disabled, [0; 32], [0; 16]));
        assert!(answer.notice.is_none() && lan.native.pending(now).is_empty(), "no code for them");
        // Refusals are rate limited too.
        let mut refused = 1;
        for _ in 0..10 {
            if lan.handle(PacketType::PairInit, &init[HEADER_LEN..], public, &h, &mut devices, now).reply.is_some() {
                refused += 1;
            }
        }
        assert_eq!(refused, 4);
        let confirm = encode_pair_confirm(&PairConfirm { client_nonce: c.nonce, client_proof: [0; 32] });
        let other: SocketAddr = "198.51.100.9:1".parse().unwrap();
        let res = lan.handle(PacketType::PairConfirm, &confirm[HEADER_LEN..], other, &h, &mut devices, now).reply.unwrap();
        assert_eq!(decode_pair_result(&res[HEADER_LEN..]).unwrap().status, PairResultStatus::Error);
        assert!(devices.list_devices().is_empty());
        // Malformed packets get nothing at all.
        let local: SocketAddr = "192.168.5.20:1".parse().unwrap();
        for t in [PacketType::DiscoverReq, PacketType::PairInit, PacketType::PairConfirm] {
            assert!(lan.handle(t, &[1, 2, 3], local, &h, &mut devices, now).reply.is_none(), "{t:?}");
        }
    }

    #[test]
    fn discovery_follows_the_discoverable_setting_and_reports_the_host() {
        use deckstream_proto::packet::*;
        let identity = HostIdentity { host_id: "0123456789abcdef0123456789abcdef".into() };
        let endpoints: Vec<SocketAddr> = (0..8).map(|n| SocketAddr::from(([192, 168, 5, n], 47998))).collect();
        let mut lan = LanPairing::new(Instant::now());
        let mut devices = DeviceStore::default();
        let now = Instant::now();
        let peer: SocketAddr = "[::ffff:192.168.5.20]:40000".parse().unwrap();
        let req = encode_discover_req(&[9; 16]);
        let off = host(&identity, &endpoints, false);
        assert!(lan.handle(PacketType::DiscoverReq, &req[HEADER_LEN..], peer, &off, &mut devices, now).reply.is_none());
        let on = LanHost { streaming: true, host_name: &"é".repeat(40), ..host(&identity, &endpoints, true) };
        let reply = lan.handle(PacketType::DiscoverReq, &req[HEADER_LEN..], peer, &on, &mut devices, now).reply.unwrap();
        let reply = decode_discover_reply(&reply[HEADER_LEN..]).unwrap();
        assert_eq!(reply.nonce, [9; 16]);
        assert_eq!(reply.host_id, identity.host_id_bytes());
        assert_eq!((reply.udp_port, reply.web_port), (47998, 47990));
        assert_eq!(
            reply.flags,
            DISCOVER_FLAG_WEB_ENABLED | DISCOVER_FLAG_STREAMING | DISCOVER_FLAG_PAIRING_AVAILABLE
        );
        assert_eq!(reply.host_name, "é".repeat(32));
        assert_eq!(reply.endpoints, endpoints[..MAX_DISCOVER_ENDPOINTS]);
        // Other types are not this module's.
        assert!(lan.handle(PacketType::Ping, &[0; 8], peer, &on, &mut devices, now).reply.is_none());
    }

    #[test]
    fn a_lost_result_is_sent_again_and_only_for_the_same_proof() {
        use deckstream_proto::packet::*;
        let identity = HostIdentity { host_id: "ab".repeat(16) };
        let h = host(&identity, &[], true);
        let mut lan = LanPairing::new(Instant::now());
        let mut devices = DeviceStore::default();
        let now = Instant::now();
        let peer: SocketAddr = "192.168.5.20:40000".parse().unwrap();
        let mut c = Client::new(1);
        let init = encode_pair_init(&PairInit {
            client_nonce: c.nonce,
            client_pubkey: c.pubkey,
            device_kind: PairDeviceKind::Desktop,
            device_name: "Laptop".into(),
        });
        let answer = lan.handle(PacketType::PairInit, &init[HEADER_LEN..], peer, &h, &mut devices, now);
        let Some(Notice::Code { code, .. }) = answer.notice else { panic!("{:?}", answer.notice) };
        let ch = decode_pair_challenge(&answer.reply.unwrap()[HEADER_LEN..]).unwrap();
        let outcome = InitOutcome { host_pubkey: ch.host_pubkey, salt: ch.salt, code: code.clone(), announce: true };
        let (proof, keys, transcript) = c.prove(&outcome, &code);
        let confirm = encode_pair_confirm(&PairConfirm { client_nonce: c.nonce, client_proof: proof });
        let first = lan.handle(PacketType::PairConfirm, &confirm[HEADER_LEN..], peer, &h, &mut devices, now);
        assert!(matches!(first.notice, Some(Notice::Paired { .. })));
        let again = lan.handle(PacketType::PairConfirm, &confirm[HEADER_LEN..], peer, &h, &mut devices, now);
        assert_eq!(again.reply, first.reply, "the same result again");
        assert!(again.notice.is_none());
        assert_eq!(devices.list_devices().len(), 1, "paired once");
        let res = decode_pair_result(&first.reply.unwrap()[HEADER_LEN..]).unwrap();
        let bundle = decrypt_pair_bundle(&keys, &transcript, &res.encrypted_bundle).unwrap();
        assert_eq!((bundle.host_id.as_str(), bundle.endpoints.len()), (identity.host_id.as_str(), 0));
        let bent = encode_pair_confirm(&PairConfirm { client_nonce: c.nonce, client_proof: [7; 32] });
        let other = lan.handle(PacketType::PairConfirm, &bent[HEADER_LEN..], peer, &h, &mut devices, now).reply.unwrap();
        assert_eq!(decode_pair_result(&other[HEADER_LEN..]).unwrap().status, PairResultStatus::NoCode);
        let late = now + RESULT_KEPT;
        let gone = lan.handle(PacketType::PairConfirm, &confirm[HEADER_LEN..], peer, &h, &mut devices, late).reply.unwrap();
        assert_eq!(decode_pair_result(&gone[HEADER_LEN..]).unwrap().status, PairResultStatus::NoCode, "kept a minute");
    }
}
