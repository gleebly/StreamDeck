use anyhow::{Result, bail};
use chacha20poly1305::{
    ChaCha20Poly1305, Key, Nonce,
    aead::{Aead, KeyInit, Payload},
};

/// Derives a 32-byte key from a user pre-shared key (PSK) and domain separator.
pub fn derive_key(psk: &str, context: &str) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new_derive_key(context);
    hasher.update(psk.as_bytes());
    *hasher.finalize().as_bytes()
}

/// Computes a 16-byte domain-separated authentication tag for handshake and launcher packets.
pub fn handshake_tag(psk: &str, domain: &str, nonce: &[u8; 16], extra: &[u8]) -> [u8; 16] {
    let key = derive_key(psk, "streamdeck-handshake-v2");
    let mut hasher = blake3::Hasher::new_keyed(&key);
    hasher.update(&(domain.len() as u32).to_le_bytes());
    hasher.update(domain.as_bytes());
    hasher.update(nonce);
    hasher.update(extra);
    let out = hasher.finalize();
    let mut tag = [0u8; 16];
    tag.copy_from_slice(&out.as_bytes()[..16]);
    tag
}

pub fn verify_handshake_tag(
    psk: &str,
    domain: &str,
    nonce: &[u8; 16],
    extra: &[u8],
    expected: &[u8; 16],
) -> bool {
    let actual = handshake_tag(psk, domain, nonce, extra);
    // Constant-time comparison with optimizer barrier.
    let mut diff = 0u8;
    for (a, b) in actual.iter().zip(expected.iter()) {
        diff |= a ^ b;
    }
    std::hint::black_box(diff) == 0
}

/// Computes a 16-byte session-bound MAC for sensitive in-session UDP control packets
/// (`Disconnect`, `SetBitrateCap`, `KeyframeReq`). Bound to the session id and both nonces so
/// neither cross-session replays nor forged LAN/on-path packets can pass.
pub fn session_control_tag(
    psk: &str,
    domain: &str,
    session_id: u32,
    client_nonce: &[u8; 16],
    server_nonce: &[u8; 16],
    payload: &[u8],
) -> [u8; 16] {
    let key = derive_key(psk, "streamdeck-session-ctrl-v2");
    let mut hasher = blake3::Hasher::new_keyed(&key);
    hasher.update(&(domain.len() as u32).to_le_bytes());
    hasher.update(domain.as_bytes());
    hasher.update(&session_id.to_le_bytes());
    hasher.update(client_nonce);
    hasher.update(server_nonce);
    hasher.update(payload);
    let out = hasher.finalize();
    let mut tag = [0u8; 16];
    tag.copy_from_slice(&out.as_bytes()[..16]);
    tag
}

pub fn verify_session_control_tag(
    psk: &str,
    domain: &str,
    session_id: u32,
    client_nonce: &[u8; 16],
    server_nonce: &[u8; 16],
    payload: &[u8],
    expected: &[u8; 16],
) -> bool {
    let actual = session_control_tag(psk, domain, session_id, client_nonce, server_nonce, payload);
    let mut diff = 0u8;
    for (a, b) in actual.iter().zip(expected.iter()) {
        diff |= a ^ b;
    }
    std::hint::black_box(diff) == 0
}

/// AEAD cipher for encrypting & authenticating sensitive input/control packets.
pub struct InputCipher {
    session_id: u32,
    cipher: ChaCha20Poly1305,
}

impl InputCipher {
    pub fn new(psk: &str, session_id: u32) -> Self {
        Self::new_with_nonces(psk, session_id, None, None)
    }

    pub fn new_with_nonces(
        psk: &str,
        session_id: u32,
        client_nonce: Option<&[u8; 16]>,
        server_nonce: Option<&[u8; 16]>,
    ) -> Self {
        let mut hasher = blake3::Hasher::new_derive_key("streamdeck-input-aead-v2");
        hasher.update(&(psk.len() as u32).to_le_bytes());
        hasher.update(psk.as_bytes());
        hasher.update(&session_id.to_le_bytes());
        if let Some(cn) = client_nonce {
            hasher.update(cn);
        }
        if let Some(sn) = server_nonce {
            hasher.update(sn);
        }
        let key_bytes = *hasher.finalize().as_bytes();
        let key = Key::from_slice(&key_bytes);
        Self {
            session_id,
            cipher: ChaCha20Poly1305::new(key),
        }
    }

    pub fn seal(&self, seq: u32, session_id: u32, plaintext: &[u8]) -> Result<Vec<u8>> {
        if session_id != self.session_id {
            bail!("AEAD session_id mismatch");
        }
        let nonce_bytes = make_nonce(session_id, seq);
        let nonce = Nonce::from_slice(&nonce_bytes);
        self.cipher
            .encrypt(
                nonce,
                Payload {
                    msg: plaintext,
                    aad: &nonce_bytes,
                },
            )
            .map_err(|_| anyhow::anyhow!("AEAD encrypt failed"))
    }

    pub fn open(&self, seq: u32, session_id: u32, ciphertext: &[u8]) -> Result<Vec<u8>> {
        if session_id != self.session_id {
            bail!("AEAD session_id mismatch");
        }
        let nonce_bytes = make_nonce(session_id, seq);
        let nonce = Nonce::from_slice(&nonce_bytes);
        self.cipher
            .decrypt(
                nonce,
                Payload {
                    msg: ciphertext,
                    aad: &nonce_bytes,
                },
            )
            .map_err(|_| anyhow::anyhow!("AEAD decrypt/auth failed"))
    }
}

fn make_nonce(session_id: u32, seq: u32) -> [u8; 12] {
    let mut n = [0u8; 12];
    n[0..4].copy_from_slice(&session_id.to_le_bytes());
    n[4..8].copy_from_slice(&seq.to_le_bytes());
    n[8..12].copy_from_slice(b"SDIN");
    n
}

pub fn ensure_len(buf: &[u8], min_len: usize) -> Result<()> {
    if buf.len() < min_len {
        bail!("packet truncated: got {} bytes, need >= {}", buf.len(), min_len);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handshake_domains_cannot_cross_verify() {
        let nonce = [7u8; 16];
        let extra = 42u32.to_le_bytes();
        let cover_tag = handshake_tag("secret", "COVERART", &nonce, &extra);
        assert!(verify_handshake_tag(
            "secret", "COVERART", &nonce, &extra, &cover_tag
        ));
        assert!(!verify_handshake_tag(
            "secret", "LAUNCH", &nonce, &extra, &cover_tag
        ));
        assert!(!verify_handshake_tag(
            "secret", "WELCOME", &nonce, &extra, &cover_tag
        ));
    }

    #[test]
    fn input_cipher_binds_session_id_and_nonces() {
        let cn = [1u8; 16];
        let sn = [2u8; 16];
        let a = InputCipher::new_with_nonces("secret", 10, Some(&cn), Some(&sn));
        let b = InputCipher::new_with_nonces("secret", 10, Some(&cn), Some(&[3u8; 16]));
        let ct = a.seal(1, 10, b"hello").unwrap();
        assert_eq!(a.open(1, 10, &ct).unwrap(), b"hello");
        assert!(b.open(1, 10, &ct).is_err());
        assert!(a.open(2, 10, &ct).is_err());
        assert!(a.open(1, 11, &ct).is_err());
    }

    #[test]
    fn session_control_tag_binds_domain_session_nonces_and_payload() {
        let cn = [4u8; 16];
        let sn = [9u8; 16];
        let payload = 25_000u32.to_le_bytes();
        let tag = session_control_tag("secret", "BITRATE_CAP", 77, &cn, &sn, &payload);
        assert!(verify_session_control_tag("secret", "BITRATE_CAP", 77, &cn, &sn, &payload, &tag));
        assert!(!verify_session_control_tag("other", "BITRATE_CAP", 77, &cn, &sn, &payload, &tag));
        assert!(!verify_session_control_tag("secret", "KEYFRAME", 77, &cn, &sn, &payload, &tag));
        assert!(!verify_session_control_tag("secret", "BITRATE_CAP", 78, &cn, &sn, &payload, &tag));
        assert!(!verify_session_control_tag("secret", "BITRATE_CAP", 77, &[5u8; 16], &sn, &payload, &tag));
        assert!(!verify_session_control_tag("secret", "BITRATE_CAP", 77, &cn, &[8u8; 16], &payload, &tag));
        assert!(!verify_session_control_tag("secret", "BITRATE_CAP", 77, &cn, &sn, &10_000u32.to_le_bytes(), &tag));
    }
}
