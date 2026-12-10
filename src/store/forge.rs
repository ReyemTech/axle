//! Forge accounts and credentials (see `Store::put_forge_credential` and neighbours).
//!
//! `forge_accounts` binds an account a forge grants Axle (a GitHub App installation, later a
//! GitLab group or a Bitbucket workspace) to this scope, with what it grants. Not secret.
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

words!(
    /// `Removed`: the forge no longer shows the installation; the row stays as history.
    AccountStatus { Active => "active", Suspended => "suspended", Removed => "removed" }
);

words!(
    /// How an account came to be bound to this scope: automatically (a single-scope server)
    /// or through a signed install `state` naming the scope.
    AccountBinding { Auto => "auto", State => "state" }
);

words!(
    /// Whether an account grants every repository of its owner or a listed few.
    RepoSelection { All => "all", Selected => "selected" }
);

/// An account (an App installation, a group or a workspace) to record for this scope.
#[derive(Debug, Clone)]
pub struct ForgeAccountWrite<'a> {
    pub forge: &'a str,
    pub host: &'a str,
    /// The forge's id of the account (a GitHub installation id).
    pub external_id: &'a str,
    pub account_login: &'a str,
    /// `organization` or `user` on GitHub.
    pub account_kind: &'a str,
    pub app_id: &'a str,
    pub selection: RepoSelection,
    /// Lowercased `owner/name` paths; empty with `RepoSelection::All`.
    pub repositories: &'a [String],
    pub permissions: &'a serde_json::Value,
    pub events: &'a [String],
    pub status: AccountStatus,
    /// Used only when the row is new: a refresh keeps the first binding.
    pub binding: AccountBinding,
    pub now: OffsetDateTime,
}

/// An account bound to this scope. Not secret.
#[derive(Debug, Clone, PartialEq)]
pub struct ForgeAccount {
    pub id: Uuid,
    pub forge: String,
    pub host: String,
    pub external_id: String,
    pub account_login: String,
    pub account_kind: String,
    pub app_id: String,
    pub selection: RepoSelection,
    pub repositories: Vec<String>,
    pub permissions: serde_json::Value,
    pub events: Vec<String>,
    pub status: AccountStatus,
    pub binding: AccountBinding,
    pub bound_at: OffsetDateTime,
    pub refreshed_at: OffsetDateTime,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

impl ForgeAccount {
    /// Whether the account grants `repo_path` (`owner/name`, ASCII case-insensitive):
    /// with `All`, a repo the account itself owns (GitHub's "all repositories" grant
    /// covers only the installation account's repos); with `Selected`, a listed one.
    /// Status is not considered.
    pub fn covers(&self, repo_path: &str) -> bool {
        match self.selection {
            RepoSelection::All => repo_path.split_once('/').is_some_and(|(owner, name)| {
                !name.is_empty() && owner.eq_ignore_ascii_case(&self.account_login)
            }),
            RepoSelection::Selected => self
                .repositories
                .iter()
                .any(|r| r.eq_ignore_ascii_case(repo_path)),
        }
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
        for a in [
            AccountStatus::Active,
            AccountStatus::Suspended,
            AccountStatus::Removed,
        ] {
            assert_eq!(a.as_str().parse::<AccountStatus>(), Ok(a));
        }
        for b in [AccountBinding::Auto, AccountBinding::State] {
            assert_eq!(b.as_str().parse::<AccountBinding>(), Ok(b));
        }
        for r in [RepoSelection::All, RepoSelection::Selected] {
            assert_eq!(r.as_str().parse::<RepoSelection>(), Ok(r));
        }
    }

    fn account(selection: RepoSelection, repositories: &[&str]) -> ForgeAccount {
        let t = time::macros::datetime!(2026-12-09 9:00 UTC);
        ForgeAccount {
            id: Uuid::nil(),
            forge: "github".into(),
            host: "github.com".into(),
            external_id: "7".into(),
            account_login: "acme".into(),
            account_kind: "organization".into(),
            app_id: "123".into(),
            selection,
            repositories: repositories.iter().map(|r| r.to_string()).collect(),
            permissions: serde_json::json!({}),
            events: Vec::new(),
            status: AccountStatus::Suspended,
            binding: AccountBinding::Auto,
            bound_at: t,
            refreshed_at: t,
            created_at: t,
            updated_at: t,
        }
    }

    #[test]
    fn covers_selected_and_all() {
        let selected = account(RepoSelection::Selected, &["acme/web"]);
        assert!(selected.covers("acme/web"));
        assert!(selected.covers("Acme/Web"));
        assert!(!selected.covers("acme/api"));
        assert!(!selected.covers("acme/web2"));
    }

    #[test]
    fn all_covers_only_the_installation_account() {
        let all = account(RepoSelection::All, &[]);
        assert!(all.covers("acme/web"));
        assert!(all.covers("ACME/Web"));
        assert!(!all.covers("other/web"));
        assert!(!all.covers("acme2/web"));
        assert!(!all.covers("acm/web"));
        assert!(!all.covers("acme"));
        assert!(!all.covers("acme/"));
    }
}
