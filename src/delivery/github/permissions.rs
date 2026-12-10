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
