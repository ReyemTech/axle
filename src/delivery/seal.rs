//! The server's `AXL_SECRET_KEY` and what it seals at rest (XChaCha20-Poly1305): delivery
//! webhook secrets (`seal`/`open`) and stored forge credentials (`seal_credential`/
//! `open_credential`, with AAD naming the credential's slot and the key's id). Also a
//! secret's fingerprint, hook ids, and the HMAC-SHA256 request signature.

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{KeyInit, XChaCha20Poly1305, XNonce};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

use crate::config::ConfigError;
use crate::store::{CredentialPurpose, ForgeCredentialKind};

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

    /// A 32-byte key for `purpose`, derived from this one (HMAC-SHA256 with the purpose as
    /// the message), so each use of `AXL_SECRET_KEY` has its own key.
    pub(crate) fn derive(&self, purpose: &[u8]) -> [u8; 32] {
        let mut mac = <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(&self.0)
            .expect("HMAC takes a key of any length");
        mac.update(purpose);
        mac.finalize().into_bytes().into()
    }

    /// The first 8 hex digits of SHA-256("axl secret key id v1" || key): stored with each
    /// sealed credential, so a row sealed under another key is named, not just unopenable.
    pub fn key_id(&self) -> String {
        let mut h = Sha256::new();
        h.update(b"axl secret key id v1");
        h.update(self.0);
        hex(&h.finalize()[..4])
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

/// A credential sealed for `forge_credentials`: standard base64 of nonce‖ciphertext‖tag (the
/// layout `seal` writes) and the id of the key that sealed it. Its `Debug` hides `sealed`.
#[derive(Clone, PartialEq, Eq)]
pub struct SealedCredential {
    pub sealed: String,
    pub key_id: String,
}

impl std::fmt::Debug for SealedCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SealedCredential")
            .field("sealed", &"***")
            .field("key_id", &self.key_id)
            .finish()
    }
}

/// Why a sealed credential did not open.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OpenError {
    /// It was sealed under another key (`stored` is that key's id).
    #[error("sealed under key {stored}")]
    KeyMismatch { stored: String },
    /// Bad base64, too short, altered, sealed for another slot, or not UTF-8.
    #[error("the sealed value does not open")]
    Corrupt,
}

/// The AAD that binds a sealed credential to its slot: forge, host, kind and purpose. No
/// scope or row id, so an `axl move` into another scope still opens it.
pub fn credential_aad(
    forge: &str,
    host: &str,
    kind: ForgeCredentialKind,
    purpose: CredentialPurpose,
) -> Vec<u8> {
    format!("axl/forge-credential/v1|{forge}|{host}|{kind}|{purpose}").into_bytes()
}

/// Seals `plain` under `key` with `aad`: a random 24-byte nonce first, as `seal` does.
pub fn seal_credential(key: &SecretKey, aad: &[u8], plain: &str) -> SealedCredential {
    let nonce: [u8; NONCE_LEN] = random();
    let body = key
        .cipher()
        .encrypt(
            &XNonce::from(nonce),
            Payload {
                msg: plain.as_bytes(),
                aad,
            },
        )
        .expect("a short secret always encrypts");
    let mut out = nonce.to_vec();
    out.extend_from_slice(&body);
    SealedCredential {
        sealed: STANDARD.encode(out),
        key_id: key.key_id(),
    }
}

/// Opens what `seal_credential` made. `KeyMismatch` when `key_id` is not `key`'s;
/// `Corrupt` when it does not open under `key` and `aad`.
pub fn open_credential(
    key: &SecretKey,
    aad: &[u8],
    sealed: &str,
    key_id: &str,
) -> Result<secrecy::SecretString, OpenError> {
    if key_id != key.key_id() {
        return Err(OpenError::KeyMismatch {
            stored: key_id.to_string(),
        });
    }
    let bytes = STANDARD.decode(sealed).map_err(|_| OpenError::Corrupt)?;
    if bytes.len() < NONCE_LEN {
        return Err(OpenError::Corrupt);
    }
    let (nonce, body) = bytes.split_at(NONCE_LEN);
    let nonce: [u8; NONCE_LEN] = nonce.try_into().map_err(|_| OpenError::Corrupt)?;
    let plain = key
        .cipher()
        .decrypt(&XNonce::from(nonce), Payload { msg: body, aad })
        .map_err(|_| OpenError::Corrupt)?;
    let text = String::from_utf8(plain).map_err(|_| OpenError::Corrupt)?;
    Ok(secrecy::SecretString::from(text))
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

pub(crate) fn unhex(s: &str) -> Option<Vec<u8>> {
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

    fn aad(purpose: CredentialPurpose) -> Vec<u8> {
        credential_aad("github", "github.com", ForgeCredentialKind::Pat, purpose)
    }

    #[test]
    fn credential_round_trip() {
        use secrecy::ExposeSecret;
        let k = key(1);
        let sealed = seal_credential(&k, &aad(CredentialPurpose::Read), "ghp_x");
        assert_eq!(sealed.key_id, k.key_id());
        assert!(!sealed.sealed.contains("ghp_x"));
        let opened = open_credential(
            &k,
            &aad(CredentialPurpose::Read),
            &sealed.sealed,
            &sealed.key_id,
        )
        .unwrap();
        assert_eq!(opened.expose_secret(), "ghp_x");
    }

    #[test]
    fn credential_other_key_is_key_mismatch() {
        let (a, b) = (key(1), key(2));
        let sealed = seal_credential(&a, &aad(CredentialPurpose::Read), "ghp_x");
        let err = open_credential(
            &b,
            &aad(CredentialPurpose::Read),
            &sealed.sealed,
            &sealed.key_id,
        )
        .unwrap_err();
        assert_eq!(err, OpenError::KeyMismatch { stored: a.key_id() });
    }

    #[test]
    fn credential_other_aad_is_corrupt() {
        let k = key(1);
        let sealed = seal_credential(&k, &aad(CredentialPurpose::Read), "ghp_x");
        let err = open_credential(
            &k,
            &aad(CredentialPurpose::Merge),
            &sealed.sealed,
            &sealed.key_id,
        )
        .unwrap_err();
        assert_eq!(err, OpenError::Corrupt);
    }

    #[test]
    fn credential_tampered_is_corrupt() {
        let k = key(1);
        let a = aad(CredentialPurpose::Read);
        let sealed = seal_credential(&k, &a, "ghp_x");
        let mut bytes = STANDARD.decode(&sealed.sealed).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        let flipped = STANDARD.encode(&bytes);
        assert_eq!(
            open_credential(&k, &a, &flipped, &sealed.key_id).unwrap_err(),
            OpenError::Corrupt
        );
        let cut = STANDARD.encode(&bytes[..10]);
        assert_eq!(
            open_credential(&k, &a, &cut, &sealed.key_id).unwrap_err(),
            OpenError::Corrupt
        );
        assert_eq!(
            open_credential(&k, &a, "not base64!", &sealed.key_id).unwrap_err(),
            OpenError::Corrupt
        );
        assert_eq!(
            open_credential(&k, &a, "", &sealed.key_id).unwrap_err(),
            OpenError::Corrupt
        );
    }

    #[test]
    fn credential_nonces_differ() {
        let k = key(1);
        let a = aad(CredentialPurpose::Read);
        assert_ne!(
            seal_credential(&k, &a, "ghp_x").sealed,
            seal_credential(&k, &a, "ghp_x").sealed
        );
    }

    #[test]
    fn key_id_is_stable_and_short() {
        let id = key(1).key_id();
        assert_eq!(id.len(), 8);
        assert!(
            id.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
        assert_eq!(key(1).key_id(), id);
        assert_ne!(key(2).key_id(), id);
    }

    #[test]
    fn credential_aad_words() {
        assert_eq!(
            aad(CredentialPurpose::Read),
            b"axl/forge-credential/v1|github|github.com|pat|read".to_vec()
        );
        assert_eq!(
            credential_aad(
                "github",
                "ghe.acme.io",
                ForgeCredentialKind::App,
                CredentialPurpose::Any
            ),
            b"axl/forge-credential/v1|github|ghe.acme.io|app|any".to_vec()
        );
    }

    #[test]
    fn sealed_credential_debug_hides_value() {
        let sealed = seal_credential(&key(1), &aad(CredentialPurpose::Read), "ghp_x");
        let shown = format!("{sealed:?}");
        assert!(!shown.contains(&sealed.sealed), "{shown}");
        assert!(shown.contains(&sealed.key_id), "{shown}");
    }
}
