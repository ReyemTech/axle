//! Owner operations and one-run delivery for sealed Fleet provider API keys.

use secrecy::ExposeSecret;
use time::OffsetDateTime;

use crate::delivery::seal::{self, SecretKey};
use crate::domain::FleetNodeId;
use crate::service::fleet::FleetService;
use crate::shared::fleet::HarnessOffer;
use crate::store::{
    FleetCredentialBinding, FleetCredentialFetch, FleetCredentialMetadata, FleetCredentialWrite,
    FleetRun, Store, StoreError,
};

const AUDIT_ACTOR_OWNER: &str = "owner";

/// The harnesses nodes can run on a vault credential: each active, unexpired API key's
/// bindings with a compatible provider, as (node, or any node; harness). `load` reads metadata
/// only, so it needs no `AXL_SECRET_KEY`; readiness uses [`VaultBindings::usable`], which also
/// needs the key that opens them. Subscription sign-ins stay on the node and never count.
#[derive(Debug, Default)]
pub struct VaultBindings(pub(crate) Vec<(Option<FleetNodeId>, String)>);

impl VaultBindings {
    pub async fn load(store: &dyn Store, now: OffsetDateTime) -> Result<Self, StoreError> {
        let mut out = Vec::new();
        for credential in store.fleet_credentials().await?.into_iter().filter(|c| {
            c.status == "active" && c.expires_at.is_none_or(|expires_at| expires_at > now)
        }) {
            for b in store.fleet_credential_bindings(&credential.id).await? {
                if validate_provider_binding(&credential.provider, &b.harness, &credential.config) {
                    out.push((b.node_id, b.harness));
                }
            }
        }
        Ok(Self(out))
    }

    /// The bindings a run can actually use: none without `key` (`AXL_SECRET_KEY`), since the
    /// server could not open a bound key to deliver it. Readiness checks load through this.
    pub async fn usable(
        store: &dyn Store,
        now: OffsetDateTime,
        key: Option<&SecretKey>,
    ) -> Result<Self, StoreError> {
        match key {
            Some(_) => Self::load(store, now).await,
            None => Ok(Self::default()),
        }
    }

    /// Whether a key bound to `harness` covers `node` (bound to it or to any node).
    pub fn covers(&self, node: FleetNodeId, harness: &str) -> bool {
        self.0
            .iter()
            .any(|(n, h)| h == harness && n.is_none_or(|n| n == node))
    }

    /// Whether a key bound to `harness` covers another node but not `node`.
    pub fn covers_elsewhere(&self, node: FleetNodeId, harness: &str) -> bool {
        !self.covers(node, harness) && self.0.iter().any(|(_, h)| h == harness)
    }
}

/// Whether `node` can run `harness`: signed in there, or on a vault API key bound to it. The
/// claim, follow-up offers, autonomy dispatch and the UI's waiting text all use this rule.
pub fn harness_ready(node: FleetNodeId, harness: &HarnessOffer, vault: &VaultBindings) -> bool {
    harness.signed_in() || vault.covers(node, &harness.name)
}

/// Whether `node` runs `harness` on a vault API key rather than its own sign-in: signed out
/// there and covered. Such a run does not spend the node's subscription, so the subscription
/// gate does not hold it.
pub fn on_api_key(node: FleetNodeId, harness: &HarnessOffer, vault: &VaultBindings) -> bool {
    !harness.signed_in() && vault.covers(node, &harness.name)
}

struct DeliveredProviderCredential {
    env: Vec<(String, String)>,
    files: Vec<crate::shared::fleet::RunCredentialFile>,
}

#[derive(Debug, thiserror::Error)]
pub enum FleetCredentialError {
    #[error("AXL_SECRET_KEY is required to use the Fleet credential vault")]
    NoSecretKey,
    #[error("unsupported provider or harness binding")]
    UnsupportedBinding,
    #[error("credential is not available for this live run")]
    NotAvailable,
    #[error("the credential cannot be opened under the configured key")]
    CannotOpen,
    #[error(transparent)]
    Store(#[from] StoreError),
}

#[derive(Debug, Clone)]
pub struct FleetCredentialListing {
    pub credentials: Vec<FleetCredentialMetadata>,
    pub bindings: Vec<FleetCredentialBinding>,
}

pub struct FleetRunSecret {
    pub provider: String,
    pub env: Vec<(String, String)>,
    pub files: Vec<crate::shared::fleet::RunCredentialFile>,
}

struct SecretJson(serde_json::Value);

impl Drop for SecretJson {
    fn drop(&mut self) {
        zeroize_value(&mut self.0);
    }
}

impl std::fmt::Debug for FleetRunSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FleetRunSecret")
            .field("provider", &self.provider)
            .field("env", &"<redacted>")
            .field("files", &self.files.len())
            .finish()
    }
}

impl Drop for FleetRunSecret {
    fn drop(&mut self) {
        use secrecy::zeroize::Zeroize;
        for (_, value) in &mut self.env {
            value.zeroize();
        }
        for file in &mut self.files {
            file.contents.zeroize();
        }
    }
}

impl FleetService {
    fn vault_key(&self) -> Result<&SecretKey, FleetCredentialError> {
        self.secret_key
            .as_ref()
            .ok_or(FleetCredentialError::NoSecretKey)
    }

    /// Metadata and binding rows only. Never returns a secret or ciphertext.
    pub async fn credential_listing(&self) -> Result<FleetCredentialListing, FleetCredentialError> {
        let credentials = self.store.fleet_credentials().await?;
        let mut bindings = Vec::new();
        for credential in &credentials {
            bindings.extend(self.store.fleet_credential_bindings(&credential.id).await?);
        }
        Ok(FleetCredentialListing {
            credentials,
            bindings,
        })
    }

    /// Adds a provider API key. The plaintext is sealed before it crosses the store boundary.
    pub async fn put_api_key(
        &self,
        credential_id: Option<&str>,
        provider: &str,
        secrets: serde_json::Value,
        config: serde_json::Value,
        now: OffsetDateTime,
    ) -> Result<FleetCredentialMetadata, FleetCredentialError> {
        let provider = provider.trim().to_ascii_lowercase();
        let secrets = SecretJson(secrets);
        let key = self.vault_key()?;
        validate_provider_secret(&provider, &secrets.0, &config)?;
        if !matches!(
            provider.as_str(),
            "anthropic"
                | "openai"
                | "google"
                | "openrouter"
                | "amazon-bedrock"
                | "azure"
                | "google-vertex"
        ) {
            return Err(FleetCredentialError::UnsupportedBinding);
        }
        let (id, version, created_at) = if let Some(id) = credential_id {
            let current = self
                .store
                .fleet_credentials()
                .await?
                .into_iter()
                .find(|c| c.id == id)
                .ok_or(FleetCredentialError::UnsupportedBinding)?;
            if current.provider != provider {
                return Err(FleetCredentialError::UnsupportedBinding);
            }
            (
                id.to_owned(),
                current.config_version + 1,
                current.created_at,
            )
        } else {
            (uuid::Uuid::now_v7().to_string(), 1, now)
        };
        let aad = credential_aad(&id, &provider, version);
        let mut secret_json = serde_json::to_string(&secrets.0)
            .map_err(|_| FleetCredentialError::UnsupportedBinding)?;
        let sealed = seal::seal_credential(key, &aad, &secret_json);
        use secrecy::zeroize::Zeroize;
        secret_json.zeroize();
        let write = FleetCredentialWrite {
            id: id.clone(),
            provider: provider.clone(),
            config_version: version,
            status: "active".into(),
            config: config.clone(),
            sealed: sealed.sealed.into_bytes(),
            key_id: sealed.key_id,
            created_at,
            expires_at: None,
        };
        if !self
            .store
            .fleet_put_credential(&write, AUDIT_ACTOR_OWNER, now)
            .await?
        {
            return Err(FleetCredentialError::UnsupportedBinding);
        }
        Ok(FleetCredentialMetadata {
            id,
            provider,
            config_version: version,
            status: "active".into(),
            config,
            created_at,
            expires_at: None,
        })
    }

    pub async fn bind_api_key(
        &self,
        credential_id: &str,
        harness: &str,
        node_id: Option<FleetNodeId>,
    ) -> Result<bool, FleetCredentialError> {
        let provider_ok = self
            .store
            .fleet_credentials()
            .await?
            .into_iter()
            .find(|c| c.id == credential_id && c.status == "active")
            .is_some_and(|c| validate_provider_binding(&c.provider, harness, &c.config));
        if !valid_binding(harness) || !provider_ok {
            return Err(FleetCredentialError::UnsupportedBinding);
        }
        Ok(self
            .store
            .fleet_bind_credential(
                &FleetCredentialBinding {
                    credential_id: credential_id.into(),
                    harness: harness.into(),
                    node_id,
                },
                AUDIT_ACTOR_OWNER,
                self.clock.now(),
            )
            .await?)
    }

    pub async fn unbind_api_key(
        &self,
        credential_id: &str,
        harness: &str,
        node_id: Option<FleetNodeId>,
    ) -> Result<bool, FleetCredentialError> {
        if !valid_binding(harness) {
            return Err(FleetCredentialError::UnsupportedBinding);
        }
        Ok(self
            .store
            .fleet_unbind_credential(
                &FleetCredentialBinding {
                    credential_id: credential_id.into(),
                    harness: harness.into(),
                    node_id,
                },
                AUDIT_ACTOR_OWNER,
                self.clock.now(),
            )
            .await?)
    }

    /// Whether this run has a compatible credential binding the server can open. This reveals
    /// metadata only, so nodes can skip the vault request on ordinary runs. Without
    /// `AXL_SECRET_KEY` no binding counts: the run goes on the node's own sign-in instead of
    /// failing to fetch a key the server cannot open.
    pub async fn run_api_key_available(
        &self,
        run: &FleetRun,
        node: FleetNodeId,
    ) -> Result<bool, FleetCredentialError> {
        Ok(
            VaultBindings::usable(&*self.store, self.clock.now(), self.secret_key.as_ref())
                .await?
                .covers(node, &run.harness),
        )
    }

    /// Atomically consumes a live run's binding, then opens the value server-side. The HTTP
    /// route must first authenticate this run token and epoch; the store repeats node/epoch,
    /// scope and lease checks while marking the binding fetched.
    pub async fn fetch_run_api_key(
        &self,
        run: &FleetRun,
        node: FleetNodeId,
        epoch: i64,
    ) -> Result<Option<FleetRunSecret>, FleetCredentialError> {
        if !self.run_api_key_available(run, node).await? {
            return Ok(None);
        }
        let key = self.vault_key()?;
        let Some(row) = self
            .store
            .fleet_fetch_run_credential(FleetCredentialFetch {
                run: run.id,
                node,
                epoch,
                now: self.clock.now(),
            })
            .await?
        else {
            return Ok(None);
        };
        let aad = credential_aad(&row.credential_id, &row.provider, row.config_version);
        let sealed = String::from_utf8(row.sealed).map_err(|_| FleetCredentialError::CannotOpen)?;
        let plain = seal::open_credential(key, &aad, &sealed, &row.key_id)
            .map_err(|_| FleetCredentialError::CannotOpen)?;
        let secrets = SecretJson(
            serde_json::from_str(plain.expose_secret())
                .map_err(|_| FleetCredentialError::CannotOpen)?,
        );
        let delivery = deliver(&row.provider, &run.harness, &secrets.0, &row.config)?;
        Ok(Some(FleetRunSecret {
            provider: row.provider,
            env: delivery.env,
            files: delivery.files,
        }))
    }
}

fn valid_binding(harness: &str) -> bool {
    crate::shared::fleet::HARNESSES.contains(&harness)
}

fn validate_provider_binding(provider: &str, harness: &str, config: &serde_json::Value) -> bool {
    match (provider, harness) {
        ("anthropic", "claude-code") | ("openai", "codex") | ("openrouter", "claude-code") => true,
        ("amazon-bedrock", "claude-code") => config["region"].as_str().is_some_and(valid_region),
        ("azure", "claude-code") => valid_azure(config),
        ("google-vertex", "claude-code") => {
            config["project"].as_str().is_some_and(valid_word)
                && config["region"].as_str().is_some_and(valid_region)
        }
        _ => false,
    }
}

fn validate_provider_secret(
    provider: &str,
    secrets: &serde_json::Value,
    config: &serde_json::Value,
) -> Result<(), FleetCredentialError> {
    let valid = match provider {
        "anthropic" | "openai" | "openrouter" => nonempty_secret(secrets, "api_key"),
        "amazon-bedrock" => nonempty_secret(secrets, "bearer_token"),
        "azure" => nonempty_secret(secrets, "api_key"),
        "google-vertex" => nonempty_secret(secrets, "service_account_json"),
        _ => false,
    };
    let config_valid = match provider {
        "amazon-bedrock" => config["region"].as_str().is_some_and(valid_region),
        "azure" => valid_azure(config),
        "google-vertex" => {
            config["project"].as_str().is_some_and(valid_word)
                && config["region"].as_str().is_some_and(valid_region)
        }
        _ => true,
    };
    let secret_field = match provider {
        "anthropic" | "openai" | "openrouter" | "azure" => "api_key",
        "amazon-bedrock" => "bearer_token",
        "google-vertex" => "service_account_json",
        _ => return Err(FleetCredentialError::UnsupportedBinding),
    };
    let only_secret_field = secrets
        .as_object()
        .is_some_and(|m| m.len() == 1 && m.contains_key(secret_field));
    let config_keys_ok = config.as_object().is_some_and(|m| {
        m.keys().all(|key| match provider {
            "anthropic" | "openai" | "openrouter" => false,
            "amazon-bedrock" => key == "region",
            "azure" => key == "resource",
            "google-vertex" => matches!(key.as_str(), "project" | "region"),
            _ => false,
        })
    });
    let service_json_ok = provider != "google-vertex"
        || secrets[secret_field]
            .as_str()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
            .is_some_and(|v| v.is_object() && v["type"].as_str() == Some("service_account"));
    if valid && only_secret_field && service_json_ok && config_keys_ok && config_valid {
        Ok(())
    } else {
        Err(FleetCredentialError::UnsupportedBinding)
    }
}

fn nonempty_secret(secrets: &serde_json::Value, key: &str) -> bool {
    secrets[key].as_str().is_some_and(|s| !s.trim().is_empty())
}

fn zeroize_value(value: &mut serde_json::Value) {
    use secrecy::zeroize::Zeroize;
    match value {
        serde_json::Value::String(s) => s.zeroize(),
        serde_json::Value::Array(items) => items.iter_mut().for_each(zeroize_value),
        serde_json::Value::Object(fields) => fields.values_mut().for_each(zeroize_value),
        _ => {}
    }
}
fn valid_word(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}
fn valid_region(s: &str) -> bool {
    valid_word(s) && s.contains('-')
}
fn valid_azure(config: &serde_json::Value) -> bool {
    config["resource"].as_str().is_some_and(valid_word)
}

fn deliver(
    provider: &str,
    harness: &str,
    secrets: &serde_json::Value,
    config: &serde_json::Value,
) -> Result<DeliveredProviderCredential, FleetCredentialError> {
    use crate::shared::fleet::RunCredentialFile;
    if !validate_provider_binding(provider, harness, config) {
        return Err(FleetCredentialError::UnsupportedBinding);
    }
    let env = match (provider, harness) {
        ("anthropic", "claude-code") => vec![(
            "ANTHROPIC_API_KEY".into(),
            secrets["api_key"].as_str().unwrap_or_default().into(),
        )],
        ("openai", "codex") => vec![(
            "OPENAI_API_KEY".into(),
            secrets["api_key"].as_str().unwrap_or_default().into(),
        )],
        ("openrouter", "claude-code") => vec![
            (
                "ANTHROPIC_BASE_URL".into(),
                "https://openrouter.ai/api".into(),
            ),
            (
                "ANTHROPIC_AUTH_TOKEN".into(),
                secrets["api_key"].as_str().unwrap_or_default().into(),
            ),
        ],
        ("amazon-bedrock", "claude-code") => vec![
            ("CLAUDE_CODE_USE_BEDROCK".into(), "1".into()),
            (
                "AWS_REGION".into(),
                config["region"].as_str().unwrap_or_default().into(),
            ),
            (
                "AWS_BEARER_TOKEN_BEDROCK".into(),
                secrets["bearer_token"].as_str().unwrap_or_default().into(),
            ),
        ],
        ("azure", "claude-code") => vec![
            ("CLAUDE_CODE_USE_FOUNDRY".into(), "1".into()),
            (
                "ANTHROPIC_FOUNDRY_RESOURCE".into(),
                config["resource"].as_str().unwrap_or_default().into(),
            ),
            (
                "ANTHROPIC_FOUNDRY_API_KEY".into(),
                secrets["api_key"].as_str().unwrap_or_default().into(),
            ),
        ],
        ("google-vertex", "claude-code") => vec![
            ("CLAUDE_CODE_USE_VERTEX".into(), "1".into()),
            (
                "ANTHROPIC_VERTEX_PROJECT_ID".into(),
                config["project"].as_str().unwrap_or_default().into(),
            ),
            (
                "CLOUD_ML_REGION".into(),
                config["region"].as_str().unwrap_or_default().into(),
            ),
        ],
        _ => return Err(FleetCredentialError::UnsupportedBinding),
    };
    let files = if provider == "google-vertex" {
        vec![RunCredentialFile {
            env_name: "GOOGLE_APPLICATION_CREDENTIALS".into(),
            file_name: "vertex-service-account.json".into(),
            contents: secrets["service_account_json"]
                .as_str()
                .unwrap_or_default()
                .into(),
        }]
    } else {
        Vec::new()
    };
    Ok(DeliveredProviderCredential { env, files })
}

fn credential_aad(id: &str, provider: &str, version: i64) -> Vec<u8> {
    format!("axl/fleet-credential/v1|{id}|{provider}|{version}").into_bytes()
}
