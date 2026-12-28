//! Projects, agents and sessions: first-contact resolution of a caller's identity.

use crate::clock::Clock;
use crate::domain::{Adoption, Agent, Project, ProjectId, Session, SessionId, TokenId};
use crate::store::{Store, StoreError};

/// What a caller presents (from the bridge or `X-Axl-*` headers plus its token).
#[derive(Debug, Clone)]
pub struct IdentityInput {
    pub project_key: Option<String>,
    /// The bridge's hash of the session's folder (`bridge::project::folder_hash`), when the
    /// project came from the folder rather than a pin. Anything not shaped like one is ignored.
    pub folder: Option<String>,
    pub host: String,
    pub harness: String,
    pub session: SessionId,
    pub token: TokenId,
}

/// The caller's identity, fully materialised.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub project: Option<Project>,
    pub agent: Agent,
    pub session: Session,
}

#[derive(Debug, thiserror::Error)]
pub enum IdentityError {
    #[error("missing {0}")]
    Missing(&'static str),
    /// A host, harness or project key outside the allowed charset or length. These values
    /// become labels inside peer-data frames, so they must not be able to forge one.
    #[error("invalid {field}: {reason}")]
    Invalid {
        field: &'static str,
        reason: &'static str,
    },
    #[error("session {session} already belongs to another agent")]
    SessionAgentMismatch { session: SessionId },
    /// A session is bound to the token that created it.
    #[error("session {session} was registered with a different token")]
    SessionTokenMismatch { session: SessionId },
    #[error(transparent)]
    Store(#[from] StoreError),
}

pub struct IdentityService;

impl IdentityService {
    /// Whether an enrolled token's machine has a registered session in `project`.
    /// Remote-backed Git projects have no local folder route, so session enrollment is the
    /// authorization proof for a sessionless client such as `axl check`.
    pub async fn machine_owns_project(
        store: &dyn Store,
        project: ProjectId,
        token: TokenId,
    ) -> Result<bool, StoreError> {
        let tokens = store.list_tokens().await?;
        let replaced: std::collections::HashMap<_, _> = tokens
            .iter()
            .filter_map(|t| t.replaced_by.map(|next| (t.id, next)))
            .collect();
        let machine = crate::store::machine_of(token, &replaced);
        Ok(store
            .list_sessions(Some(project))
            .await?
            .iter()
            .any(|(_, session)| crate::store::machine_of(session.token_id, &replaced) == machine))
    }

    /// Creates the project, agent and session on first contact; afterwards returns the
    /// existing rows. A blank or absent project key means "no home project".
    pub async fn resolve(
        store: &dyn Store,
        clock: &dyn Clock,
        input: IdentityInput,
    ) -> Result<Resolved, IdentityError> {
        let host = input.host.trim();
        let harness = input.harness.trim();
        if host.is_empty() {
            return Err(IdentityError::Missing("host"));
        }
        if harness.is_empty() {
            return Err(IdentityError::Missing("harness"));
        }
        check_label("host", host, NAME_MAX, false)?;
        check_label("harness", harness, NAME_MAX, false)?;
        let now = clock.now();
        // The project is found with the host the bridge sends, exactly as without renames, so
        // every alias recorded under that name (local folders, adoptions) keeps working. Only
        // the agent's identity follows a rename: a bridge started before its machine was
        // renamed still sends the old name, and this machine's alias (held by any token of
        // its family, so a re-login keeps it) maps it to the current one
        // (`docs/superpowers/specs/2026-11-29-machine-names-design.md`).
        let renamed = store.host_alias(input.token, host).await?;
        let agent_host = renamed.as_deref().unwrap_or(host);

        let key = input
            .project_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty());
        if let Some(key) = key {
            check_label("project key", key, PROJECT_KEY_MAX, true)?;
        }
        let folder = input
            .folder
            .as_deref()
            .map(str::trim)
            .filter(|f| crate::bridge::project::is_folder_hash(f));
        // A renamed machine's bridge that still sends the old name finds its local projects
        // under the name it was renamed to first (a rename leaves a folder alias there, see
        // `Store::rename_host`, and a reclaim copies adoptions' there, see
        // `Store::release_host`): once the owner gives the old name to another machine
        // (`Store::release_host`), the old name finds that machine's projects instead. Only a
        // route to this machine's own project counts: another machine's project at the same
        // path under the new name (its alias was skipped, see `follow_local_project`) does
        // not, and the old name is used as before.
        let project_host = match (renamed.as_deref(), folder) {
            (Some(to), Some(folder))
                if store.local_route_is_mine(to, folder, input.token).await? =>
            {
                to
            }
            _ => host,
        };
        let project = match (key, folder) {
            (None, _) => None,
            // A folder without a git remote: its own local project, found by folder.
            (Some(key), Some(folder)) if key.starts_with(LOCAL_PREFIX) => Some(
                store
                    .local_project(project_host, folder, key, &default_display_name(key), now)
                    .await?,
            ),
            // A folder that now has a remote but still has its local project: stay on the
            // local project and record the git key; only the human moves it (Projects page).
            (Some(key), Some(folder)) => {
                match store.find_local_project(project_host, folder).await? {
                    Some(local) => {
                        store.note_adoption(local.id, key).await?;
                        Some(
                            store
                                .get_project(local.id)
                                .await?
                                .ok_or(StoreError::NotFound("project"))?,
                        )
                    }
                    None => Some(
                        store
                            .upsert_project(key, &default_display_name(key), now)
                            .await?,
                    ),
                }
            }
            (Some(key), None) => Some(
                store
                    .upsert_project(key, &default_display_name(key), now)
                    .await?,
            ),
        };

        let mut project = project;
        let mut agent = store
            .upsert_agent(project.as_ref().map(|p| p.id), agent_host, harness, now)
            .await?;
        let session = store
            .create_session(input.session, agent.id, input.token, now)
            .await?;
        // A project merge can fold `agent` between the lookup and the insert; the store then
        // put the session on the survivor, whose identity this caller now is. The agent may
        // also have come from the identity cache after another process merged it: read it
        // again from the database before deciding.
        if session.agent_id != agent.id {
            store.forget_identity();
        }
        if session.agent_id != agent.id
            && let Some(canonical) = store.get_agent(agent.id).await?
            && canonical.id == session.agent_id
        {
            project = match canonical.project_id {
                Some(p) => store.get_project(p).await?,
                None => None,
            };
            agent = canonical;
        }
        if session.token_id != input.token {
            return Err(IdentityError::SessionTokenMismatch {
                session: session.id,
            });
        }
        if session.agent_id != agent.id {
            return Err(IdentityError::SessionAgentMismatch {
                session: session.id,
            });
        }
        Ok(Resolved {
            project,
            agent,
            session,
        })
    }

    /// The human's "Move tasks and history" action: moves local project `id` to the git key
    /// recorded for its folder (see `Store::adopt_project`). A display name still at its
    /// default follows the new key; a renamed one is kept.
    pub async fn adopt(
        store: &dyn Store,
        clock: &dyn Clock,
        id: ProjectId,
    ) -> Result<Adoption, StoreError> {
        let project = store
            .get_project(id)
            .await?
            .filter(|p| p.id == id)
            .ok_or(StoreError::NotFound("project"))?;
        let new_key = project
            .adopt_key
            .as_deref()
            .ok_or(StoreError::NotFound("project"))?;
        let name = if project.display_name == default_display_name(&project.key) {
            default_display_name(new_key)
        } else {
            project.display_name.clone()
        };
        store.adopt_project(id, &name, clock.now()).await
    }

    /// The human's "Move into another project…" action: merges local project `id` into
    /// the existing project `target` the way an adoption merges into an existing project
    /// (see `Store::move_project`). The target keeps its key and display name, as it does
    /// when an adoption merges into it. It is the manual path for a local project whose
    /// folder never recorded a git key (no adopt notice). `NotFound` when `id` is not a
    /// live local project, or `target` is not another live git project.
    pub async fn move_into(
        store: &dyn Store,
        clock: &dyn Clock,
        id: ProjectId,
        target: ProjectId,
    ) -> Result<Project, StoreError> {
        // A retired id reads as the project it was folded into: refuse it here rather
        // than move that one.
        store
            .get_project(id)
            .await?
            .filter(|p| p.id == id && p.local_host.is_some())
            .ok_or(StoreError::NotFound("project"))?;
        if target == id {
            return Err(StoreError::NotFound("target project"));
        }
        store.move_project(id, target, clock.now()).await
    }

    /// The project a caller in a folder belongs to, the way `resolve` finds it, but read-only:
    /// nothing is created or recorded. A local key (or a git key whose folder still has its
    /// local project) is found by `host` and `folder` first, then by the key itself. `None`
    /// when there is no such project yet, or no key.
    pub async fn find_project(
        store: &dyn Store,
        project_key: Option<&str>,
        folder: Option<&str>,
        host: &str,
    ) -> Result<Option<Project>, IdentityError> {
        let Some(key) = project_key.map(str::trim).filter(|k| !k.is_empty()) else {
            return Ok(None);
        };
        check_label("project key", key, PROJECT_KEY_MAX, true)?;
        let host = host.trim();
        check_label("host", host, NAME_MAX, false)?;
        let folder = folder
            .map(str::trim)
            .filter(|f| crate::bridge::project::is_folder_hash(f));
        if let Some(folder) = folder
            && !host.is_empty()
            && let Some(local) = store.find_local_project(host, folder).await?
        {
            return Ok(Some(local));
        }
        Ok(store.get_project_by_key(key).await?)
    }

    /// The identity of an already-registered session; `None` if the session is unknown.
    pub async fn load(store: &dyn Store, id: SessionId) -> Result<Option<Resolved>, IdentityError> {
        let Some(session) = store.get_session(id).await? else {
            return Ok(None);
        };
        let agent = store
            .get_agent(session.agent_id)
            .await?
            .ok_or(StoreError::NotFound("agent"))?;
        let project = match agent.project_id {
            Some(p) => Some(
                store
                    .get_project(p)
                    .await?
                    .ok_or(StoreError::NotFound("project"))?,
            ),
            None => None,
        };
        Ok(Some(Resolved {
            project,
            agent,
            session,
        }))
    }
}

pub use crate::shared::labels::{LOCAL_PREFIX, NAME_MAX, PROJECT_KEY_MAX};

/// [`crate::shared::labels::check_label`] as an [`IdentityError::Invalid`].
pub fn check_label(
    field: &'static str,
    value: &str,
    max: usize,
    slash: bool,
) -> Result<(), IdentityError> {
    crate::shared::labels::check_label(field, value, max, slash).map_err(|e| {
        IdentityError::Invalid {
            field: e.field,
            reason: e.reason,
        }
    })
}

/// The host and folder of a local project key: `local/mac/axl-saas` → `("mac", "axl-saas")`.
pub fn local_parts(key: &str) -> Option<(&str, &str)> {
    let (host, folder) = key.strip_prefix(LOCAL_PREFIX)?.split_once('/')?;
    (!host.is_empty() && !folder.is_empty() && !folder.contains('/')).then_some((host, folder))
}

/// The last two path segments of a project key: `github.com/acme/platform-infra` →
/// `acme/platform-infra`; for a local key, the folder: `local/mac/axl-saas` → `axl-saas`.
pub fn default_display_name(key: &str) -> String {
    if let Some((_, folder)) = local_parts(key) {
        return folder.to_string();
    }
    let segments: Vec<&str> = key.split('/').filter(|s| !s.is_empty()).collect();
    match segments.as_slice() {
        [] => key.to_string(),
        [only] => (*only).to_string(),
        [.., owner, repo] => format!("{owner}/{repo}"),
    }
}

#[cfg(test)]
mod tests {
    use super::{IdentityError, NAME_MAX, check_label, default_display_name};

    #[test]
    fn labels_are_restricted_to_a_safe_charset() {
        assert!(check_label("host", "mac-mini.local", NAME_MAX, false).is_ok());
        assert!(check_label("project key", "github.com/a/b", 200, true).is_ok());
        for bad in ["a b", "x]y", "a/b", "(info)", "é", "a\nb"] {
            assert!(
                matches!(
                    check_label("host", bad, NAME_MAX, false),
                    Err(IdentityError::Invalid { field: "host", .. })
                ),
                "{bad:?}"
            );
        }
        assert!(check_label("host", &"a".repeat(NAME_MAX + 1), NAME_MAX, false).is_err());
    }

    #[test]
    fn display_name_is_last_two_segments() {
        assert_eq!(
            default_display_name("github.com/acme/platform-infra"),
            "acme/platform-infra"
        );
        assert_eq!(
            default_display_name("gitlab.com/group/sub/repo"),
            "sub/repo"
        );
        assert_eq!(
            default_display_name("acme/platform-infra/"),
            "acme/platform-infra"
        );
        assert_eq!(default_display_name("solo"), "solo");
    }
}
