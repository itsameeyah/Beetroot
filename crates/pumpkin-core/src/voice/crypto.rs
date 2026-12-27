//! Hardware-accelerated AES-128-GCM transport encryption and v21 HMAC-SHA256
//! handshake nonces for the built-in Simple Voice Chat server.

use std::fmt;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};

use hmac::{Hmac, KeyInit, Mac};
use ring::aead::{AES_128_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use uuid::Uuid;

type HmacSha256 = Hmac<Sha256>;

/// Size in bytes of the AES-128 shared secret.
pub const SECRET_SIZE: usize = 16;

/// Size in bytes of the AES-128-GCM initialization vector (nonce).
pub const IV_SIZE: usize = 12;

/// Size in bytes of the AES-128-GCM authentication tag.
pub const TAG_SIZE: usize = 16;

/// Size in bytes of the v21 HMAC-SHA256 UDP handshake nonce.
pub const NONCE_SIZE: usize = 16;

/// Per-connection AES-128-GCM cipher with a pre-expanded key schedule and a
/// monotonic counter-based IV generator (zero RNG syscalls per packet).
pub struct VoiceCipher {
    secret: [u8; SECRET_SIZE],
    key: Option<LessSafeKey>,
    nonce_salt: [u8; 4],
    nonce_counter: AtomicU64,
}

impl fmt::Debug for VoiceCipher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VoiceCipher")
            .field("initialized", &self.key.is_some())
            .finish_non_exhaustive()
    }
}

impl VoiceCipher {
    /// Generates a new cipher with a cryptographically random 16-byte secret and
    /// 4-byte nonce salt.
    #[must_use]
    pub fn generate() -> Self {
        let rng = SystemRandom::new();
        let mut secret = [0u8; SECRET_SIZE];
        let mut nonce_salt = [0u8; 4];
        let ok = rng.fill(&mut secret).is_ok() && rng.fill(&mut nonce_salt).is_ok();
        let key = ok
            .then(|| UnboundKey::new(&AES_128_GCM, &secret).ok())
            .flatten()
            .map(LessSafeKey::new);
        Self {
            secret,
            key,
            nonce_salt,
            nonce_counter: AtomicU64::new(0),
        }
    }

    /// Creates a cipher from an existing 16-byte AES-128 secret with a fresh
    /// random 4-byte nonce salt.
    #[must_use]
    pub fn from_secret(secret: [u8; SECRET_SIZE]) -> Self {
        let rng = SystemRandom::new();
        let mut nonce_salt = [0u8; 4];
        let key = rng
            .fill(&mut nonce_salt)
            .ok()
            .and_then(|()| UnboundKey::new(&AES_128_GCM, &secret).ok())
            .map(LessSafeKey::new);
        Self {
            secret,
            key,
            nonce_salt,
            nonce_counter: AtomicU64::new(0),
        }
    }

    /// Returns the raw 16-byte AES-128 secret shared with the client.
    #[must_use]
    pub const fn secret(&self) -> &[u8; SECRET_SIZE] {
        &self.secret
    }

    /// Encrypts `plaintext` using AES-128-GCM and appends `iv (12B) || ciphertext || tag (16B)`
    /// to `out` without extra heap allocations when `out` has sufficient capacity.
    ///
    /// Callers reusing `out` should call `out.clear()` first if overwriting.
    /// Uses a unique `nonce_salt || counter.to_be_bytes()` IV per call.
    pub fn encrypt_into(&self, plaintext: &[u8], out: &mut Vec<u8>) -> Result<(), &'static str> {
        let key = self.key.as_ref().ok_or("voice cipher not initialized")?;
        let counter = self.nonce_counter.fetch_add(1, Ordering::Relaxed);
        let mut iv = [0u8; IV_SIZE];
        iv[..4].copy_from_slice(&self.nonce_salt);
        iv[4..].copy_from_slice(&counter.to_be_bytes());
        let nonce = Nonce::assume_unique_for_key(iv);

        out.reserve(IV_SIZE + plaintext.len() + TAG_SIZE);
        out.extend_from_slice(&iv);
        let data_start = out.len();
        out.extend_from_slice(plaintext);

        let tag = key
            .seal_in_place_separate_tag(nonce, Aad::empty(), &mut out[data_start..])
            .map_err(|_| "AES-128-GCM encryption failed")?;
        out.extend_from_slice(tag.as_ref());
        Ok(())
    }

    /// Decrypts `iv (12B) || ciphertext || tag (16B)` in place and returns the
    /// authenticated plaintext slice inside `encrypted`.
    pub fn decrypt_in_place<'a>(&self, encrypted: &'a mut [u8]) -> Result<&'a [u8], &'static str> {
        let key = self.key.as_ref().ok_or("voice cipher not initialized")?;
        if encrypted.len() < IV_SIZE + TAG_SIZE {
            return Err("encrypted voice payload too short");
        }
        let (iv_bytes, ciphertext_and_tag) = encrypted.split_at_mut(IV_SIZE);
        let iv: [u8; IV_SIZE] = iv_bytes
            .try_into()
            .map_err(|_| "invalid voice IV length")?;
        let nonce = Nonce::assume_unique_for_key(iv);
        let plaintext = key
            .open_in_place(nonce, Aad::empty(), ciphertext_and_tag)
            .map_err(|_| "AES-128-GCM decryption failed")?;
        Ok(plaintext)
    }
}

/// Computes the 16-byte v21 HMAC-SHA256 handshake nonce bound to
/// `(connection_id, ip, port)` matching Simple Voice Chat's `Server.createNonce`.
///
/// Matches Java's `ByteBuffer.put(ip).putInt(port)` layout (4-byte big-endian port).
#[must_use]
pub fn compute_handshake_nonce(
    hmac_secret: &[u8; 32],
    connection_id: Uuid,
    addr: SocketAddr,
) -> [u8; NONCE_SIZE] {
    let Ok(mut mac) = <HmacSha256 as KeyInit>::new_from_slice(hmac_secret) else {
        return [0u8; NONCE_SIZE];
    };
    mac.update(connection_id.as_bytes());
    match addr {
        SocketAddr::V4(v4) => mac.update(&v4.ip().octets()),
        SocketAddr::V6(v6) => mac.update(&v6.ip().octets()),
    }
    mac.update(&u32::from(addr.port()).to_be_bytes());
    let digest = mac.finalize().into_bytes();
    let mut nonce = [0u8; NONCE_SIZE];
    nonce.copy_from_slice(&digest[..NONCE_SIZE]);
    nonce
}

/// Verifies a client-supplied 16-byte v21 handshake nonce in constant time.
#[must_use]
pub fn verify_handshake_nonce(
    hmac_secret: &[u8; 32],
    connection_id: Uuid,
    addr: SocketAddr,
    provided: &[u8; NONCE_SIZE],
) -> bool {
    let expected = compute_handshake_nonce(hmac_secret, connection_id, addr);
    expected.ct_eq(provided).into()
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

    use uuid::Uuid;

    use super::{
        IV_SIZE, NONCE_SIZE, TAG_SIZE, VoiceCipher, compute_handshake_nonce, verify_handshake_nonce,
    };

    #[test]
    fn encrypt_decrypt_round_trip() {
        let cipher = VoiceCipher::generate();
        let plaintext = b"hello simple voice chat opus frame";
        let mut buf = Vec::new();
        cipher.encrypt_into(plaintext, &mut buf).unwrap();
        assert_eq!(buf.len(), IV_SIZE + plaintext.len() + TAG_SIZE);

        let decrypted = cipher.decrypt_in_place(&mut buf).unwrap();
        assert_eq!(decrypted, plaintext);
    }

    #[test]
    fn from_secret_interoperates() {
        let secret = [0x42u8; 16];
        let tx = VoiceCipher::from_secret(secret);
        let rx = VoiceCipher::from_secret(secret);
        assert_eq!(tx.secret(), &secret);
        assert_eq!(rx.secret(), &secret);

        let mut buf = Vec::new();
        tx.encrypt_into(b"payload", &mut buf).unwrap();
        let decrypted = rx.decrypt_in_place(&mut buf).unwrap();
        assert_eq!(decrypted, b"payload");
    }

    #[test]
    fn decrypt_rejects_tampered_or_truncated_data() {
        let cipher = VoiceCipher::generate();
        let mut buf = Vec::new();
        cipher.encrypt_into(b"authentic data", &mut buf).unwrap();

        let last = buf.len() - 1;
        buf[last] ^= 0x01;
        assert!(cipher.decrypt_in_place(&mut buf).is_err());

        let mut short = vec![0u8; IV_SIZE + TAG_SIZE - 1];
        assert!(cipher.decrypt_in_place(&mut short).is_err());
    }

    #[test]
    fn encrypt_generates_unique_nonces() {
        let cipher = VoiceCipher::generate();
        let mut a = Vec::new();
        let mut b = Vec::new();
        cipher.encrypt_into(b"same", &mut a).unwrap();
        cipher.encrypt_into(b"same", &mut b).unwrap();
        assert_ne!(&a[..IV_SIZE], &b[..IV_SIZE]);
        assert_ne!(a, b);
    }

    #[test]
    fn handshake_nonce_binds_connection_and_address() {
        let secret = [0xA5u8; 32];
        let conn_id = Uuid::from_u128(0x0123_4567_89ab_cdef_fedc_ba98_7654_3210);
        let v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 24454);
        let v4_other_port = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 24455);
        let v6 = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 24454);

        let nonce_v4 = compute_handshake_nonce(&secret, conn_id, v4);
        assert_eq!(nonce_v4.len(), NONCE_SIZE);
        assert!(verify_handshake_nonce(&secret, conn_id, v4, &nonce_v4));
        assert!(!verify_handshake_nonce(
            &secret,
            conn_id,
            v4_other_port,
            &nonce_v4
        ));
        assert!(!verify_handshake_nonce(&secret, conn_id, v6, &nonce_v4));
        assert!(!verify_handshake_nonce(
            &secret,
            Uuid::from_u128(1),
            v4,
            &nonce_v4
        ));

        let mut wrong = nonce_v4;
        wrong[0] ^= 0x80;
        assert!(!verify_handshake_nonce(&secret, conn_id, v4, &wrong));
    }
}
