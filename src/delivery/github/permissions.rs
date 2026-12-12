//! GitHub permission names in words: `x-accepted-github-permissions: pull_requests=write`
//! becomes "Pull requests: write", so a refused request says which permission is missing.

/// `pull_requests=write` → `Pull requests: write`. A `,` (all of these) joins with " and ",
/// a `;` (GitHub's alternatives) with ", or ". A `graphql: …` field path passes through.
pub fn describe(accepted: &str) -> String {
    let accepted = accepted.trim();
    if accepted.starts_with("graphql:") {
        return accepted.to_string();
    }
    accepted
        .split(';')
        .map(str::trim)
        .filter(|alt| !alt.is_empty())
        .map(|alt| {
            alt.split(',')
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(one)
                .collect::<Vec<_>>()
                .join(" and ")
        })
        .collect::<Vec<_>>()
        .join(", or ")
}

/// "App missing Pull requests: write on acme/web"; without a permission,
/// "App lacks a permission on acme/web".
pub fn missing_message(source_short: &str, permission: Option<&str>, repo: &str) -> String {
    match permission.map(describe).filter(|p| !p.is_empty()) {
        Some(p) => format!("{source_short} missing {p} on {repo}"),
        None => format!("{source_short} lacks a permission on {repo}"),
    }
}

/// What a read token needs on each repository (`docs/delivery.md`, "The token").
pub const READ_PERMISSIONS: &[(&str, &str)] = &[
    ("metadata", "read"),
    ("pull_requests", "read"),
    ("checks", "read"),
    ("statuses", "read"),
    ("contents", "read"),
    ("deployments", "read"),
    ("rulesets", "read"),
];

/// What a merge token needs on each repository (`docs/delivery.md`, "The merge token");
/// [`WORKFLOWS`] is added when the operator opts in.
pub const MERGE_PERMISSIONS: &[(&str, &str)] = &[
    ("metadata", "read"),
    ("contents", "write"),
    ("pull_requests", "write"),
];

/// The GitHub App's permissions (spec §7): it reads and writes, so its set covers both.
pub const APP_PERMISSIONS: &[(&str, &str)] = &[
    ("metadata", "read"),
    ("contents", "write"),
    ("pull_requests", "write"),
    ("checks", "read"),
    ("statuses", "write"),
    ("deployments", "read"),
    // The `merge_group` event needs it ("Merge queues" repository permission).
    ("merge_queues", "read"),
    ("rulesets", "read"),
];

/// Workflows: write, only when the operator opts in (PRs that change workflow files).
pub const WORKFLOWS: (&str, &str) = ("workflows", "write");

/// The webhook events the App subscribes to.
pub const APP_EVENTS: &[&str] = &[
    "pull_request",
    "pull_request_review",
    "pull_request_review_comment",
    "pull_request_review_thread",
    "check_run",
    "check_suite",
    "status",
    "push",
    "release",
    "deployment",
    "deployment_status",
    "merge_group",
];

/// `read` < `write` < `admin`; anything else ranks as none.
fn rank(level: &str) -> u8 {
    match level.trim() {
        "read" => 1,
        "write" => 2,
        "admin" => 3,
        _ => 0,
    }
}

/// The permissions of `wanted` that `grants` (GitHub's `{"contents": "write", …}` object)
/// does not give at that level or higher, in words ("Contents: write").
pub fn missing_from_grants(grants: &serde_json::Value, wanted: &[(&str, &str)]) -> Vec<String> {
    wanted
        .iter()
        .filter(|(name, level)| {
            let have = grants.get(*name).and_then(|v| v.as_str()).unwrap_or("");
            rank(have) < rank(level)
        })
        .map(|(name, level)| describe(&format!("{name}={level}")))
        .collect()
}

/// One `name=level` pair in words.
fn one(pair: &str) -> String {
    let (name, level) = match pair.split_once('=') {
        Some((n, l)) => (n.trim(), Some(l.trim())),
        None => (pair, None),
    };
    let name = match name {
        "metadata" => "Metadata".to_string(),
        "contents" => "Contents".to_string(),
        "pull_requests" => "Pull requests".to_string(),
        "checks" => "Checks".to_string(),
        "statuses" => "Commit statuses".to_string(),
        "deployments" => "Deployments".to_string(),
        "workflows" => "Workflows".to_string(),
        "issues" => "Issues".to_string(),
        "actions" => "Actions".to_string(),
        "administration" => "Administration".to_string(),
        "merge_queues" => "Merge queues".to_string(),
        other => {
            let spaced = other.replace('_', " ");
            let mut chars = spaced.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().chain(chars).collect(),
                None => String::new(),
            }
        }
    };
    match level {
        Some(level) if !level.is_empty() => format!("{name}: {level}"),
        _ => name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describe_single() {
        assert_eq!(describe("pull_requests=write"), "Pull requests: write");
        assert_eq!(describe(" statuses=read "), "Commit statuses: read");
    }

    #[test]
    fn describe_all_and_alternatives() {
        assert_eq!(
            describe("contents=read,pull_requests=read; issues=read"),
            "Contents: read and Pull requests: read, or Issues: read"
        );
    }

    #[test]
    fn describe_unknown_and_graphql() {
        assert_eq!(describe("foo_bar=read"), "Foo bar: read");
        assert_eq!(
            describe("graphql: repository.pullRequests"),
            "graphql: repository.pullRequests"
        );
        assert_eq!(describe(""), "");
    }

    #[test]
    fn missing_from_grants_levels() {
        let grants = serde_json::json!({ "contents": "write", "metadata": "read" });
        assert!(missing_from_grants(&grants, &[("contents", "read")]).is_empty());
        assert!(missing_from_grants(&grants, &[("contents", "write")]).is_empty());
        assert_eq!(
            missing_from_grants(
                &serde_json::json!({ "contents": "read" }),
                &[("contents", "write"), ("metadata", "read")]
            ),
            vec!["Contents: write".to_string(), "Metadata: read".to_string()]
        );
        assert!(
            missing_from_grants(
                &serde_json::json!({ "statuses": "admin" }),
                &[("statuses", "write")]
            )
            .is_empty()
        );
    }

    #[test]
    fn missing_message_names_repo() {
        assert_eq!(
            missing_message("App", Some("pull_requests=write"), "acme/web"),
            "App missing Pull requests: write on acme/web"
        );
        assert_eq!(
            missing_message("AXL_GITHUB_TOKEN", None, "acme/web"),
            "AXL_GITHUB_TOKEN lacks a permission on acme/web"
        );
        assert_eq!(
            missing_message("App", Some(" "), "acme/web"),
            "App lacks a permission on acme/web"
        );
    }
}
