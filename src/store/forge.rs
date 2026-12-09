//! Forge accounts and credentials (see `Store::put_forge_credential` and neighbours).
//!
//! `forge_credentials` holds what a forge adapter authenticates with: a personal token per
//! purpose (`pat`), or the App's own secrets (`app`). Each row carries an opaque sealed value
//! (base64 text) and the id of the key that sealed it; the cipher lives in the code that
//! seals and opens it, never here. At most one row per (forge, host, kind, purpose) is
//! current (active or invalid); a revoked row is history and holds no sealed value.
//!
//! Only [`SealedForgeCredential`] carries the sealed value, and its `Debug` hides it.
//! [`ForgeCredentialInfo`], what listings return, has no secret field at all.

use std::fmt;
use std::str::FromStr;

use time::OffsetDateTime;
use uuid::Uuid;

macro_rules! words {
    ($(#[$m:meta])* $name:ident { $($variant:ident => $word:literal),* $(,)? }) => {
        $(#[$m])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum $name { $($variant),* }

        impl $name {
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $word),* }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl FromStr for $name {
            type Err = String;
            fn from_str(s: &str) -> Result<Self, String> {
                match s {
                    $($word => Ok(Self::$variant),)*
                    other => Err(format!(concat!(stringify!($name), " {:?}"), other)),
                }
            }
        }
    };
}

words!(
    /// What a stored credential is.
    ForgeCredentialKind { Pat => "pat", App => "app" }
);

words!(
    /// What a stored credential is for. An `app` row is always `Any`; a `pat` row never is.
    CredentialPurpose { Read => "read", Merge => "merge", Any => "any" }
);

words!(
    /// `Invalid` stays current (the forge rejected it; it is reported until replaced);
    /// `Revoked` is history.
    ForgeCredentialStatus { Active => "active", Invalid => "invalid", Revoked => "revoked" }
);

/// A credential to store. `sealed` is opaque base64 text sealed under `key_id`.
#[derive(Clone)]
pub struct NewForgeCredential<'a> {
    pub forge: &'a str,
    pub host: &'a str,
    pub kind: ForgeCredentialKind,
    pub purpose: CredentialPurpose,
    pub sealed: &'a str,
    pub key_id: &'a str,
    pub last4: Option<&'a str>,
    pub account_login: Option<&'a str>,
    pub permissions: Option<&'a serde_json::Value>,
    pub expires_at: Option<OffsetDateTime>,
    pub created_by: &'a str,
    pub now: OffsetDateTime,
}

impl fmt::Debug for NewForgeCredential<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewForgeCredential")
            .field("forge", &self.forge)
            .field("host", &self.host)
            .field("kind", &self.kind)
            .field("purpose", &self.purpose)
            .field("sealed", &"***")
            .field("key_id", &self.key_id)
            .finish_non_exhaustive()
    }
}

/// A stored credential without its secret: what listings and status pages may show.
#[derive(Debug, Clone, PartialEq)]
pub struct ForgeCredentialInfo {
    pub id: Uuid,
    pub forge: String,
    pub host: String,
    pub kind: ForgeCredentialKind,
    pub purpose: CredentialPurpose,
    pub key_id: String,
    pub last4: Option<String>,
    pub account_login: Option<String>,
    pub permissions: Option<serde_json::Value>,
    pub expires_at: Option<OffsetDateTime>,
    pub last_used_at: Option<OffsetDateTime>,
    pub status: ForgeCredentialStatus,
    pub status_reason: Option<String>,
    pub created_by: String,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

/// A current credential with its sealed value, for the code that opens it. Never returned by
/// an API; its `Debug` hides the sealed value.
#[derive(Clone, PartialEq)]
pub struct SealedForgeCredential {
    pub info: ForgeCredentialInfo,
    pub sealed: String,
}

impl fmt::Debug for SealedForgeCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SealedForgeCredential")
            .field("info", &self.info)
            .field("sealed", &"***")
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_round_trip() {
        for k in [ForgeCredentialKind::Pat, ForgeCredentialKind::App] {
            assert_eq!(k.as_str().parse::<ForgeCredentialKind>(), Ok(k));
        }
        for p in [
            CredentialPurpose::Read,
            CredentialPurpose::Merge,
            CredentialPurpose::Any,
        ] {
            assert_eq!(p.as_str().parse::<CredentialPurpose>(), Ok(p));
        }
        for s in [
            ForgeCredentialStatus::Active,
            ForgeCredentialStatus::Invalid,
            ForgeCredentialStatus::Revoked,
        ] {
            assert_eq!(s.as_str().parse::<ForgeCredentialStatus>(), Ok(s));
        }
        assert!("PAT".parse::<ForgeCredentialKind>().is_err());
    }
}
