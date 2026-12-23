//! The server half of the one capability check: which evidence Axle holds for the
//! credential that would serve a repository, judged by `shared::github_capability`. No
//! lookup here calls GitHub: an App by its installation's stored grants, a stored token by
//! its stored check, an env token not at all (`Unknown`). Only a user-started check adds one
//! `GET /repos` (`GithubClient::capability_probed`).

use super::credentials::{CredentialError, CredentialSource, TokenPurpose};
use super::resolver::CredentialResolver;
use crate::delivery::links::RepoRef;
use crate::shared::forge::RepoCheck;
use crate::shared::github_capability::{
    Capability, CredentialKind, Verdict, from_grants, from_token_check, needed,
};

pub use crate::shared::github_capability as shared;

/// The verdicts for one credential: its kind, and one verdict per capability asked about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Judged {
    pub source: CredentialSource,
    pub kind: CredentialKind,
    pub verdicts: Vec<(Capability, Verdict)>,
    /// Why the evidence is incomplete: a stored token's check that ended early.
    pub problem: Option<String>,
    /// Every refusal a stored token's check recorded, asked about or not.
    pub refused: Vec<String>,
}

impl Judged {
    /// The verdict for `cap`, `Unknown` when it was not asked about.
    pub fn verdict(&self, cap: Capability) -> Verdict {
        self.verdicts
            .iter()
            .find(|(c, _)| *c == cap)
            .map(|(_, v)| v.clone())
            .unwrap_or_else(|| Verdict::Unknown {
                what: cap.words(),
                why: "not asked".into(),
            })
    }
}

/// The kind a credential source names, without its secret.
pub fn source_kind(source: &CredentialSource) -> CredentialKind {
    match source {
        CredentialSource::App { .. } => CredentialKind::App,
        _ => CredentialKind::Token,
    }
}

fn caps_for(
    caps: Option<&[Capability]>,
    purpose: TokenPurpose,
    kind: CredentialKind,
) -> Vec<Capability> {
    caps.map(<[Capability]>::to_vec)
        .unwrap_or_else(|| needed(purpose == TokenPurpose::Merge, kind))
}

fn all(
    caps: Vec<Capability>,
    verdict: impl Fn(Capability) -> Verdict,
) -> Vec<(Capability, Verdict)> {
    caps.into_iter().map(|c| (c, verdict(c))).collect()
}

/// A credential whose permissions Axle has not recorded: every verdict `Unknown`.
pub fn unrecorded(
    source: &CredentialSource,
    purpose: TokenPurpose,
    caps: Option<&[Capability]>,
) -> Judged {
    unrecorded_as(source, source_kind(source), purpose, caps)
}

fn unrecorded_as(
    source: &CredentialSource,
    kind: CredentialKind,
    purpose: TokenPurpose,
    caps: Option<&[Capability]>,
) -> Judged {
    let why = match source {
        CredentialSource::Env { var } => {
            format!("{var} is not checked; store the token with axl github token to check it")
        }
        other => format!("{}'s permissions are not recorded", other.describe()),
    };
    Judged {
        source: source.clone(),
        problem: None,
        refused: Vec::new(),
        kind,
        verdicts: all(caps_for(caps, purpose, kind), |c| Verdict::Unknown {
            what: c.words(),
            why: why.clone(),
        }),
    }
}

impl CredentialResolver {
    /// `GithubCredentials::capabilities` for the resolver: one arm per kind, no GitHub call.
    pub(super) async fn judge(
        &self,
        repo: &RepoRef,
        purpose: TokenPurpose,
        caps: Option<&[Capability]>,
    ) -> Result<Option<Judged>, CredentialError> {
        use super::credentials::GithubCredentials;
        let Some(source) = self.source_for(repo, purpose).await? else {
            return Ok(None);
        };
        let path = repo.to_string();
        Ok(Some(match &source {
            CredentialSource::App { .. } => match self.app_grants(repo, purpose).await? {
                Some((account, grants)) => Judged {
                    kind: CredentialKind::App,
                    verdicts: all(caps_for(caps, purpose, CredentialKind::App), |c| {
                        from_grants(&grants, c, &account, &path)
                    }),
                    source,
                    problem: None,
                    refused: Vec::new(),
                },
                None => unrecorded(&source, purpose, caps),
            },
            CredentialSource::StoredPat { .. } => {
                let permissions = self
                    .stored_pat(purpose)
                    .await?
                    .and_then(|row| row.info.permissions);
                let kind = permissions
                    .as_ref()
                    .and_then(|p| p.get("kind"))
                    .and_then(|k| k.as_str())
                    .map_or(CredentialKind::Token, CredentialKind::parse);
                let check = permissions
                    .as_ref()
                    .and_then(|p| p.get("repos"))
                    .and_then(|r| serde_json::from_value::<Vec<RepoCheck>>(r.clone()).ok())
                    .and_then(|checks| checks.into_iter().find(|c| c.repo == path));
                Judged {
                    kind,
                    verdicts: all(caps_for(caps, purpose, kind), |c| {
                        from_token_check(check.as_ref(), kind, c, &path)
                    }),
                    problem: check.as_ref().and_then(|c| c.error.clone()),
                    refused: check
                        .as_ref()
                        .map(|c| c.missing.clone())
                        .unwrap_or_default(),
                    source,
                }
            }
            CredentialSource::Env { .. } => {
                let env = self.env_tokens();
                let token = match purpose {
                    TokenPurpose::Read => env.read.as_ref(),
                    TokenPurpose::Merge => env.merge.as_ref(),
                };
                let kind = token.map_or(CredentialKind::Token, |t| {
                    CredentialKind::from_token(t.expose())
                });
                unrecorded_as(&source, kind, purpose, caps)
            }
            CredentialSource::Static => unrecorded(&source, purpose, caps),
        }))
    }
}
