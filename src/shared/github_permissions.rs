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

/// What a credential that reads needs on each repository; an App installation's grants are
/// checked against it. A fine-grained token cannot hold Checks, so the token form asks for
/// [`READ_TOKEN_PERMISSIONS`] instead.
pub const READ_PERMISSIONS: &[(&str, &str)] = &[
    ("metadata", "read"),
    ("issues", "read"),
    ("organization_projects", "read"),
    ("pull_requests", "read"),
    ("checks", "read"),
    ("statuses", "read"),
    ("contents", "read"),
    ("deployments", "read"),
];

/// What a credential that merges needs on each repository; an App installation's grants are
/// checked against it. [`WORKFLOWS`] is added when the operator opts in.
pub const MERGE_PERMISSIONS: &[(&str, &str)] = &[
    ("metadata", "read"),
    ("contents", "write"),
    ("pull_requests", "write"),
    // Pull-request labels are managed through Issues endpoints.
    ("issues", "write"),
];

/// What GitHub's fine-grained token form asks for in a read token (`docs/delivery.md`, "The
/// token"). It has no Checks permission (fine-grained tokens cannot call the Checks API;
/// Axle reads checks through GraphQL's `statusCheckRollup`), and Metadata: read is always
/// granted, so neither is a template parameter.
pub const READ_TOKEN_PERMISSIONS: &[(&str, &str)] = &[
    ("issues", "read"),
    ("organization_projects", "read"),
    ("pull_requests", "read"),
    ("contents", "read"),
    ("statuses", "read"),
    ("deployments", "read"),
];

/// What GitHub's fine-grained token form asks for in a merge (write) token
/// (`docs/delivery.md`, "The merge token"); Metadata: read is always granted.
pub const MERGE_TOKEN_PERMISSIONS: &[(&str, &str)] = &[
    ("contents", "write"),
    ("pull_requests", "write"),
    ("issues", "write"),
];

/// The `<permission>=<level>` parameters of GitHub's fine-grained token template URL, shared
/// by `axl github token` and the UI's "Create a … token on GitHub" links so they cannot
/// drift apart: the read set, or the merge set plus [`WORKFLOWS`] when `workflows`.
pub fn token_form_permissions(merge: bool, workflows: bool) -> Vec<(&'static str, &'static str)> {
    if !merge {
        return READ_TOKEN_PERMISSIONS.to_vec();
    }
    let mut perms = MERGE_TOKEN_PERMISSIONS.to_vec();
    if workflows {
        perms.push(WORKFLOWS);
    }
    perms
}

/// The GitHub App's permissions (spec §7): it reads and writes, so its set covers both.
pub const APP_PERMISSIONS: &[(&str, &str)] = &[
    ("metadata", "read"),
    ("organization_projects", "read"),
    ("contents", "write"),
    ("pull_requests", "write"),
    ("checks", "read"),
    ("statuses", "write"),
    ("deployments", "read"),
    ("issues", "write"),
    // The `merge_group` event needs it ("Merge queues" repository permission).
    ("merge_queues", "read"),
];

/// Workflows: write, only when the operator opts in (PRs that change workflow files).
pub const WORKFLOWS: (&str, &str) = ("workflows", "write");

/// The webhook events the App subscribes to.
pub const APP_EVENTS: &[&str] = &[
    "issues",
    "projects_v2_item",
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

/// Where an App permission sits on GitHub's **Permissions & events** page, in GitHub's
/// words: `pull_requests` → `("Repository permissions", "Pull requests")`. An unknown name
/// has no section and [`describe`]'s words for its label.
pub fn app_permission_place(name: &str) -> (Option<&'static str>, String) {
    const REPO: &str = "Repository permissions";
    const ORG: &str = "Organization permissions";
    const ACCOUNT: &str = "Account permissions";
    let (section, label) = match name.trim() {
        "actions" => (REPO, "Actions"),
        "administration" => (REPO, "Administration"),
        "checks" => (REPO, "Checks"),
        "contents" => (REPO, "Contents"),
        "deployments" => (REPO, "Deployments"),
        "environments" => (REPO, "Environments"),
        "issues" => (REPO, "Issues"),
        "merge_queues" => (REPO, "Merge queues"),
        "metadata" => (REPO, "Metadata"),
        "pages" => (REPO, "Pages"),
        "pull_requests" => (REPO, "Pull requests"),
        "secrets" => (REPO, "Secrets"),
        "statuses" => (REPO, "Commit statuses"),
        "workflows" => (REPO, "Workflows"),
        "members" => (ORG, "Members"),
        "organization_administration" => (ORG, "Administration"),
        "organization_projects" => (ORG, "Projects"),
        "email_addresses" => (ACCOUNT, "Email addresses"),
        "profile" => (ACCOUNT, "Profile"),
        other => return (None, describe(other)),
    };
    (Some(section), label.to_string())
}

/// A permission level as GitHub's settings page shows it: `read` → `Read-only`, `write` →
/// `Read and write`, none → `No access`.
pub fn app_level_words(level: Option<&str>) -> String {
    match level.map(str::trim) {
        None | Some("" | "none") => "No access".to_string(),
        Some("read") => "Read-only".to_string(),
        Some("write") => "Read and write".to_string(),
        Some("admin") => "Admin".to_string(),
        Some(other) => other.to_string(),
    }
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
        "organization_projects" => "Organization projects".to_string(),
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
    fn app_permission_places_in_githubs_words() {
        assert_eq!(
            app_permission_place("pull_requests"),
            (Some("Repository permissions"), "Pull requests".to_string())
        );
        assert_eq!(
            app_permission_place("organization_projects"),
            (Some("Organization permissions"), "Projects".to_string())
        );
        assert_eq!(
            app_permission_place("statuses"),
            (
                Some("Repository permissions"),
                "Commit statuses".to_string()
            )
        );
        // Every permission Axle asks for has its section.
        for (name, _) in APP_PERMISSIONS.iter().chain([&WORKFLOWS]) {
            assert!(app_permission_place(name).0.is_some(), "{name}");
        }
        // An unknown name falls back to describe()'s words, with no section.
        assert_eq!(
            app_permission_place("custom_properties"),
            (None, "Custom properties".to_string())
        );
        assert_eq!(app_level_words(Some("read")), "Read-only");
        assert_eq!(app_level_words(Some("write")), "Read and write");
        assert_eq!(app_level_words(None), "No access");
        assert_eq!(app_level_words(Some("none")), "No access");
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
    fn token_form_permissions_have_no_checks() {
        for (merge, workflows) in [(false, false), (true, false), (true, true)] {
            let perms = token_form_permissions(merge, workflows);
            assert!(!perms.is_empty());
            assert!(perms.iter().all(|(name, _)| *name != "checks"), "{perms:?}");
            assert!(
                perms.iter().all(|(name, _)| *name != "metadata"),
                "{perms:?}"
            );
        }
        assert_eq!(token_form_permissions(false, true), READ_TOKEN_PERMISSIONS);
        assert!(token_form_permissions(true, true).contains(&WORKFLOWS));
        assert!(!token_form_permissions(true, false).contains(&WORKFLOWS));
    }

    #[test]
    fn token_sets_cover_the_credential_sets_but_checks_and_metadata() {
        for (token, full) in [
            (READ_TOKEN_PERMISSIONS, READ_PERMISSIONS),
            (MERGE_TOKEN_PERMISSIONS, MERGE_PERMISSIONS),
        ] {
            let expected: Vec<_> = full
                .iter()
                .filter(|(name, _)| *name != "checks" && *name != "metadata")
                .collect();
            assert_eq!(expected.len(), token.len(), "{token:?} vs {full:?}");
            assert!(expected.iter().all(|p| token.contains(p)), "{token:?}");
        }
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
