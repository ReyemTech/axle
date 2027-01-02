//! Whether an open PR's failing CI is held because main is red: the board's CI chip and
//! the Needs you CI failing cards (`service::needs`) both read it.

use time::OffsetDateTime;

use crate::domain::{CiState, TaskPr};
use crate::store::{Store, StoreResult};

/// Keep the UI aligned with `engine::decide::main_red::MAX_HOLD` (six hours). The engine
/// change is being delivered separately, so this branch cannot import that constant yet.
pub const MAIN_RED_HOLD: time::Duration = time::Duration::hours(6);

/// Whether an open PR's current failing CI is still held because the same failures remain
/// on main. Engine marks are scoped to a PR head; a cleared mark is never active. Missing
/// `active` is accepted for legacy marks until their six-hour expiry.
pub async fn main_red_hold_active(
    store: &dyn Store,
    project_key: &str,
    pr: &TaskPr,
    now: OffsetDateTime,
) -> StoreResult<bool> {
    if pr.state != crate::domain::PrState::Open || pr.ci_state != CiState::Failing {
        return Ok(false);
    }
    let (Some(number), Some(head)) = (pr.number, pr.head_sha.as_deref()) else {
        return Ok(false);
    };
    let Some(host) = project_key.split('/').next().filter(|h| !h.is_empty()) else {
        return Ok(false);
    };
    let key = crate::store::PrKey {
        forge: "github".into(),
        host: host.into(),
        repo_path: pr.repo.to_ascii_lowercase(),
        number,
    };
    let marks = store.engine_marks(&key).await?;
    Ok(main_red_hold_in(&marks, head, now))
}

/// The PR key `main_red_hold_active` reads the marks of, when it reads any (an open PR
/// failing CI, with a number and a head).
pub fn main_red_key(project_key: &str, pr: &TaskPr) -> Option<crate::store::PrKey> {
    if pr.state != crate::domain::PrState::Open || pr.ci_state != CiState::Failing {
        return None;
    }
    let number = pr.number?;
    pr.head_sha.as_deref()?;
    let host = project_key.split('/').next().filter(|h| !h.is_empty())?;
    Some(crate::store::PrKey {
        forge: "github".into(),
        host: host.into(),
        repo_path: pr.repo.to_ascii_lowercase(),
        number,
    })
}

/// Whether `marks` (the PR's engine marks) hold an active, unexpired main-red hold on
/// `head` at `now`: `main_red_hold_active` without the read.
pub fn main_red_hold_in(
    marks: &[crate::store::EngineMark],
    head: &str,
    now: OffsetDateTime,
) -> bool {
    crate::delivery::engine::decide::main_red::held_on(marks, head).is_some_and(|mark| {
        let active = match mark.detail.get("active") {
            None => true,
            Some(serde_json::Value::Bool(active)) => *active,
            Some(_) => false,
        };
        if !active {
            return false;
        }

        if let Some(expires_at) = mark.detail.get("expires_at") {
            return expires_at
                .as_str()
                .and_then(|expires_at| {
                    OffsetDateTime::parse(
                        expires_at,
                        &time::format_description::well_known::Rfc3339,
                    )
                    .ok()
                })
                .is_some_and(|expires_at| now < expires_at);
        }

        // Legacy marks predate expires_at and rely on their six-hour creation-time bound.
        let age = now - mark.created_at;
        age >= time::Duration::ZERO && age < MAIN_RED_HOLD
    })
}
