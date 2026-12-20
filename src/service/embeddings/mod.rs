//! Embeddings for the knowledge store (step 5): off unless the owner picks a provider
//! (`knowledge.embeddings_*` settings) and stores its key, so keyword search stays the
//! default and the fallback. Nothing is installed or downloaded.
//!
//! - [`Provider`] is the seam: embed a batch of texts, and a probe that also says the
//!   dimension. Day one: any OpenAI-compatible `/v1/embeddings` ([`openai`]) and AWS Bedrock
//!   with access keys ([`bedrock`], SigV4 in [`sigv4`]). [`Credential`] is the auth shape a
//!   later IAM role, Azure Foundry, GCP or Voyage provider extends.
//! - The key is sealed with `AXL_SECRET_KEY` in `forge_credentials` (forge [`FORGE`], host the
//!   provider), set and revoked by the owner only (`/v1/admin/findings/embeddings/…`). It is
//!   never answered, logged or put in an event; provider errors carry the HTTP status only.
//! - [`EmbedJob`] runs on workers, per scope: it embeds notes that are new, folded or from
//!   another model, in batches, each vector tagged `<provider>:<model>` (the store records
//!   its dimension). A failure backs off, doubling up to [`MAX_BACKOFF`].
//! - Its state is the `github_health` row [`HEALTH_SCOPE`], so every process (the web one
//!   too) reads "unreachable since …"; `knowledge_list` skips the provider while it backs off
//!   and falls back to keywords on any error or after [`QUERY_TIMEOUT`].

pub mod bedrock;
pub mod openai;
pub mod sigv4;

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use secrecy::{ExposeSecret, SecretString};
use time::OffsetDateTime;

use crate::delivery::seal::{self, SecretKey};
use crate::domain::{GithubHealth, HealthState};
use crate::embed::{Job, JobContext, JobError};
use crate::settings::Effective;
use crate::store::{
    ClusterLock, CredentialPurpose, FindingEmbedding, FindingEmbeddingWrite, ForgeCredentialKind,
    ForgeCredentialStatus, NewForgeCredential, Store, StoreError,
};

/// `knowledge.embeddings_provider`'s choices.
pub const PROVIDERS: &[&str] = &["off", "openai", "bedrock"];
/// The `forge_credentials.forge` embeddings keys are stored under (host: the provider).
pub const FORGE: &str = "embeddings";
/// The `github_health` row that holds the provider's state.
pub const HEALTH_SCOPE: &str = "findings-embeddings";
/// How often the job looks for notes to embed.
pub const JOB_EVERY: Duration = Duration::from_secs(30);
/// Notes per provider call, and calls per job run.
pub const BATCH: u32 = 32;
const BATCHES_PER_RUN: usize = 4;
/// How often an idle job checks that a healthy provider still answers.
const PROBE_EVERY: time::Duration = time::Duration::minutes(5);
/// The longest a failing provider is left alone.
pub const MAX_BACKOFF: time::Duration = time::Duration::minutes(30);
/// How long `knowledge_list` waits for a query's vector before it ranks by keyword alone.
pub const QUERY_TIMEOUT: Duration = Duration::from_secs(3);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Which service embeds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    /// `POST {endpoint}/v1/embeddings` with a bearer key: OpenAI, OpenRouter, TEI.
    OpenAi,
    /// Bedrock InvokeModel (Titan or Cohere embed models) with access keys.
    Bedrock,
}

impl ProviderKind {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "openai" => Some(Self::OpenAi),
            "bedrock" => Some(Self::Bedrock),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Bedrock => "bedrock",
        }
    }
}

/// The non-secret settings of the chosen provider, `auto` resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub provider: ProviderKind,
    /// Base URL, no trailing `/`.
    pub endpoint: String,
    pub model: String,
    pub region: String,
}

impl Config {
    /// The provider the settings name; `None` when it is `off`.
    pub fn from_settings(e: &Effective) -> Option<Self> {
        let text = |k: &str| {
            e.get(k)
                .and_then(|s| s.value.as_str())
                .unwrap_or("auto")
                .trim()
                .to_string()
        };
        let provider = ProviderKind::parse(&text("knowledge.embeddings_provider"))?;
        let region = text("knowledge.embeddings_region");
        let endpoint = match (text("knowledge.embeddings_endpoint"), provider) {
            (e, _) if e != "auto" => e.trim_end_matches('/').to_string(),
            (_, ProviderKind::OpenAi) => "https://api.openai.com".to_string(),
            (_, ProviderKind::Bedrock) => format!("https://bedrock-runtime.{region}.amazonaws.com"),
        };
        let model = match (text("knowledge.embeddings_model"), provider) {
            (m, _) if m != "auto" => m,
            (_, ProviderKind::OpenAi) => "text-embedding-3-small".to_string(),
            (_, ProviderKind::Bedrock) => "amazon.titan-embed-text-v2:0".to_string(),
        };
        Some(Self {
            provider,
            endpoint,
            model,
            region,
        })
    }

    /// What vectors are tagged with: another provider or model re-embeds every note.
    pub fn model_tag(&self) -> String {
        format!("{}:{}", self.provider.as_str(), self.model)
    }
}

/// How a provider authenticates. Later shapes (an IAM role, Azure or GCP credentials, a
/// Voyage key) are further variants.
#[derive(Clone)]
pub enum Credential {
    Bearer(SecretString),
    AwsKeys {
        access_key_id: String,
        secret: SecretString,
    },
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bearer(_) => f.write_str("Bearer(***)"),
            Self::AwsKeys { access_key_id, .. } => {
                write!(f, "AwsKeys({access_key_id}, ***)")
            }
        }
    }
}

/// What a text is embedded for (Cohere embeds a search query apart from a document).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    Document,
    Query,
}

/// Why embedding failed. Never holds a key or a response body.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EmbedError {
    /// Not configured: no stored key, or no `AXL_SECRET_KEY` to open it.
    #[error("{0}")]
    Missing(String),
    /// The service refused the caller (HTTP 401, 403, 404: a bad key or model).
    #[error("{0}")]
    Rejected(String),
    /// The service refused these texts (any other 4xx: too long, say).
    #[error("{0}")]
    BadInput(String),
    /// No answer, a 5xx, or an answer that is not the vectors asked for.
    #[error("{0}")]
    Unreachable(String),
}

impl EmbedError {
    fn health(&self) -> HealthState {
        match self {
            Self::Missing(_) => HealthState::Missing,
            Self::Rejected(_) | Self::BadInput(_) => HealthState::Rejected,
            Self::Unreachable(_) => HealthState::Unreachable,
        }
    }

    /// From a failed send or a non-success status, without the body.
    pub(crate) fn http(what: &str, status: Option<reqwest::StatusCode>) -> Self {
        match status {
            // A rate limit or a timeout passes; any other 4xx is a refusal.
            Some(s) if s.as_u16() == 429 || s.as_u16() == 408 => {
                Self::Unreachable(format!("{what} answered {s}"))
            }
            Some(s) if matches!(s.as_u16(), 401 | 403 | 404) => {
                Self::Rejected(format!("{what} answered {s}"))
            }
            Some(s) if s.is_client_error() => Self::BadInput(format!("{what} answered {s}")),
            Some(s) => Self::Unreachable(format!("{what} answered {s}")),
            None => Self::Unreachable(format!("{what} did not answer")),
        }
    }
}

/// The seam every embeddings service implements.
#[async_trait::async_trait]
pub trait Provider: Send + Sync {
    /// One vector per text, in order, all of one dimension.
    async fn embed(&self, texts: &[String], purpose: Purpose) -> Result<Vec<Vec<f32>>, EmbedError>;

    /// Whether the service answers, and its vectors' dimension.
    async fn probe(&self) -> Result<usize, EmbedError> {
        let v = self
            .embed(&["axle health probe".to_string()], Purpose::Query)
            .await?;
        Ok(v.first().map_or(0, Vec::len))
    }
}

/// The one HTTP client providers share.
pub(crate) fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .expect("the HTTP client builds")
    })
}

/// Checks a provider's answer: `n` vectors, one dimension, finite, not empty.
pub(crate) fn checked(v: Vec<Vec<f32>>, n: usize) -> Result<Vec<Vec<f32>>, EmbedError> {
    let dim = v.first().map_or(0, Vec::len);
    if v.len() != n
        || dim == 0
        || v.iter()
            .any(|x| x.len() != dim || x.iter().any(|f| !f.is_finite()))
    {
        return Err(EmbedError::Unreachable(format!(
            "the answer held {} vectors for {n} texts, or mixed dimensions",
            v.len()
        )));
    }
    Ok(v)
}

fn aad(provider: ProviderKind) -> Vec<u8> {
    seal::credential_aad(
        FORGE,
        provider.as_str(),
        ForgeCredentialKind::Pat,
        CredentialPurpose::Read,
    )
}

/// What the owner stores for a provider.
pub enum KeyInput {
    ApiKey(String),
    AwsKeys {
        access_key_id: String,
        secret_access_key: String,
    },
}

impl std::fmt::Debug for KeyInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("KeyInput(***)")
    }
}

/// Why a key was not stored.
#[derive(Debug, thiserror::Error)]
pub enum KeyError {
    #[error("AXL_SECRET_KEY is not set, so the server cannot seal the key")]
    NoSecretKey,
    #[error("{0}")]
    Invalid(&'static str),
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// Seals and stores `provider`'s key, replacing the current one, and clears the provider's
/// backoff so the job tries it at its next run.
pub async fn store_key(
    store: &dyn Store,
    secret_key: Option<&SecretKey>,
    provider: ProviderKind,
    key: KeyInput,
    now: OffsetDateTime,
) -> Result<(), KeyError> {
    let secret_key = secret_key.ok_or(KeyError::NoSecretKey)?;
    let plain = match (provider, key) {
        (ProviderKind::OpenAi, KeyInput::ApiKey(k)) => k.trim().to_string(),
        (
            ProviderKind::Bedrock,
            KeyInput::AwsKeys {
                access_key_id,
                secret_access_key,
            },
        ) => format!("{}:{}", access_key_id.trim(), secret_access_key.trim()),
        (ProviderKind::OpenAi, _) => return Err(KeyError::Invalid("openai takes api_key")),
        (ProviderKind::Bedrock, _) => {
            return Err(KeyError::Invalid(
                "bedrock takes access_key_id and secret_access_key",
            ));
        }
    };
    if plain.is_empty()
        || plain.starts_with(':')
        || plain.ends_with(':')
        || plain.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(KeyError::Invalid("the key is empty or holds spaces"));
    }
    let sealed = seal::seal_credential(secret_key, &aad(provider), &plain);
    store
        .put_forge_credential(&NewForgeCredential {
            forge: FORGE,
            host: provider.as_str(),
            kind: ForgeCredentialKind::Pat,
            purpose: CredentialPurpose::Read,
            sealed: &sealed.sealed,
            key_id: &sealed.key_id,
            last4: None,
            account_login: None,
            permissions: None,
            expires_at: None,
            created_by: "owner",
            now,
        })
        .await?;
    store
        .set_github_health(HEALTH_SCOPE, HealthState::Missing, None, now)
        .await?;
    Ok(())
}

/// Revokes `provider`'s stored key; `false` when none was stored.
pub async fn revoke_key(
    store: &dyn Store,
    provider: ProviderKind,
    now: OffsetDateTime,
) -> Result<bool, StoreError> {
    let Some(row) = store
        .forge_credential_sealed(
            FORGE,
            provider.as_str(),
            ForgeCredentialKind::Pat,
            CredentialPurpose::Read,
        )
        .await?
    else {
        return Ok(false);
    };
    store
        .set_forge_credential_status(row.info.id, ForgeCredentialStatus::Revoked, None, now)
        .await
}

/// `provider`'s stored key, opened.
async fn credential(
    store: &dyn Store,
    secret_key: Option<&SecretKey>,
    provider: ProviderKind,
) -> Result<Credential, EmbedError> {
    let row = store
        .forge_credential_sealed(
            FORGE,
            provider.as_str(),
            ForgeCredentialKind::Pat,
            CredentialPurpose::Read,
        )
        .await
        .map_err(|e| EmbedError::Unreachable(format!("the store: {e}")))?;
    let Some(row) = row else {
        return if provider == ProviderKind::OpenAi {
            Ok(Credential::Bearer(SecretString::from(String::new())))
        } else {
            Err(EmbedError::Missing("no key stored".into()))
        };
    };
    let key = secret_key.ok_or_else(|| {
        EmbedError::Missing("a key is stored but AXL_SECRET_KEY is not set".into())
    })?;
    let plain = seal::open_credential(key, &aad(provider), &row.sealed, &row.info.key_id)
        .map_err(|e| EmbedError::Missing(format!("the stored key: {e}")))?;
    Ok(match provider {
        ProviderKind::OpenAi => Credential::Bearer(plain),
        ProviderKind::Bedrock => {
            let (id, secret) = plain
                .expose_secret()
                .split_once(':')
                .ok_or_else(|| EmbedError::Missing("the stored key: not id:secret".into()))?;
            Credential::AwsKeys {
                access_key_id: id.to_string(),
                secret: SecretString::from(secret.to_string()),
            }
        }
    })
}

/// The provider `config` names, with its stored key.
pub async fn provider(
    store: &dyn Store,
    secret_key: Option<&SecretKey>,
    config: &Config,
) -> Result<Arc<dyn Provider>, EmbedError> {
    let cred = credential(store, secret_key, config.provider).await?;
    Ok(match (config.provider, cred) {
        (ProviderKind::OpenAi, Credential::Bearer(key)) => {
            let key = (!key.expose_secret().is_empty()).then_some(key);
            Arc::new(openai::OpenAi::new(config, key))
        }
        (
            ProviderKind::Bedrock,
            Credential::AwsKeys {
                access_key_id,
                secret,
            },
        ) => Arc::new(bedrock::Bedrock::new(config, access_key_id, secret)?),
        _ => return Err(EmbedError::Missing("the stored key does not fit".into())),
    })
}

/// The text a note is embedded from.
pub fn note_text(title: &str, body: &str) -> String {
    if body.is_empty() {
        title.to_string()
    } else {
        format!("{title}\n\n{body}")
    }
}

/// What a stored note is embedded from: its title and body; a doc's body only up to the
/// note limit ([`crate::service::knowledge::BODY_MAX`] characters), so no provider sees
/// more than a note's size. Keyword search still reads all of it.
pub fn embed_text(n: &crate::store::Finding) -> String {
    if n.kind == crate::store::FindingKind::Doc {
        let opening: String = n
            .body
            .chars()
            .take(crate::service::knowledge::BODY_MAX)
            .collect();
        return note_text(&n.title, &opening);
    }
    note_text(&n.title, &n.body)
}

/// The provider's health row, if any.
pub async fn health(store: &dyn Store) -> Option<GithubHealth> {
    store
        .github_health()
        .await
        .ok()?
        .into_iter()
        .find(|h| h.scope == HEALTH_SCOPE)
}

/// Whether a failing provider is still being left alone at `now`.
fn backing_off(h: Option<&GithubHealth>, now: OffsetDateTime) -> bool {
    h.is_some_and(|h| h.state != HealthState::Ok && h.until.is_some_and(|u| u > now))
}

/// Records a run's outcome; a failure backs off for as long as it has lasted (30 s at
/// least, [`MAX_BACKOFF`] at most). Says so on stderr when the state changes.
async fn record(
    store: &dyn Store,
    before: Option<&GithubHealth>,
    outcome: Result<(), &EmbedError>,
    now: OffsetDateTime,
) {
    let (state, until) = match outcome {
        Ok(()) => (HealthState::Ok, None),
        Err(e) => {
            let since = before
                .filter(|h| h.state == e.health())
                .map_or(now, |h| h.since);
            let wait = (now - since).clamp(time::Duration::seconds(30), MAX_BACKOFF);
            (e.health(), Some(now + wait))
        }
    };
    match store
        .set_github_health(HEALTH_SCOPE, state, until, now)
        .await
    {
        Ok(true) => match outcome {
            Ok(()) => eprintln!("axl: findings embeddings: on"),
            Err(e) => eprintln!("axl: findings embeddings: {}: {e}", state.as_str()),
        },
        Ok(false) => {}
        Err(e) => eprintln!("axl: findings embeddings: recording health: {e}"),
    }
}

/// Stores `vector` for `note` under `tag` (an empty one marks a note the provider refuses:
/// it is matched by keyword until its text changes).
async fn write(
    store: &dyn Store,
    note: &crate::store::Finding,
    tag: &str,
    vector: &[f32],
) -> Result<(), StoreError> {
    store
        .set_finding_embedding(&FindingEmbeddingWrite {
            id: note.id,
            model: tag,
            vector,
            title: &note.title,
            body: &note.body,
        })
        .await
        .map(|_| ())
}

/// One pass of the job over a scope's store, under the scope's cluster lock so worker
/// replicas never pay twice for a note: embeds up to [`BATCHES_PER_RUN`] batches of notes
/// that need it; with none, probes the provider when it was last seen failing or not for
/// [`PROBE_EVERY`]. A batch the provider refuses while it answers a probe is embedded one
/// note at a time, and a note refused alone gets an empty vector, so it cannot hold up the
/// rest.
pub async fn embed_pending(
    store: &dyn Store,
    secret_key: Option<&SecretKey>,
    now: OffsetDateTime,
) -> Result<(), StoreError> {
    let settings = crate::service::settings::effective(store, None).await?;
    let Some(config) = Config::from_settings(&settings) else {
        return Ok(());
    };
    let _pass = match store
        .cluster_lock(ClusterLock::FindingsEmbeddings, &["pass".to_string()])
        .await
    {
        Ok(g) => g,
        // Another replica's pass held it throughout: it did this work.
        Err(StoreError::LockTimedOut) => return Ok(()),
        // Every lock connection busy with other scopes' passes, or the database is away:
        // the next run tries again.
        Err(e) => {
            eprintln!("axl: findings embeddings: no pass lock: {e}");
            return Ok(());
        }
    };
    let before = health(store).await;
    if backing_off(before.as_ref(), now) {
        return Ok(());
    }
    let provider = match provider(store, secret_key, &config).await {
        Ok(p) => p,
        Err(e) => {
            record(store, before.as_ref(), Err(&e), now).await;
            return Ok(());
        }
    };
    let tag = config.model_tag();
    for i in 0..BATCHES_PER_RUN {
        let notes = store.list_findings_needing_embedding(&tag, BATCH).await?;
        if notes.is_empty() {
            let due = before.as_ref().is_none_or(|h| {
                h.state != HealthState::Ok || h.last_ok_at.is_none_or(|t| t + PROBE_EVERY <= now)
            });
            if i == 0 && due {
                let probed = provider.probe().await.map(|_| ());
                record(store, before.as_ref(), probed.as_ref().map(|_| ()), now).await;
            }
            return Ok(());
        }
        let texts: Vec<String> = notes.iter().map(embed_text).collect();
        match provider.embed(&texts, Purpose::Document).await {
            Ok(vectors) => {
                for (n, v) in notes.iter().zip(&vectors) {
                    write(store, n, &tag, v).await?;
                }
            }
            Err(EmbedError::BadInput(_)) => {
                // The provider answers a probe: one of these notes is what it refuses.
                if let Err(e) = provider.probe().await {
                    record(store, before.as_ref(), Err(&e), now).await;
                    return Ok(());
                }
                for (n, text) in notes.iter().zip(&texts) {
                    match provider
                        .embed(std::slice::from_ref(text), Purpose::Document)
                        .await
                    {
                        Ok(v) => write(store, n, &tag, &v[0]).await?,
                        Err(EmbedError::BadInput(_)) => write(store, n, &tag, &[]).await?,
                        Err(e) => {
                            record(store, before.as_ref(), Err(&e), now).await;
                            return Ok(());
                        }
                    }
                }
            }
            Err(e) => {
                record(store, before.as_ref(), Err(&e), now).await;
                return Ok(());
            }
        }
        record(store, before.as_ref(), Ok(()), now).await;
        if notes.len() < BATCH as usize {
            return Ok(());
        }
    }
    Ok(())
}

/// The vector of a `knowledge_list` query, or `None` (keyword search) when embeddings are off,
/// the provider backs off, fails or takes longer than [`QUERY_TIMEOUT`]. A failure is
/// recorded, so the next queries skip the provider while it backs off.
pub async fn query_embedding(
    store: &dyn Store,
    secret_key: Option<&SecretKey>,
    query: &str,
    now: OffsetDateTime,
) -> Option<FindingEmbedding> {
    let settings = crate::service::settings::effective(store, None)
        .await
        .ok()?;
    let config = Config::from_settings(&settings)?;
    let before = health(store).await;
    if backing_off(before.as_ref(), now) {
        return None;
    }
    let texts = [query.to_string()];
    let answer = match provider(store, secret_key, &config).await {
        Ok(p) => match tokio::time::timeout(QUERY_TIMEOUT, p.embed(&texts, Purpose::Query)).await {
            Ok(a) => a,
            // Slow is not down: the job, with its longer timeout, may still get answers.
            Err(_) => return None,
        },
        Err(e) => Err(e),
    };
    match answer {
        Ok(v) => Some(FindingEmbedding {
            model: config.model_tag(),
            vector: v.into_iter().next()?,
        }),
        // A query the model refuses says nothing about the provider.
        Err(EmbedError::BadInput(_)) => None,
        Err(e) => {
            record(store, before.as_ref(), Err(&e), now).await;
            None
        }
    }
}

/// The Engine health page's line: `off`, `on (…)`, or `unreachable since …`.
pub async fn status_line(store: &dyn Store) -> String {
    let settings = crate::service::settings::effective_or_defaults(store, None).await;
    let Some(config) = Config::from_settings(&settings) else {
        return "off (keyword search)".into();
    };
    let tag = config.model_tag();
    let when = |t: OffsetDateTime| {
        t.format(time::macros::format_description!(
            "[year]-[month]-[day] [hour]:[minute] UTC"
        ))
        .unwrap_or_default()
    };
    match health(store).await {
        Some(h) if h.state == HealthState::Ok => format!("on ({tag})"),
        Some(h) if h.state == HealthState::Missing && h.until.is_none() => {
            format!("on ({tag}), not checked yet")
        }
        Some(h) if h.state == HealthState::Missing => {
            format!(
                "off: no usable key for {} since {}",
                config.provider.as_str(),
                when(h.since)
            )
        }
        Some(h) => format!(
            "{} since {} ({tag}); searching by keyword",
            if h.state == HealthState::Rejected {
                "rejected"
            } else {
                "unreachable"
            },
            when(h.since)
        ),
        None => format!("on ({tag}), not checked yet"),
    }
}

/// The per-scope worker job ([`embed_pending`] every [`JOB_EVERY`]).
pub(crate) struct EmbedJob;

#[async_trait::async_trait]
impl Job for EmbedJob {
    async fn run(&self, ctx: JobContext) -> Result<(), JobError> {
        let Some(scope) = ctx.scope else {
            return Ok(());
        };
        let s = &scope.state;
        embed_pending(&*s.store, s.config.secret_key.as_ref(), s.clock.now()).await?;
        Ok(())
    }
}

/// Cosine similarity; `None` when the dimensions differ or a vector is zero.
pub fn cosine(a: &[f32], b: &[f32]) -> Option<f32> {
    if a.len() != b.len() || a.is_empty() {
        return None;
    }
    let (mut dot, mut na, mut nb) = (0f64, 0f64, 0f64);
    for (x, y) in a.iter().zip(b) {
        let (x, y) = (f64::from(*x), f64::from(*y));
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    (na > 0.0 && nb > 0.0).then(|| (dot / (na.sqrt() * nb.sqrt())) as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cosine_of_parallel_and_orthogonal() {
        assert_eq!(cosine(&[1.0, 0.0], &[2.0, 0.0]), Some(1.0));
        assert_eq!(cosine(&[1.0, 0.0], &[0.0, 3.0]), Some(0.0));
        assert_eq!(cosine(&[1.0], &[1.0, 0.0]), None);
        assert_eq!(cosine(&[0.0], &[1.0]), None);
    }

    #[test]
    fn auto_resolves_per_provider() {
        let mut e = Effective::defaults();
        assert_eq!(Config::from_settings(&e), None);
        let rows = |p: &str| {
            vec![crate::settings::StoredSetting {
                key: "knowledge.embeddings_provider".into(),
                value: serde_json::json!(p),
                updated_at: OffsetDateTime::UNIX_EPOCH,
                updated_by: "t".into(),
            }]
        };
        e = Effective::resolve(&rows("bedrock"), None);
        let c = Config::from_settings(&e).unwrap();
        assert_eq!(
            c.endpoint,
            "https://bedrock-runtime.us-east-1.amazonaws.com"
        );
        assert_eq!(c.model_tag(), "bedrock:amazon.titan-embed-text-v2:0");
        e = Effective::resolve(&rows("openai"), None);
        let c = Config::from_settings(&e).unwrap();
        assert_eq!(c.endpoint, "https://api.openai.com");
        assert_eq!(c.model_tag(), "openai:text-embedding-3-small");
    }

    #[test]
    fn debug_never_shows_a_key() {
        let c = Credential::AwsKeys {
            access_key_id: "AKID".into(),
            secret: SecretString::from("s3cr3t".to_string()),
        };
        assert!(!format!("{c:?}").contains("s3cr3t"));
        assert!(
            !format!(
                "{:?}",
                Credential::Bearer(SecretString::from("sk-x".to_string()))
            )
            .contains("sk-x")
        );
        assert!(!format!("{:?}", KeyInput::ApiKey("sk-x".into())).contains("sk-x"));
    }
}
