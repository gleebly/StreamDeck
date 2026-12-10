use anyhow::{Result, bail};
use chacha20poly1305::{
    ChaCha20Poly1305, Key, Nonce,
    aead::{Aead, KeyInit},
};

/// Derives a 32-byte key from a user pre-shared key (PSK) and domain separator.
pub fn derive_key(psk: &str, context: &str) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new_derive_key(context);
    hasher.update(psk.as_bytes());
    *hasher.finalize().as_bytes()
}

/// Computes a 16-byte authentication tag for Hello/Welcome handshakes.
pub fn handshake_tag(psk: &str, nonce: &[u8; 16], extra: &[u8]) -> [u8; 16] {
    let key = derive_key(psk, "deckstream-handshake-v1");
    let mut hasher = blake3::Hasher::new_keyed(&key);
    hasher.update(nonce);
    hasher.update(extra);
    let out = hasher.finalize();
    let mut tag = [0u8; 16];
    tag.copy_from_slice(&out.as_bytes()[..16]);
    tag
}

pub fn verify_handshake_tag(psk: &str, nonce: &[u8; 16], extra: &[u8], expected: &[u8; 16]) -> bool {
    let actual = handshake_tag(psk, nonce, extra);
    // Constant-time comparison
    let mut diff = 0u8;
    for (a, b) in actual.iter().zip(expected.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// AEAD cipher for encrypting & authenticating sensitive input/control packets.
pub struct InputCipher {
    cipher: ChaCha20Poly1305,
}

impl InputCipher {
    pub fn new(psk: &str, session_id: u32) -> Self {
        let mut key_bytes = derive_key(psk, "deckstream-input-aead-v1");
        let sid = session_id.to_le_bytes();
        for i in 0..4 {
            key_bytes[i] ^= sid[i];
        }
        let key = Key::from_slice(&key_bytes);
        Self {
            cipher: ChaCha20Poly1305::new(key),
        }
    }

    pub fn seal(&self, seq: u32, session_id: u32, plaintext: &[u8]) -> Result<Vec<u8>> {
        let nonce_bytes = make_nonce(session_id, seq);
        let nonce = Nonce::from_slice(&nonce_bytes);
        self.cipher
            .encrypt(nonce, plaintext)
            .map_err(|_| anyhow::anyhow!("AEAD encrypt failed"))
    }

    pub fn open(&self, seq: u32, session_id: u32, ciphertext: &[u8]) -> Result<Vec<u8>> {
        let nonce_bytes = make_nonce(session_id, seq);
        let nonce = Nonce::from_slice(&nonce_bytes);
        self.cipher
            .decrypt(nonce, ciphertext)
            .map_err(|_| anyhow::anyhow!("AEAD decrypt/auth failed"))
    }
}

fn make_nonce(session_id: u32, seq: u32) -> [u8; 12] {
    let mut n = [0u8; 12];
    n[0..4].copy_from_slice(&session_id.to_le_bytes());
    n[4..8].copy_from_slice(&seq.to_le_bytes());
    n[8..12].copy_from_slice(b"DSIN");
    n
}

pub fn ensure_len(buf: &[u8], min_len: usize) -> Result<()> {
    if buf.len() < min_len {
        bail!("packet truncated: got {} bytes, need >= {}", buf.len(), min_len);
    }
    Ok(())
}
