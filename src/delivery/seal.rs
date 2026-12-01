//! Webhook secrets: the server's `AXL_SECRET_KEY`, sealing a secret at rest
//! (XChaCha20-Poly1305), its fingerprint, hook ids, and the HMAC-SHA256 request signature.

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use chacha20poly1305::aead::Aead;
use chacha20poly1305::{KeyInit, XChaCha20Poly1305, XNonce};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

use crate::config::ConfigError;

/// The server key that seals webhook secrets (`AXL_SECRET_KEY`, 32 bytes, standard base64).
/// Its `Debug` output never shows the key.
#[derive(Clone)]
pub struct SecretKey([u8; 32]);

impl std::fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretKey(..)")
    }
}

impl SecretKey {
    /// Parses `AXL_SECRET_KEY`: standard base64 of exactly 32 bytes (surrounding whitespace
    /// ignored). Anything else is an error naming the variable.
    pub fn from_base64(s: &str) -> Result<Self, ConfigError> {
        let bytes = STANDARD
            .decode(s.trim())
            .map_err(|_| ConfigError::BadSecretKey)?;
        let key: [u8; 32] = bytes.try_into().map_err(|_| ConfigError::BadSecretKey)?;
        Ok(Self(key))
    }

    fn cipher(&self) -> XChaCha20Poly1305 {
        XChaCha20Poly1305::new(&self.0.into())
    }
}

/// The nonce length of XChaCha20-Poly1305, prefixed to every sealed value.
const NONCE_LEN: usize = 24;

fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes).expect("the OS random source is available");
    bytes
}

/// Seals `plain` under `key`: a random 24-byte nonce followed by the ciphertext and tag.
pub fn seal(key: &SecretKey, plain: &[u8]) -> Vec<u8> {
    let nonce: [u8; NONCE_LEN] = random();
    let sealed = key
        .cipher()
        .encrypt(&XNonce::from(nonce), plain)
        .expect("a short secret always encrypts");
    let mut out = nonce.to_vec();
    out.extend_from_slice(&sealed);
    out
}

/// Opens what `seal` made under the same key; `None` when it was altered, cut short or
/// sealed under another key.
pub fn open(key: &SecretKey, sealed: &[u8]) -> Option<Vec<u8>> {
    if sealed.len() < NONCE_LEN {
        return None;
    }
    let (nonce, body) = sealed.split_at(NONCE_LEN);
    let nonce: [u8; NONCE_LEN] = nonce.try_into().ok()?;
    key.cipher().decrypt(&XNonce::from(nonce), body).ok()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The first 8 hex digits of the SHA-256 of `secret`, shown in place of the secret.
pub fn fingerprint(secret: &str) -> String {
    hex(&Sha256::digest(secret.as_bytes())[..4])
}

/// A new hook id: 16 random bytes as lowercase hex.
pub fn new_hook_id() -> String {
    hex(&random::<16>())
}

/// A new webhook secret: `axd_` and 32 random bytes in base64url without padding.
pub fn new_secret() -> String {
    format!("axd_{}", URL_SAFE_NO_PAD.encode(random::<32>()))
}

fn mac(secret: &[u8], timestamp: i64, body: &[u8]) -> Hmac<Sha256> {
    let mut mac = <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(secret)
        .expect("HMAC takes a key of any length");
    mac.update(timestamp.to_string().as_bytes());
    mac.update(b".");
    mac.update(body);
    mac
}

/// `X-Axl-Signature` for `body` sent at `timestamp`: `sha256=` and the hex HMAC-SHA256 of
/// `<timestamp>.<body>` under `secret`.
pub fn sign(secret: &[u8], timestamp: i64, body: &[u8]) -> String {
    format!(
        "sha256={}",
        hex(&mac(secret, timestamp, body).finalize().into_bytes())
    )
}

/// Whether `header` is the signature of exactly these bytes, compared in constant time.
pub fn verify(secret: &[u8], timestamp: i64, body: &[u8], header: &str) -> bool {
    let Some(hex) = header.trim().strip_prefix("sha256=") else {
        return false;
    };
    let Some(given) = unhex(hex) else {
        return false;
    };
    mac(secret, timestamp, body).verify_slice(&given).is_ok()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) || s.len() > 128 {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(byte: u8) -> SecretKey {
        SecretKey::from_base64(&STANDARD.encode([byte; 32])).unwrap()
    }

    #[test]
    fn secret_key_config() {
        assert!(SecretKey::from_base64(&STANDARD.encode([7u8; 32])).is_ok());
        let short = SecretKey::from_base64(&STANDARD.encode([7u8; 31])).unwrap_err();
        assert!(short.to_string().contains("AXL_SECRET_KEY"), "{short}");
        let garbled = SecretKey::from_base64("not base64 at all!").unwrap_err();
        assert!(garbled.to_string().contains("AXL_SECRET_KEY"), "{garbled}");
        // Surrounding whitespace (a trailing newline from a file) is ignored.
        assert!(SecretKey::from_base64(&format!(" {}\n", STANDARD.encode([7u8; 32]))).is_ok());
        // The key never shows in Debug output.
        let shown = format!("{:?}", key(9));
        assert!(!shown.contains('9') || shown == "SecretKey(..)", "{shown}");
        assert_eq!(shown, "SecretKey(..)");
    }

    #[test]
    fn seal_round_trip() {
        let k = key(1);
        let sealed = seal(&k, b"axd_secret");
        assert_eq!(open(&k, &sealed).as_deref(), Some(&b"axd_secret"[..]));
        // A fresh nonce each time.
        assert_ne!(seal(&k, b"axd_secret"), sealed);
        let mut flipped = sealed.clone();
        let last = flipped.len() - 1;
        flipped[last] ^= 1;
        assert_eq!(open(&k, &flipped), None);
        assert_eq!(open(&key(2), &sealed), None);
        assert_eq!(open(&k, &sealed[..10]), None);
    }

    #[test]
    fn ids_secrets_and_fingerprints() {
        let id = new_hook_id();
        assert_eq!(id.len(), 32);
        assert!(
            id.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
        assert_ne!(new_hook_id(), id);
        let secret = new_secret();
        assert!(secret.starts_with("axd_"));
        assert_eq!(secret.len(), 4 + 43);
        assert!(!secret.contains('='));
        // First 8 hex of SHA-256("abc").
        assert_eq!(fingerprint("abc"), "ba7816bf");
    }

    #[test]
    fn sign_known_vector() {
        // printf '%s' '1700000000.{"kind":"released","version":"v1"}' \
        //   | openssl dgst -sha256 -hmac 'axd_test'
        let body = br#"{"kind":"released","version":"v1"}"#;
        assert_eq!(
            sign(b"axd_test", 1_700_000_000, body),
            "sha256=22b2fb3e439957883ed7778a05c0d0547a989ef55de1c0fed1c0762425e67080"
        );
    }

    #[test]
    fn verify_rejects_wrong() {
        let body = b"{\"kind\":\"released\",\"version\":\"v1\"}\n";
        let good = sign(b"s3cret", 42, body);
        assert!(verify(b"s3cret", 42, body, &good));
        assert!(!verify(b"other", 42, body, &good));
        assert!(!verify(b"s3cret", 43, body, &good));
        assert!(!verify(b"s3cret", 42, &body[..body.len() - 1], &good));
        assert!(!verify(b"s3cret", 42, body, &good.replace("sha256=", "")));
        assert!(!verify(b"s3cret", 42, body, "sha256=zz"));
        assert!(!verify(b"s3cret", 42, body, ""));
        // The hex may come in upper case.
        assert!(verify(
            b"s3cret",
            42,
            body,
            &good.to_uppercase().replace("SHA256=", "sha256=")
        ));
    }
}
