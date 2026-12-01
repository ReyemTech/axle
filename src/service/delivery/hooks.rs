//! A project's delivery webhook: create, rotate and delete its signing secret, and open it
//! for the webhook handler. The secret is shown once and stored sealed under
//! `AXL_SECRET_KEY`; afterwards only its fingerprint is shown.

use time::OffsetDateTime;

use crate::config::MissingPublicUrl;
use crate::delivery::seal::{self, SecretKey};
use crate::domain::{Project, ProjectId};
use crate::store::DeliveryHook;

use super::{DeliveryError, DeliveryService};

/// What the project's Delivery panel shows of its webhook (never the secret).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookStatus {
    /// `None` when the server cannot tell its public address (bound beyond loopback without
    /// `AXL_PUBLIC_URL`).
    pub url: Option<String>,
    pub fingerprint: String,
    pub created_at: OffsetDateTime,
    pub rotated_at: Option<OffsetDateTime>,
}

impl DeliveryService {
    /// Whether webhooks are on (`AXL_SECRET_KEY` is set).
    pub fn webhooks_enabled(&self) -> bool {
        self.secret_key.is_some()
    }

    fn key(&self) -> Result<&SecretKey, DeliveryError> {
        self.secret_key.as_ref().ok_or(DeliveryError::NoSecretKey)
    }

    fn hook_url(&self, hook_id: &str) -> Result<String, DeliveryError> {
        let base = self.base_url.as_deref().ok_or(MissingPublicUrl)?;
        Ok(format!("{base}/hooks/delivery/{hook_id}"))
    }

    /// Creates the project's webhook (replacing any): a new id and secret. Returns the URL
    /// and the secret, which is never shown again.
    pub async fn create_hook(&self, project: &Project) -> Result<(String, String), DeliveryError> {
        let key = self.key()?;
        let hook_id = seal::new_hook_id();
        let url = self.hook_url(&hook_id)?;
        let secret = seal::new_secret();
        self.store
            .put_hook(&DeliveryHook {
                project_id: project.id,
                hook_id,
                secret_sealed: seal::seal(key, secret.as_bytes()),
                secret_fingerprint: seal::fingerprint(&secret),
                created_at: self.clock.now(),
                rotated_at: None,
            })
            .await?;
        Ok((url, secret))
    }

    /// A new secret for the project's webhook, keeping its id (and URL). Returns the URL and
    /// the secret, shown once.
    pub async fn rotate_hook(&self, project: &Project) -> Result<(String, String), DeliveryError> {
        let key = self.key()?;
        let hook = self
            .store
            .hook_for_project(project.id)
            .await?
            .ok_or(DeliveryError::NoHook)?;
        let url = self.hook_url(&hook.hook_id)?;
        let secret = seal::new_secret();
        self.store
            .put_hook(&DeliveryHook {
                secret_sealed: seal::seal(key, secret.as_bytes()),
                secret_fingerprint: seal::fingerprint(&secret),
                rotated_at: Some(self.clock.now()),
                ..hook
            })
            .await?;
        Ok((url, secret))
    }

    /// Deletes the project's webhook; whether it had one.
    pub async fn delete_hook(&self, project: &Project) -> Result<bool, DeliveryError> {
        self.key()?;
        Ok(self.store.delete_hook(project.id).await?)
    }

    /// The project's webhook as the panel shows it; `None` without one.
    pub async fn hook_status(
        &self,
        project: &Project,
    ) -> Result<Option<HookStatus>, DeliveryError> {
        let Some(hook) = self.store.hook_for_project(project.id).await? else {
            return Ok(None);
        };
        Ok(Some(HookStatus {
            url: self.hook_url(&hook.hook_id).ok(),
            fingerprint: hook.secret_fingerprint,
            created_at: hook.created_at,
            rotated_at: hook.rotated_at,
        }))
    }

    /// The project and the secret of webhook `hook_id`; `None` when webhooks are off, the
    /// hook is unknown, or its secret does not open under this server's key.
    pub async fn open_hook(
        &self,
        hook_id: &str,
    ) -> Result<Option<(ProjectId, Vec<u8>)>, DeliveryError> {
        let Some(key) = &self.secret_key else {
            return Ok(None);
        };
        // A hook id is 32 lowercase hex digits; anything else is not looked up.
        if hook_id.len() != 32 || !hook_id.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')) {
            return Ok(None);
        }
        let Some(hook) = self.store.hook_by_id(hook_id).await? else {
            return Ok(None);
        };
        Ok(seal::open(key, &hook.secret_sealed).map(|secret| (hook.project_id, secret)))
    }
}
