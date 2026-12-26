//! Agent context (docs/concepts.md, "Agent context"): the owner's and the project's
//! `agent.instructions`, composed into the one text a session receives from the SessionStart
//! hook (`GET /v1/context`) and from `whoami`, with its `bundle_rev`.

use crate::domain::Session;
use crate::settings::Effective;
use crate::store::{Store, StoreError};

/// The setting both layers are stored under: the owner's defaults and each project's own.
pub const KEY: &str = "agent.instructions";
/// The most UTF-8 bytes one layer may hold (checked when it is saved).
pub const MAX_LAYER: usize = 4_000;

pub use crate::shared::context::{Context, MAX_COMPOSED, rev};

const OWNER_HEADING: &str = "## Owner instructions (all projects)";
const PROJECT_HEADING: &str = "## Project instructions";

/// The owner's layer, then the project's, each under its heading; a blank layer is left out.
pub fn compose(e: &Effective) -> Context {
    let layer = |v: Option<&serde_json::Value>| {
        v.and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let (owner, project) = e.get(KEY).map_or((None, None), |s| {
        (layer(s.user.as_ref()), layer(s.project.as_ref()))
    });
    let parts: Vec<String> = [(OWNER_HEADING, owner), (PROJECT_HEADING, project)]
        .into_iter()
        .filter_map(|(h, t)| t.map(|t| format!("{h}\n\n{t}")))
        .collect();
    let instructions = parts.join("\n\n");
    Context {
        bundle_rev: rev(&instructions),
        instructions,
    }
}

/// [`compose`], then the plugin questions (`service::plugin_asks::section`) when they fit,
/// ended with the session's skill list (`service::skills::section`) in what is left of
/// [`MAX_COMPOSED`]; the rev covers all of it.
pub fn compose_with(
    e: &Effective,
    skills: &crate::service::skills::SessionSkills,
    asks: Option<&str>,
) -> Context {
    let mut base = compose(e).instructions;
    if let Some(asks) = asks.filter(|a| base.len() + 2 + a.len() <= MAX_COMPOSED) {
        if !base.is_empty() {
            base.push_str("\n\n");
        }
        base.push_str(asks);
    }
    let sep = if base.is_empty() { 0 } else { 2 };
    let room = MAX_COMPOSED.saturating_sub(base.len() + sep);
    let instructions = match crate::service::skills::section(skills, room) {
        Some(list) if base.is_empty() => list,
        Some(list) => format!("{base}\n\n{list}"),
        None => base,
    };
    Context {
        bundle_rev: rev(&instructions),
        instructions,
    }
}

/// Records on the session row that it received `c`, when it had not already.
pub async fn record(store: &dyn Store, session: &Session, c: &Context) -> Result<(), StoreError> {
    if session.bundle_rev.as_deref() == Some(c.bundle_rev.as_str()) {
        return Ok(());
    }
    store
        .set_session_bundle_rev(session.id, &c.bundle_rev)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{SettingScope, StoredSetting};
    use serde_json::json;

    fn row(value: &str) -> StoredSetting {
        StoredSetting {
            key: KEY.into(),
            value: json!(value),
            updated_at: time::OffsetDateTime::UNIX_EPOCH,
            updated_by: "human".into(),
        }
    }

    #[test]
    fn layers_compose_in_order_and_two_full_ones_fit_the_cap() {
        assert_eq!(compose(&Effective::defaults()).instructions, "");
        let e = Effective::resolve(&[row("owner text")], Some(&[row("project text")]));
        let c = compose(&e);
        assert_eq!(
            c.instructions,
            format!("{OWNER_HEADING}\n\nowner text\n\n{PROJECT_HEADING}\n\nproject text")
        );
        assert_eq!(c.bundle_rev, rev(&c.instructions));
        assert_eq!(c.bundle_rev.len(), 16);
        let full = "é".repeat(MAX_LAYER / 2);
        let e = Effective::resolve(&[row(&full)], Some(&[row(&full)]));
        assert!(compose(&e).instructions.len() <= MAX_COMPOSED);
        // A layer over the cap is refused when saved, so it never reaches a session.
        let over = "é".repeat(MAX_LAYER / 2 + 1);
        assert!(crate::settings::check(SettingScope::User, KEY, &json!(over)).is_err());
        let e = Effective::resolve(&[row(&over)], None);
        assert_eq!(compose(&e).instructions, "");
    }
}
