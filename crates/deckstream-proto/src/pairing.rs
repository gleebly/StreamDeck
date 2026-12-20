//! Native pairing: a new device gets a key of its own from the host after an ephemeral X25519 exchange and a
//! six-digit code that the PC shows and the user types in on the device.
//!
//! 1. Client → host `PairInit`: a fresh `client_nonce` and an ephemeral X25519 public key.
//! 2. Host → client `PairChallenge`: an ephemeral X25519 public key of its own and a random `salt`; the PC shows the
//!    code.
//! 3. Both sides hash the transcript (`PairTranscriptParams`) and derive `PairKeys` from the X25519 secret, the code
//!    and that hash. Client → host `PairConfirm`: `client_proof`, which only the holder of both the secret and the
//!    code can compute.
//! 4. Host → client `PairResult`: the device's id and key (`PairBundle`), sealed with ChaCha20-Poly1305 under those
//!    keys with the transcript hash as associated data.
//!
//! Someone who only watches the network learns neither the key nor the code (the X25519 secret is in every
//! derivation). Someone who intercepts and replaces the public keys does not know the code, and gets one guess per
//! exchange, limited by the host. The code is never on the network.
//!
//! The primitives are audited ones: X25519 from `ring`, BLAKE3 for hashing and key derivation, ChaCha20-Poly1305 for
//! the bundle. Every secret here is wiped (best effort) when dropped and left out of `Debug`.

use crate::packet::{MAX_DISCOVER_ENDPOINTS, Reader, put_endpoints};
use anyhow::{Context, Result, bail};
use chacha20poly1305::{
    ChaCha20Poly1305, Key, Nonce,
    aead::{Aead, KeyInit, Payload},
};
use ring::agreement::{self, EphemeralPrivateKey, UnparsedPublicKey, X25519};
use ring::rand::{SecureRandom, SystemRandom};

/// Digits in a pairing code.
pub const PIN_LEN: usize = 6;
const TRANSCRIPT_DOMAIN: &[u8] = b"DECKSTREAM-PAIR-TRANSCRIPT-V1";
const KEY_CONTEXT: &str = "DECKSTREAM-PAIR-KEY-V1";
const BUNDLE_VERSION: u8 = 1;
/// Longest id, key and host id a bundle carries, in bytes.
const MAX_BUNDLE_FIELD: usize = 128;

/// Overwrites `bytes` with zeros. `black_box` keeps the compiler from dropping the writes as dead stores; without a
/// dedicated crate this is best effort, not a guarantee.
fn wipe(bytes: &mut [u8]) {
    bytes.iter_mut().for_each(|b| *b = 0);
    std::hint::black_box(bytes);
}

/// `N` bytes from the operating system's CSPRNG.
pub fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut out = [0u8; N];
    SystemRandom::new().fill(&mut out).map_err(|_| anyhow::anyhow!("the system random generator failed"))?;
    Ok(out)
}

/// A uniformly random six-digit code, `000000` to `999999`, from the operating system's CSPRNG.
pub fn generate_pin() -> Result<String> {
    // The largest multiple of a million below 2^32: draws at or above it are redrawn, so no code is likelier.
    const LIMIT: u32 = 4_294_000_000;
    loop {
        let draw = u32::from_le_bytes(random_bytes()?);
        if draw < LIMIT {
            return Ok(format!("{:06}", draw % 1_000_000));
        }
    }
}

/// Whether `pin` is exactly six ASCII digits.
pub fn is_valid_pin(pin: &str) -> bool {
    pin.len() == PIN_LEN && pin.bytes().all(|b| b.is_ascii_digit())
}

/// Constant-time equality of two byte strings of the same length.
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let diff = a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y));
    std::hint::black_box(diff) == 0
}

/// An ephemeral X25519 key pair, used for one exchange.
pub struct PairKeypair {
    private: EphemeralPrivateKey,
    public: [u8; 32],
}

impl std::fmt::Debug for PairKeypair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairKeypair").field("public", &self.public).field("private", &"<redacted>").finish()
    }
}

impl PairKeypair {
    pub fn generate() -> Result<Self> {
        let private = EphemeralPrivateKey::generate(&X25519, &SystemRandom::new())
            .map_err(|_| anyhow::anyhow!("could not make an X25519 key"))?;
        let public: [u8; 32] = private
            .compute_public_key()
            .map_err(|_| anyhow::anyhow!("could not compute the X25519 public key"))?
            .as_ref()
            .try_into()
            .context("X25519 public key is not 32 bytes")?;
        Ok(Self { private, public })
    }

    pub fn public_bytes(&self) -> [u8; 32] {
        self.public
    }

    /// The shared secret with `peer_pubkey`. Fails for a key of small order (the all-zero secret), so a peer cannot
    /// force a secret it knows in advance.
    pub fn agree(self, peer_pubkey: &[u8; 32]) -> Result<[u8; 32]> {
        let peer = UnparsedPublicKey::new(&X25519, peer_pubkey);
        agreement::agree_ephemeral(self.private, &peer, |secret| <[u8; 32]>::try_from(secret))
            .map_err(|_| anyhow::anyhow!("invalid X25519 public key"))?
            .map_err(|_| anyhow::anyhow!("X25519 secret is not 32 bytes"))
    }
}

/// Everything both sides saw before the code is used. Its hash binds the keys to this exchange, and is the bundle's
/// associated data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PairTranscriptParams {
    pub client_nonce: [u8; 16],
    pub host_id: [u8; 16],
    pub client_pubkey: [u8; 32],
    pub host_pubkey: [u8; 32],
    pub salt: [u8; 16],
}

impl PairTranscriptParams {
    pub fn transcript_hash(&self) -> [u8; 32] {
        let mut h = blake3::Hasher::new();
        h.update(TRANSCRIPT_DOMAIN);
        h.update(&self.client_nonce);
        h.update(&self.host_id);
        h.update(&self.client_pubkey);
        h.update(&self.host_pubkey);
        h.update(&self.salt);
        *h.finalize().as_bytes()
    }
}

/// The keys of one pairing exchange. Its `Debug` leaves them out; dropping it wipes them.
pub struct PairKeys {
    auth_key: [u8; 32],
    enc_key: [u8; 32],
    enc_nonce: [u8; 12],
}

impl std::fmt::Debug for PairKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PairKeys(<redacted>)")
    }
}

impl Drop for PairKeys {
    fn drop(&mut self) {
        wipe(&mut self.auth_key);
        wipe(&mut self.enc_key);
        wipe(&mut self.enc_nonce);
    }
}

/// The keys for an exchange with X25519 secret `shared_secret`, code `pin` (exactly six ASCII digits) and transcript
/// hash `transcript`.
pub fn derive_pair_keys(shared_secret: &[u8; 32], pin: &str, transcript: &[u8; 32]) -> Result<PairKeys> {
    if !is_valid_pin(pin) {
        bail!("a pairing code is exactly {PIN_LEN} digits");
    }
    let mut material = [0u8; 32 + PIN_LEN + 32];
    material[..32].copy_from_slice(shared_secret);
    material[32..32 + PIN_LEN].copy_from_slice(pin.as_bytes());
    material[32 + PIN_LEN..].copy_from_slice(transcript);
    let mut master = blake3::derive_key(KEY_CONTEXT, &material);
    wipe(&mut material);
    let auth_key = *blake3::keyed_hash(&master, b"AUTH").as_bytes();
    let enc_key = *blake3::keyed_hash(&master, b"ENC_KEY").as_bytes();
    let mut nonce_full = *blake3::keyed_hash(&master, b"ENC_NONCE").as_bytes();
    wipe(&mut master);
    let mut enc_nonce = [0u8; 12];
    enc_nonce.copy_from_slice(&nonce_full[..12]);
    wipe(&mut nonce_full);
    Ok(PairKeys { auth_key, enc_key, enc_nonce })
}

impl PairKeys {
    /// What the client sends in `PairConfirm` to show it holds these keys.
    pub fn client_proof(&self, transcript: &[u8; 32]) -> [u8; 32] {
        let mut h = blake3::Hasher::new_keyed(&self.auth_key);
        h.update(b"CLIENT_PROOF");
        h.update(transcript);
        *h.finalize().as_bytes()
    }

    /// Whether `proof` is `client_proof(transcript)`, compared in constant time.
    pub fn verify_client_proof(&self, transcript: &[u8; 32], proof: &[u8; 32]) -> bool {
        ct_eq(&self.client_proof(transcript), proof)
    }

    fn cipher(&self) -> ChaCha20Poly1305 {
        ChaCha20Poly1305::new(Key::from_slice(&self.enc_key))
    }
}

/// What a newly paired device gets: its id and key, and the host it belongs to. Its `Debug` leaves the key out.
#[derive(Clone, PartialEq, Eq)]
pub struct PairBundle {
    pub device_id: String,
    pub device_key: String,
    pub host_id: String,
    pub host_name: String,
    /// At most `MAX_DISCOVER_ENDPOINTS`.
    pub endpoints: Vec<std::net::SocketAddr>,
}

impl std::fmt::Debug for PairBundle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairBundle")
            .field("device_id", &self.device_id)
            .field("device_key", &"<redacted>")
            .field("host_id", &self.host_id)
            .field("host_name", &self.host_name)
            .field("endpoints", &self.endpoints)
            .finish()
    }
}

/// `version u8 | device_id | device_key | host_id | host_name | endpoints`, each string a length byte and UTF-8.
/// Nothing is cut: a field over its limit is an error.
fn encode_bundle(bundle: &PairBundle) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(256);
    out.push(BUNDLE_VERSION);
    for (value, max, what) in [
        (&bundle.device_id, MAX_BUNDLE_FIELD, "device id"),
        (&bundle.device_key, MAX_BUNDLE_FIELD, "device key"),
        (&bundle.host_id, MAX_BUNDLE_FIELD, "host id"),
        (&bundle.host_name, crate::packet::MAX_DISCOVER_HOST_NAME, "host name"),
    ] {
        if value.len() > max {
            bail!("pairing bundle {what} of {} bytes, at most {max}", value.len());
        }
        out.push(value.len() as u8);
        out.extend_from_slice(value.as_bytes());
    }
    if bundle.endpoints.len() > MAX_DISCOVER_ENDPOINTS {
        bail!("pairing bundle with {} endpoints, at most {MAX_DISCOVER_ENDPOINTS}", bundle.endpoints.len());
    }
    put_endpoints(&mut out, &bundle.endpoints);
    Ok(out)
}

fn decode_bundle(bytes: &[u8]) -> Result<PairBundle> {
    let mut r = Reader::new(bytes);
    let version = r.u8()?;
    if version != BUNDLE_VERSION {
        bail!("pairing bundle version {version}, expected {BUNDLE_VERSION}");
    }
    let bundle = PairBundle {
        device_id: r.short_str(MAX_BUNDLE_FIELD, "device id")?,
        device_key: r.short_str(MAX_BUNDLE_FIELD, "device key")?,
        host_id: r.short_str(MAX_BUNDLE_FIELD, "host id")?,
        host_name: r.short_str(crate::packet::MAX_DISCOVER_HOST_NAME, "host name")?,
        endpoints: r.endpoints()?,
    };
    r.finish()?;
    if bundle.device_id.is_empty() || bundle.device_key.is_empty() {
        bail!("pairing bundle without a device id or key");
    }
    Ok(bundle)
}

/// `bundle`, sealed under `keys` with `transcript` as associated data. Each exchange's keys seal exactly one bundle,
/// so their fixed nonce is never reused.
pub fn encrypt_pair_bundle(keys: &PairKeys, transcript: &[u8; 32], bundle: &PairBundle) -> Result<Vec<u8>> {
    let mut plain = encode_bundle(bundle)?;
    let sealed = keys
        .cipher()
        .encrypt(Nonce::from_slice(&keys.enc_nonce), Payload { msg: &plain, aad: transcript })
        .map_err(|_| anyhow::anyhow!("pairing bundle encryption failed"));
    wipe(&mut plain);
    let sealed = sealed?;
    if sealed.len() > crate::packet::MAX_PAIR_BUNDLE {
        bail!("sealed pairing bundle of {} bytes, at most {}", sealed.len(), crate::packet::MAX_PAIR_BUNDLE);
    }
    Ok(sealed)
}

/// The bundle sealed in `ciphertext`, if `keys` and `transcript` are the ones it was sealed with and no byte changed.
pub fn decrypt_pair_bundle(keys: &PairKeys, transcript: &[u8; 32], ciphertext: &[u8]) -> Result<PairBundle> {
    if ciphertext.len() > crate::packet::MAX_PAIR_BUNDLE {
        bail!("sealed pairing bundle of {} bytes, at most {}", ciphertext.len(), crate::packet::MAX_PAIR_BUNDLE);
    }
    let mut plain = keys
        .cipher()
        .decrypt(Nonce::from_slice(&keys.enc_nonce), Payload { msg: ciphertext, aad: transcript })
        .map_err(|_| anyhow::anyhow!("pairing bundle failed authentication (wrong code or tampered)"))?;
    let bundle = decode_bundle(&plain);
    wipe(&mut plain);
    bundle
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;

    struct Exchange {
        transcript: [u8; 32],
        client_secret: [u8; 32],
        host_secret: [u8; 32],
    }

    fn exchange() -> Exchange {
        let client = PairKeypair::generate().unwrap();
        let host = PairKeypair::generate().unwrap();
        let params = PairTranscriptParams {
            client_nonce: [1; 16],
            host_id: [2; 16],
            client_pubkey: client.public_bytes(),
            host_pubkey: host.public_bytes(),
            salt: [3; 16],
        };
        let (client_pub, host_pub) = (client.public_bytes(), host.public_bytes());
        Exchange {
            transcript: params.transcript_hash(),
            client_secret: client.agree(&host_pub).unwrap(),
            host_secret: host.agree(&client_pub).unwrap(),
        }
    }

    fn bundle() -> PairBundle {
        PairBundle {
            device_id: "0123456789abcdef".into(),
            device_key: "k".repeat(64),
            host_id: "f".repeat(32),
            host_name: "Den PC é".into(),
            endpoints: vec![
                "192.168.5.13:47998".parse::<SocketAddr>().unwrap(),
                "[2403:581b:8899::1]:47998".parse().unwrap(),
            ],
        }
    }

    #[test]
    fn both_sides_agree_and_the_bundle_round_trips() {
        let x = exchange();
        assert_eq!(x.client_secret, x.host_secret);
        let host_keys = derive_pair_keys(&x.host_secret, "042917", &x.transcript).unwrap();
        let client_keys = derive_pair_keys(&x.client_secret, "042917", &x.transcript).unwrap();
        let proof = client_keys.client_proof(&x.transcript);
        assert!(host_keys.verify_client_proof(&x.transcript, &proof));
        let sealed = encrypt_pair_bundle(&host_keys, &x.transcript, &bundle()).unwrap();
        assert!(!sealed.windows(64).any(|w| w == "k".repeat(64).as_bytes()), "the key is not in the clear");
        assert_eq!(decrypt_pair_bundle(&client_keys, &x.transcript, &sealed).unwrap(), bundle());
    }

    #[test]
    fn a_wrong_code_gives_other_keys() {
        let x = exchange();
        let host_keys = derive_pair_keys(&x.host_secret, "042917", &x.transcript).unwrap();
        let guess = derive_pair_keys(&x.client_secret, "042918", &x.transcript).unwrap();
        assert!(!host_keys.verify_client_proof(&x.transcript, &guess.client_proof(&x.transcript)));
        let sealed = encrypt_pair_bundle(&host_keys, &x.transcript, &bundle()).unwrap();
        assert!(decrypt_pair_bundle(&guess, &x.transcript, &sealed).is_err());
    }

    #[test]
    fn a_changed_transcript_or_ciphertext_is_refused() {
        let x = exchange();
        let keys = derive_pair_keys(&x.host_secret, "000000", &x.transcript).unwrap();
        let proof = keys.client_proof(&x.transcript);
        let mut other = x.transcript;
        other[0] ^= 1;
        assert!(!keys.verify_client_proof(&other, &proof), "the proof is bound to the transcript");
        let sealed = encrypt_pair_bundle(&keys, &x.transcript, &bundle()).unwrap();
        assert!(decrypt_pair_bundle(&keys, &other, &sealed).is_err(), "the transcript is the associated data");
        for i in 0..sealed.len() {
            let mut bent = sealed.clone();
            bent[i] ^= 0x01;
            assert!(decrypt_pair_bundle(&keys, &x.transcript, &bent).is_err(), "byte {i} changed and accepted");
        }
        assert!(decrypt_pair_bundle(&keys, &x.transcript, &sealed[..sealed.len() - 1]).is_err());
        assert!(decrypt_pair_bundle(&keys, &x.transcript, &[]).is_err());
        assert!(decrypt_pair_bundle(&keys, &x.transcript, &vec![0; crate::packet::MAX_PAIR_BUNDLE + 1]).is_err());
        // Every transcript field counts.
        let base = PairTranscriptParams {
            client_nonce: [1; 16],
            host_id: [2; 16],
            client_pubkey: [4; 32],
            host_pubkey: [5; 32],
            salt: [3; 16],
        };
        let h = base.transcript_hash();
        for changed in [
            PairTranscriptParams { client_nonce: [9; 16], ..base },
            PairTranscriptParams { host_id: [9; 16], ..base },
            PairTranscriptParams { client_pubkey: [9; 32], ..base },
            PairTranscriptParams { host_pubkey: [9; 32], ..base },
            PairTranscriptParams { salt: [9; 16], ..base },
        ] {
            assert_ne!(changed.transcript_hash(), h, "{changed:?}");
        }
    }

    #[test]
    fn only_six_digit_codes_derive_keys() {
        let x = exchange();
        for bad in ["", "12345", "1234567", "12345a", " 12345", "١٢٣٤٥٦", "12 456"] {
            assert!(derive_pair_keys(&x.host_secret, bad, &x.transcript).is_err(), "{bad:?}");
        }
        for _ in 0..200 {
            let pin = generate_pin().unwrap();
            assert!(is_valid_pin(&pin), "{pin}");
        }
    }

    #[test]
    fn low_order_and_zero_public_keys_are_refused() {
        // Points of small order on Curve25519 (any multiple of them is the all-zero secret).
        let hex = |s: &str| -> [u8; 32] {
            let v: Vec<u8> = (0..64).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect();
            v.try_into().unwrap()
        };
        for bad in [
            "0000000000000000000000000000000000000000000000000000000000000000",
            "0100000000000000000000000000000000000000000000000000000000000000",
            "e0eb7a7c3b41b8ae1656e3faf19fc46ada098deb9c32b1fd866205165f49b800",
            "5f9c95bca3508c24b1d0b1559c83ef5b04445cc4581c8e86d8224eddd09f1157",
            "ecffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
        ] {
            assert!(PairKeypair::generate().unwrap().agree(&hex(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn bundles_refuse_oversized_fields_and_bad_contents() {
        let x = exchange();
        let keys = derive_pair_keys(&x.host_secret, "123456", &x.transcript).unwrap();
        let too_many = PairBundle { endpoints: vec![bundle().endpoints[0]; MAX_DISCOVER_ENDPOINTS + 1], ..bundle() };
        assert!(encrypt_pair_bundle(&keys, &x.transcript, &too_many).is_err());
        let long_key = PairBundle { device_key: "k".repeat(MAX_BUNDLE_FIELD + 1), ..bundle() };
        assert!(encrypt_pair_bundle(&keys, &x.transcript, &long_key).is_err());
        let long_name = PairBundle { host_name: "n".repeat(65), ..bundle() };
        assert!(encrypt_pair_bundle(&keys, &x.transcript, &long_name).is_err());
        let no_key = PairBundle { device_key: String::new(), ..bundle() };
        let sealed = encrypt_pair_bundle(&keys, &x.transcript, &no_key).unwrap();
        assert!(decrypt_pair_bundle(&keys, &x.transcript, &sealed).is_err(), "a bundle without a key");
        // Well-formed plaintext with extra bytes, a wrong version, or cut short.
        let plain = encode_bundle(&bundle()).unwrap();
        assert_eq!(decode_bundle(&plain).unwrap(), bundle());
        assert!(decode_bundle(&[plain.as_slice(), &[0]].concat()).is_err());
        for len in 0..plain.len() {
            assert!(decode_bundle(&plain[..len]).is_err(), "cut to {len}");
        }
        let mut v2 = plain.clone();
        v2[0] = 2;
        assert!(decode_bundle(&v2).is_err());
    }

    #[test]
    fn debug_never_shows_secrets() {
        let b = bundle();
        let text = format!("{b:?}");
        assert!(!text.contains(&b.device_key) && text.contains("<redacted>"), "{text}");
        let x = exchange();
        let keys = derive_pair_keys(&x.host_secret, "123456", &x.transcript).unwrap();
        assert_eq!(format!("{keys:?}"), "PairKeys(<redacted>)");
        assert!(format!("{:?}", PairKeypair::generate().unwrap()).contains("<redacted>"));
    }
}
