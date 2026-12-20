//! Generic released / deployed signals: the field rules, the report body that `/v1` and the
//! signed webhook share, and the validated signals `DeliveryService::apply_release` and
//! `apply_deploy` take.

use serde::{Deserialize, Serialize};

use crate::domain::{ProjectId, SignalOutcome, SignalSource, TaskId};

/// The longest version a signal may name.
pub const VERSION_MAX: usize = 128;
/// The longest environment a signal may name.
pub const ENVIRONMENT_MAX: usize = 64;
/// The longest URL a signal may carry, in bytes.
pub const URL_MAX: usize = 2048;

/// `version`: 1 to 128 characters of `A-Z a-z 0-9 . _ + / -`.
pub fn check_version(s: &str) -> Result<(), String> {
    let ok = |c: char| c.is_ascii_alphanumeric() || "._+/-".contains(c);
    if s.is_empty() || s.len() > VERSION_MAX || !s.chars().all(ok) {
        return Err(format!(
            "version must be at most {VERSION_MAX} characters of A-Z a-z 0-9 . _ + / -"
        ));
    }
    Ok(())
}

/// `environment`: 1 to 64 characters of `A-Z a-z 0-9 . _ -`.
pub fn check_environment(s: &str) -> Result<(), String> {
    let ok = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
    if s.is_empty() || s.len() > ENVIRONMENT_MAX || !s.chars().all(ok) {
        return Err(format!(
            "environment must be at most {ENVIRONMENT_MAX} characters of A-Z a-z 0-9 . _ -"
        ));
    }
    Ok(())
}

/// The longest tag prefix a project may set.
pub const TAG_PATTERN_MAX: usize = 64;

/// A project's tag prefix (`v*`, `web-v*`): at most 64 characters of
/// `A-Z a-z 0-9 . _ / -`, with an optional `*` only at the end; `*` alone matches every tag.
pub fn check_tag_pattern(s: &str) -> Result<(), String> {
    let body = s.strip_suffix('*').unwrap_or(s);
    let ok = |c: char| c.is_ascii_alphanumeric() || "._/-".contains(c);
    if s.is_empty() || s.len() > TAG_PATTERN_MAX || !body.chars().all(ok) {
        return Err(format!(
            "tag prefix must be at most {TAG_PATTERN_MAX} characters of A-Z a-z 0-9 . _ / - \
             with an optional * at the end"
        ));
    }
    Ok(())
}

/// `sha`: 7 to 40 hex digits.
pub fn check_sha(s: &str) -> Result<(), String> {
    if !is_sha(s) {
        return Err("sha must be 7 to 40 hex digits".to_string());
    }
    Ok(())
}

/// Whether `s` is 7 to 40 hex digits (a full or abbreviated commit SHA).
pub fn is_sha(s: &str) -> bool {
    (7..=40).contains(&s.len()) && s.chars().all(|c| c.is_ascii_hexdigit())
}

/// `url`: an `https` address with a host, at most 2 KB.
pub fn check_url(s: &str) -> Result<(), String> {
    let bad = || {
        Err(format!(
            "url must be an https address of at most {URL_MAX} bytes"
        ))
    };
    if s.len() > URL_MAX {
        return bad();
    }
    match url::Url::parse(s) {
        Ok(u) if u.scheme() == "https" && u.host_str().is_some_and(|h| !h.is_empty()) => Ok(()),
        _ => bad(),
    }
}

/// What a report says happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportKind {
    Released,
    Deployed,
}

/// The JSON body of `POST /v1/delivery/report` and `POST /hooks/delivery/{hook_id}`.
/// `project` (a project key) is required on `/v1` and refused on the webhook, whose URL
/// names the project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReportBody {
    pub kind: ReportKind,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tasks: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

/// A task a report names: its full id, or the `axl-` short id agents put in branch names
/// (resolved within the signal's project).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskRef {
    Id(TaskId),
    /// Lowercase `axl-` plus 8 hex digits.
    Short(String),
}

impl TaskRef {
    /// A full task UUID or an `axl-xxxxxxxx` short id (any case).
    pub fn parse(s: &str) -> Result<Self, String> {
        let s = s.trim();
        if let Ok(id) = s.parse::<TaskId>() {
            return Ok(Self::Id(id));
        }
        let lower = s.to_ascii_lowercase();
        match lower.strip_prefix("axl-") {
            Some(hex) if hex.len() == 8 && hex.chars().all(|c| c.is_ascii_hexdigit()) => {
                Ok(Self::Short(lower))
            }
            _ => Err(format!(
                "tasks must be task ids or axl- short ids, got {:?}",
                cap(s, 64)
            )),
        }
    }
}

/// At most this many tasks in one report.
pub const TASKS_MAX: usize = 100;

/// A validated released signal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseSignal {
    pub project: ProjectId,
    pub version: String,
    /// Lowercase.
    pub sha: Option<String>,
    pub url: Option<String>,
    pub tasks: Vec<TaskRef>,
    /// Exact merge SHAs (lowercase) the release ships: filled by the GitHub releases source;
    /// a generic report names its tasks or `sha` instead.
    pub merge_shas: Vec<String>,
    pub source: SignalSource,
    pub delivery_id: Option<String>,
}

/// A validated deployed signal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeploySignal {
    pub project: ProjectId,
    pub environment: String,
    /// A stored release version, or (7 to 40 hex) a merge-SHA prefix.
    pub version: String,
    /// Lowercase.
    pub sha: Option<String>,
    pub url: Option<String>,
    pub tasks: Vec<TaskRef>,
    pub source: SignalSource,
    pub delivery_id: Option<String>,
}

/// What applying a signal did; the body of a `202`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignalResult {
    pub outcome: SignalOutcome,
    /// How many tasks it moved (or, for another environment, noted).
    pub matched: u32,
    /// One line for people: `released v1.4.2: 3 tasks moved to Released`.
    pub message: String,
}

/// The longest `X-Axl-Delivery` id kept.
pub const DELIVERY_ID_MAX: usize = 128;

/// An `X-Axl-Delivery` value: 1 to 128 printable ASCII characters without spaces.
pub fn check_delivery_id(s: &str) -> Result<(), String> {
    if s.is_empty() || s.len() > DELIVERY_ID_MAX || !s.chars().all(|c| c.is_ascii_graphic()) {
        return Err(format!(
            "X-Axl-Delivery must be 1 to {DELIVERY_ID_MAX} printable characters without spaces"
        ));
    }
    Ok(())
}

impl ReportBody {
    /// The checks both kinds share: version, sha, url, tasks and the delivery id.
    fn common(
        &self,
        delivery_id: &Option<String>,
    ) -> Result<(Option<String>, Vec<TaskRef>), String> {
        check_version(&self.version)?;
        if let Some(sha) = &self.sha {
            check_sha(sha)?;
        }
        if let Some(url) = &self.url {
            check_url(url)?;
        }
        if let Some(id) = delivery_id {
            check_delivery_id(id)?;
        }
        let raw = self.tasks.as_deref().unwrap_or_default();
        if raw.len() > TASKS_MAX {
            return Err(format!("tasks must list at most {TASKS_MAX} tasks"));
        }
        let tasks = raw
            .iter()
            .map(|t| TaskRef::parse(t))
            .collect::<Result<Vec<_>, _>>()?;
        Ok((self.sha.as_ref().map(|s| s.to_ascii_lowercase()), tasks))
    }

    /// A released signal for `project`; every field validated.
    pub fn into_release(
        self,
        project: ProjectId,
        source: SignalSource,
        delivery_id: Option<String>,
    ) -> Result<ReleaseSignal, String> {
        if self.kind != ReportKind::Released {
            return Err("kind must be released for a release".to_string());
        }
        if self.environment.is_some() {
            return Err("environment is only for a deploy".to_string());
        }
        let (sha, tasks) = self.common(&delivery_id)?;
        Ok(ReleaseSignal {
            project,
            version: self.version,
            sha,
            url: self.url,
            tasks,
            merge_shas: Vec::new(),
            source,
            delivery_id,
        })
    }

    /// A deployed signal for `project`; needs `environment`, every field validated.
    pub fn into_deploy(
        self,
        project: ProjectId,
        source: SignalSource,
        delivery_id: Option<String>,
    ) -> Result<DeploySignal, String> {
        if self.kind != ReportKind::Deployed {
            return Err("kind must be deployed for a deploy".to_string());
        }
        let Some(environment) = self.environment.clone() else {
            return Err("environment is required for a deploy".to_string());
        };
        check_environment(&environment)?;
        let (sha, tasks) = self.common(&delivery_id)?;
        Ok(DeploySignal {
            project,
            environment,
            version: self.version,
            sha,
            url: self.url,
            tasks,
            source,
            delivery_id,
        })
    }
}

/// The result line of a release: `released v1.4.2: 3 tasks moved to Released`, or, when the
/// signal matched no task, `released v1.4.2: 0 tasks moved (unmatched)`.
pub fn release_message(version: &str, matched_any: bool, moved: u32) -> String {
    if matched_any {
        format!("released {version}: {moved} tasks moved to Released")
    } else {
        format!("released {version}: 0 tasks moved (unmatched)")
    }
}

/// The result line of a deploy: to the required environment (`to_required`) the tasks move
/// (`deployed production v1.4.2: 2 tasks moved to Deployed`); to another one they are noted
/// (`deployed staging v1.4.2: 2 tasks noted`).
pub fn deploy_message(
    environment: &str,
    version: &str,
    matched_any: bool,
    count: u32,
    to_required: bool,
) -> String {
    match (matched_any, to_required) {
        (false, _) => format!("deployed {environment} {version}: 0 tasks moved (unmatched)"),
        (true, true) => {
            format!("deployed {environment} {version}: {count} tasks moved to Deployed")
        }
        (true, false) => format!("deployed {environment} {version}: {count} tasks noted"),
    }
}

/// `s` cut to at most `max` characters.
fn cap(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{ProjectId, SignalSource};

    #[test]
    fn field_limits() {
        assert!(check_version(&"v".repeat(128)).is_ok());
        let long = check_version(&"v".repeat(129)).unwrap_err();
        assert_eq!(
            long,
            "version must be at most 128 characters of A-Z a-z 0-9 . _ + / -"
        );
        assert!(check_version("v1.4.2+build/7").is_ok());
        assert!(check_version("v1 4").is_err());
        assert!(check_version("").is_err());

        assert!(check_environment("prod-eu.1").is_ok());
        assert!(check_environment("prod/eu").is_err());
        assert!(check_environment(&"e".repeat(64)).is_ok());
        assert!(check_environment(&"e".repeat(65)).is_err());

        assert!(check_sha("abcdef").is_err());
        assert!(check_sha(&"a".repeat(41)).is_err());
        assert!(check_sha("abcdef1").is_ok());
        assert!(check_sha("0123456789abcdef0123456789abcdef01234567").is_ok());
        assert!(check_sha("xyz1234").is_err());

        assert!(check_url("http://example.com/run/1").is_err());
        assert!(check_url("https://example.com/run/1").is_ok());
        let big = format!("https://example.com/{}", "a".repeat(2049 - 20));
        assert_eq!(big.len(), 2049);
        assert!(check_url(&big).is_err());
        assert!(check_url("https://").is_err());
    }

    #[test]
    fn body_unknown_field_refused() {
        let err = serde_json::from_str::<ReportBody>(
            r#"{"kind":"released","version":"v1","colour":"red"}"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("colour"), "{err}");
        let ok: ReportBody =
            serde_json::from_str(r#"{"kind":"deployed","version":"v1","environment":"prod"}"#)
                .unwrap();
        assert_eq!(ok.kind, ReportKind::Deployed);
    }

    fn body(json: &str) -> ReportBody {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn deploy_needs_environment() {
        let project = ProjectId::new();
        let err = body(r#"{"kind":"deployed","version":"v1.4.2"}"#)
            .into_deploy(project, SignalSource::Cli, None)
            .unwrap_err();
        assert_eq!(err, "environment is required for a deploy");
        let d = body(r#"{"kind":"deployed","version":"v1.4.2","environment":"production"}"#)
            .into_deploy(project, SignalSource::Webhook, Some("d-1".into()))
            .unwrap();
        assert_eq!(d.environment, "production");
        assert_eq!(d.delivery_id.as_deref(), Some("d-1"));
        // A field that breaks its rule names the field.
        let err = body(r#"{"kind":"deployed","version":"v1","environment":"prod/eu"}"#)
            .into_deploy(project, SignalSource::Cli, None)
            .unwrap_err();
        assert!(err.starts_with("environment "), "{err}");
        let err = body(r#"{"kind":"released","version":"v1","sha":"nothex!"}"#)
            .into_release(project, SignalSource::Cli, None)
            .unwrap_err();
        assert!(err.starts_with("sha "), "{err}");
        let err = body(r#"{"kind":"released","version":"v1","url":"http://x.y"}"#)
            .into_release(project, SignalSource::Cli, None)
            .unwrap_err();
        assert!(err.starts_with("url "), "{err}");
        // The kind must match the conversion.
        assert!(
            body(r#"{"kind":"released","version":"v1"}"#)
                .into_deploy(project, SignalSource::Cli, None)
                .is_err()
        );
    }

    #[test]
    fn short_id_tasks_accepted() {
        let project = ProjectId::new();
        let id = crate::domain::TaskId::new();
        let json = format!(
            r#"{{"kind":"released","version":"v1.4.2","sha":"3F2A9C1","tasks":["{id}","AXL-4deae8e3"]}}"#
        );
        let r = body(&json)
            .into_release(project, SignalSource::Cli, None)
            .unwrap();
        assert_eq!(
            r.tasks,
            vec![TaskRef::Id(id), TaskRef::Short("axl-4deae8e3".into())]
        );
        // SHAs are kept lowercase.
        assert_eq!(r.sha.as_deref(), Some("3f2a9c1"));
        assert!(r.merge_shas.is_empty());
        let err = body(r#"{"kind":"released","version":"v1","tasks":["axl-12"]}"#)
            .into_release(project, SignalSource::Cli, None)
            .unwrap_err();
        assert!(err.starts_with("tasks "), "{err}");
    }
}

/// Whether `tag` matches the project's tag prefix: anything without one; `prefix*` by its
/// prefix; a pattern without `*` only itself.
pub fn tag_matches(pattern: Option<&str>, tag: &str) -> bool {
    match pattern.map(str::trim).filter(|p| !p.is_empty()) {
        None => true,
        Some(p) => match p.strip_suffix('*') {
            Some(prefix) => tag.starts_with(prefix),
            None => tag == p,
        },
    }
}

#[cfg(test)]
mod tag_tests {
    use super::tag_matches;

    #[test]
    fn tag_prefixes() {
        assert!(tag_matches(None, "anything"));
        assert!(tag_matches(Some(""), "anything"));
        assert!(tag_matches(Some("v*"), "v1.2.0"));
        assert!(!tag_matches(Some("v*"), "web-v1.2.0"));
        assert!(tag_matches(Some("web-v*"), "web-v2.0.0"));
        assert!(!tag_matches(Some("web-v*"), "api-v2.0.0"));
        assert!(tag_matches(Some("*"), "x"));
        assert!(tag_matches(Some("stable"), "stable"));
        assert!(!tag_matches(Some("stable"), "stable-2"));
    }
}
