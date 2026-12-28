//! One answer to "may this credential do X on this repository?", for every kind of GitHub
//! credential, and one sentence for where to fix it. Pure: the server looks the evidence up
//! (`delivery::github::capability`), the CLI and the UI render the verdicts.
//!
//! Each kind proves something different:
//! - an App installation: its stored grants decide, so it is never `Unknown`;
//! - a stored token: its check (`github::verify`) decides what GitHub refused (403);
//!   a 404 or 422 to a probe is `Unknown`, never granted;
//! - a token's repository role (`GET /repos`, `permissions`) proves only a lack: GitHub's
//!   docs do not say whether the role reflects a fine-grained token's own permissions, so a
//!   sufficient role is still `Unknown`;
//! - an env token is not checked: `Unknown`.

use serde::{Deserialize, Serialize};

use crate::shared::forge::RepoCheck;
use crate::shared::github_permissions::{
    MERGE_PERMISSIONS, MERGE_TOKEN_PERMISSIONS, READ_PERMISSIONS, READ_TOKEN_PERMISSIONS, describe,
};

/// One thing a credential may be allowed to do on a repository, named by GitHub's
/// permission and level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    MetadataRead,
    IssuesRead,
    IssuesWrite,
    PullsRead,
    PullsWrite,
    ContentsRead,
    ContentsWrite,
    ChecksRead,
    StatusesRead,
    StatusesWrite,
    DeploymentsRead,
    ProjectsRead,
    MergeQueuesRead,
    WorkflowsWrite,
}

/// A user's role on a repository, lowest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    Pull,
    Triage,
    Push,
    Maintain,
    Admin,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pull => "read",
            Self::Triage => "triage",
            Self::Push => "write",
            Self::Maintain => "maintain",
            Self::Admin => "admin",
        }
    }
}

/// `GET /repos/{repo}`'s `permissions` object.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
pub struct RolePermissions {
    #[serde(default)]
    pub admin: bool,
    #[serde(default)]
    pub maintain: bool,
    #[serde(default)]
    pub push: bool,
    #[serde(default)]
    pub triage: bool,
    #[serde(default)]
    pub pull: bool,
}

impl RolePermissions {
    /// The highest role it shows; `None` when it shows none.
    pub fn role(&self) -> Option<Role> {
        [
            (self.admin, Role::Admin),
            (self.maintain, Role::Maintain),
            (self.push, Role::Push),
            (self.triage, Role::Triage),
            (self.pull, Role::Pull),
        ]
        .into_iter()
        .find_map(|(has, role)| has.then_some(role))
    }
}

impl Capability {
    pub const ALL: [Capability; 14] = [
        Self::MetadataRead,
        Self::IssuesRead,
        Self::IssuesWrite,
        Self::PullsRead,
        Self::PullsWrite,
        Self::ContentsRead,
        Self::ContentsWrite,
        Self::ChecksRead,
        Self::StatusesRead,
        Self::StatusesWrite,
        Self::DeploymentsRead,
        Self::ProjectsRead,
        Self::MergeQueuesRead,
        Self::WorkflowsWrite,
    ];

    /// GitHub's permission name and level: `("issues", "write")`.
    pub fn pair(self) -> (&'static str, &'static str) {
        match self {
            Self::MetadataRead => ("metadata", "read"),
            Self::IssuesRead => ("issues", "read"),
            Self::IssuesWrite => ("issues", "write"),
            Self::PullsRead => ("pull_requests", "read"),
            Self::PullsWrite => ("pull_requests", "write"),
            Self::ContentsRead => ("contents", "read"),
            Self::ContentsWrite => ("contents", "write"),
            Self::ChecksRead => ("checks", "read"),
            Self::StatusesRead => ("statuses", "read"),
            Self::StatusesWrite => ("statuses", "write"),
            Self::DeploymentsRead => ("deployments", "read"),
            Self::ProjectsRead => ("organization_projects", "read"),
            Self::MergeQueuesRead => ("merge_queues", "read"),
            Self::WorkflowsWrite => ("workflows", "write"),
        }
    }

    pub fn from_pair(name: &str, level: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|c| c.pair() == (name.trim(), level.trim()))
    }

    /// In words: "Issues: write".
    pub fn words(self) -> String {
        let (name, level) = self.pair();
        describe(&format!("{name}={level}"))
    }

    /// The lowest repository role that allows it.
    pub fn min_role(self) -> Role {
        match self {
            Self::IssuesWrite => Role::Triage,
            Self::PullsWrite | Self::ContentsWrite | Self::StatusesWrite | Self::WorkflowsWrite => {
                Role::Push
            }
            _ => Role::Pull,
        }
    }

    /// The read a write includes (`IssuesWrite` → `IssuesRead`).
    pub fn read_of(self) -> Option<Self> {
        match self {
            Self::IssuesWrite => Some(Self::IssuesRead),
            Self::PullsWrite => Some(Self::PullsRead),
            Self::ContentsWrite => Some(Self::ContentsRead),
            Self::StatusesWrite => Some(Self::StatusesRead),
            _ => None,
        }
    }
}

/// What kind of credential is judged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialKind {
    App,
    FineGrained,
    Classic,
    /// A token whose kind is not known.
    Token,
}

impl CredentialKind {
    /// By the token's prefix: `github_pat_` fine-grained, `ghp_` classic.
    pub fn from_token(secret: &str) -> Self {
        let secret = secret.trim();
        if secret.starts_with("github_pat_") {
            Self::FineGrained
        } else if secret.starts_with("ghp_") {
            Self::Classic
        } else {
            Self::Token
        }
    }

    /// By the words Axle names a credential with (`App`, `GitHub App installation 7 (acme)`,
    /// `stored merge token …abcd`, `AXL_GITHUB_MERGE_TOKEN`).
    pub fn from_words(words: &str) -> Self {
        let w = words.trim();
        if w == "App" || w.starts_with("GitHub App") {
            Self::App
        } else {
            Self::Token
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::App => "app",
            Self::FineGrained => "fine_grained",
            Self::Classic => "classic",
            Self::Token => "token",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "app" => Self::App,
            "fine_grained" => Self::FineGrained,
            "classic" => Self::Classic,
            _ => Self::Token,
        }
    }
}

/// The answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum Verdict {
    Allowed,
    /// `what` is the capability in words ("Issues: write"), `cause` the sentence that says
    /// why it is missing, `fix` where to fix it.
    Missing {
        what: String,
        cause: String,
        fix: String,
    },
    /// Axle cannot tell; `why` says so plainly.
    Unknown {
        what: String,
        why: String,
    },
}

impl Verdict {
    fn missing(cap: Capability, cause: String, fix: String) -> Self {
        Self::Missing {
            what: cap.words(),
            cause,
            fix,
        }
    }

    fn unknown(cap: Capability, why: String) -> Self {
        Self::Unknown {
            what: cap.words(),
            why,
        }
    }

    /// The verdict as one sentence or two: the cause and the fix, or why it is unknown;
    /// `None` when allowed.
    pub fn text(&self) -> Option<String> {
        match self {
            Self::Allowed => None,
            Self::Missing { cause, fix, .. } if fix.is_empty() => Some(cause.clone()),
            Self::Missing { cause, fix, .. } => Some(format!("{cause} {fix}")),
            Self::Unknown { why, .. } => Some(why.clone()),
        }
    }
}

/// `read` < `write` < `admin`; anything else ranks as none. The one rank every grant
/// compare uses.
pub fn rank(level: &str) -> u8 {
    match level.trim() {
        "read" => 1,
        "write" => 2,
        "admin" => 3,
        _ => 0,
    }
}

/// What a credential of `kind` needs on each repository to read, or to write. A token has
/// no Checks (fine-grained tokens cannot hold it; Axle reads checks through GraphQL).
pub fn needed(write: bool, kind: CredentialKind) -> Vec<Capability> {
    let pairs: Vec<(&str, &str)> = match (kind, write) {
        (CredentialKind::App, false) => READ_PERMISSIONS.to_vec(),
        (CredentialKind::App, true) => MERGE_PERMISSIONS.to_vec(),
        (_, false) => [("metadata", "read")]
            .into_iter()
            .chain(READ_TOKEN_PERMISSIONS.iter().copied())
            .collect(),
        (_, true) => [("metadata", "read")]
            .into_iter()
            .chain(MERGE_TOKEN_PERMISSIONS.iter().copied())
            .collect(),
    };
    pairs
        .into_iter()
        .filter_map(|(n, l)| Capability::from_pair(n, l))
        .collect()
}

/// Where to fix a missing `cap`, in one sentence.
pub fn fix(kind: CredentialKind, cap: Capability, repo: &str, account: Option<&str>) -> String {
    let w = cap.words();
    let role = cap.min_role().as_str();
    match kind {
        CredentialKind::App => match account {
            Some(account) => format!(
                "Give the GitHub App {w} and accept it for its installation on {account}; see GitHub in Settings."
            ),
            None => format!(
                "Give the GitHub App {w} and accept it for the installation; see GitHub in Settings."
            ),
        },
        CredentialKind::FineGrained if cap == Capability::ChecksRead => {
            "A fine-grained token cannot hold Checks; Axle reads checks through GraphQL instead."
                .to_string()
        }
        CredentialKind::FineGrained => format!(
            "Edit the fine-grained token on GitHub to give it {w} on {repo}, then check it again with axl github token."
        ),
        CredentialKind::Classic => format!(
            "Give the classic token the repo scope, and its user the {role} role or higher on {repo}."
        ),
        CredentialKind::Token => format!(
            "Give the token {w} on {repo}: a fine-grained token's repository permission, or a classic token's repo scope and the {role} role or higher."
        ),
    }
}

/// The sentence for a request GitHub refused (403): "`credential` lacks Issues: write on
/// acme/web. <fix>".
pub fn refused(kind: CredentialKind, credential: &str, cap: Capability, repo: &str) -> String {
    let who = if credential.trim().is_empty() {
        "The credential"
    } else {
        credential.trim()
    };
    format!(
        "{who} lacks {} on {repo}. {}",
        cap.words(),
        fix(kind, cap, repo, None)
    )
}

/// An App installation, by its stored grants (`{"issues": "write", …}`). Never `Unknown`.
pub fn from_grants(
    grants: &serde_json::Value,
    cap: Capability,
    account: &str,
    repo: &str,
) -> Verdict {
    let (name, level) = cap.pair();
    let have = grants.get(name).and_then(|v| v.as_str()).unwrap_or("");
    if rank(have) >= rank(level) {
        return Verdict::Allowed;
    }
    Verdict::missing(
        cap,
        format!(
            "The GitHub App's installation on {account} does not grant {} for {repo}.",
            cap.words()
        ),
        fix(CredentialKind::App, cap, repo, Some(account)),
    )
}

/// What the token check of a check made before Axle recorded `checked` probed.
const LEGACY_CHECKED: &[Capability] = &[
    Capability::MetadataRead,
    Capability::PullsRead,
    Capability::ContentsRead,
    Capability::DeploymentsRead,
    Capability::StatusesRead,
    Capability::ContentsWrite,
    Capability::PullsWrite,
];

/// A stored token, by its check on `repo` (`None`: never checked there).
pub fn from_token_check(
    check: Option<&RepoCheck>,
    kind: CredentialKind,
    cap: Capability,
    repo: &str,
) -> Verdict {
    let Some(check) = check else {
        return Verdict::unknown(
            cap,
            format!("not checked on {repo}; run axl github token again to check it"),
        );
    };
    if !check.visible {
        return Verdict::unknown(
            cap,
            check
                .error
                .clone()
                .unwrap_or_else(|| "the token cannot see the repository".into()),
        );
    }
    let w = cap.words();
    if cap == Capability::ChecksRead {
        return Verdict::missing(
            cap,
            format!("A token cannot hold {w} on {repo}."),
            fix(CredentialKind::FineGrained, cap, repo, None),
        );
    }
    // A write includes its read, so a refused read is a missing write too.
    let refused = [Some(cap), cap.read_of()]
        .into_iter()
        .flatten()
        .map(Capability::words)
        .find(|r| check.missing.contains(r));
    if let Some(r) = refused {
        return Verdict::missing(
            cap,
            format!("GitHub refused {r} to the token on {repo}."),
            fix(kind, cap, repo, None),
        );
    }
    if check.unverified.contains(&w) {
        return Verdict::unknown(
            cap,
            format!(
                "GitHub answered 404 to the {w} probe on {repo}; it does not say whether the permission is missing"
            ),
        );
    }
    let probed = if check.checked.is_empty() {
        // An older check that ended early does not say which probes finished.
        if let Some(error) = &check.error {
            return Verdict::unknown(cap, format!("the token check did not finish ({error})"));
        }
        LEGACY_CHECKED.contains(&cap)
    } else {
        check.checked.contains(&w)
    };
    if !probed {
        return Verdict::unknown(cap, format!("the token check does not test {w}"));
    }
    Verdict::Allowed
}

/// A token, by its user's live role on `repo` (`GET /repos`). A role below the capability's
/// proves it missing; a sufficient role proves nothing about the token's own permissions.
pub fn from_role(
    perms: &RolePermissions,
    kind: CredentialKind,
    who: &str,
    cap: Capability,
    repo: &str,
) -> Verdict {
    let need = cap.min_role();
    match perms.role() {
        Some(role) if role >= need => Verdict::unknown(
            cap,
            format!(
                "{who}'s user has the {} role on {repo}, but GitHub does not say whether the token itself holds {}.",
                role.as_str(),
                cap.words()
            ),
        ),
        role => Verdict::missing(
            cap,
            format!(
                "{who} has {} access to {repo}; {} needs the {} role or higher.",
                role.map_or("no", Role::as_str),
                cap.words(),
                need.as_str()
            ),
            fix(kind, cap, repo, None),
        ),
    }
}

/// One status lane from its verdicts: what is missing (`None` when nothing is known),
/// what is not confirmed, and the first fix.
pub fn lane(verdicts: &[Verdict]) -> (Option<Vec<String>>, Vec<String>, Option<String>) {
    let known = verdicts
        .iter()
        .any(|v| !matches!(v, Verdict::Unknown { .. }));
    let missing: Vec<String> = verdicts
        .iter()
        .filter_map(|v| match v {
            Verdict::Missing { what, .. } => Some(what.clone()),
            _ => None,
        })
        .collect();
    let unverified: Vec<String> = verdicts
        .iter()
        .filter_map(|v| match v {
            Verdict::Unknown { what, .. } if known => Some(what.clone()),
            _ => None,
        })
        .collect();
    let fix = verdicts.iter().find_map(|v| match v {
        Verdict::Missing { fix, .. } if !fix.is_empty() => Some(fix.clone()),
        _ => None,
    });
    (known.then_some(missing), unverified, fix)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn check(missing: &[&str], unverified: &[&str], checked: &[Capability]) -> RepoCheck {
        RepoCheck {
            repo: "acme/web".into(),
            visible: true,
            missing: missing.iter().map(|s| s.to_string()).collect(),
            error: None,
            unverified: unverified.iter().map(|s| s.to_string()).collect(),
            checked: checked.iter().map(|c| c.words()).collect(),
        }
    }

    #[test]
    fn one_rank_orders_levels() {
        assert!(rank("read") < rank("write") && rank("write") < rank("admin"));
        assert_eq!(rank("none"), 0);
        assert_eq!(rank(""), 0);
    }

    #[test]
    fn pairs_round_trip_and_name_githubs_permissions() {
        for cap in Capability::ALL {
            let (n, l) = cap.pair();
            assert_eq!(Capability::from_pair(n, l), Some(cap));
        }
        assert_eq!(Capability::IssuesWrite.words(), "Issues: write");
        assert_eq!(Capability::StatusesRead.words(), "Commit statuses: read");
    }

    #[test]
    fn app_is_judged_by_grants_and_never_unknown() {
        let grants = json!({ "issues": "write", "contents": "read", "statuses": "admin" });
        assert_eq!(
            from_grants(&grants, Capability::IssuesWrite, "acme", "acme/web"),
            Verdict::Allowed
        );
        assert_eq!(
            from_grants(&grants, Capability::StatusesWrite, "acme", "acme/web"),
            Verdict::Allowed,
            "a higher level satisfies a lower one"
        );
        let v = from_grants(&grants, Capability::ContentsWrite, "acme", "acme/web");
        let Verdict::Missing { what, cause, fix } = v else {
            panic!("{v:?}")
        };
        assert_eq!(what, "Contents: write");
        assert!(cause.contains("installation on acme"), "{cause}");
        assert!(
            fix.contains("GitHub App") && fix.contains("Settings"),
            "{fix}"
        );
        for cap in Capability::ALL {
            assert!(!matches!(
                from_grants(&json!({}), cap, "acme", "acme/web"),
                Verdict::Unknown { .. }
            ));
        }
    }

    #[test]
    fn refused_read_or_write_makes_the_write_missing() {
        // The issue-#0 write probe answered 404, but the read was refused by name.
        let c = check(
            &["Issues: read"],
            &["Issues: write"],
            &[Capability::IssuesRead, Capability::IssuesWrite],
        );
        let v = from_token_check(
            Some(&c),
            CredentialKind::FineGrained,
            Capability::IssuesWrite,
            "acme/web",
        );
        let Verdict::Missing { what, cause, .. } = v else {
            panic!("{v:?}")
        };
        assert_eq!(what, "Issues: write");
        assert!(cause.contains("refused Issues: read"), "{cause}");
        // The write itself refused.
        let c = check(
            &["Issues: write"],
            &[],
            &[Capability::IssuesRead, Capability::IssuesWrite],
        );
        let v = from_token_check(
            Some(&c),
            CredentialKind::FineGrained,
            Capability::IssuesWrite,
            "acme/web",
        );
        let Verdict::Missing { cause, .. } = v else {
            panic!("{v:?}")
        };
        assert!(cause.contains("refused Issues: write"), "{cause}");
        // A refused write does not make the read missing.
        assert_eq!(
            from_token_check(
                Some(&c),
                CredentialKind::FineGrained,
                Capability::IssuesRead,
                "acme/web"
            ),
            Verdict::Allowed
        );
    }

    #[test]
    fn token_check_refusal_is_missing_and_404_is_unknown() {
        let c = check(
            &["Pull requests: read"],
            &["Issues: write"],
            &[
                Capability::PullsRead,
                Capability::IssuesWrite,
                Capability::ContentsRead,
            ],
        );
        for kind in [
            CredentialKind::FineGrained,
            CredentialKind::Classic,
            CredentialKind::Token,
        ] {
            assert!(matches!(
                from_token_check(Some(&c), kind, Capability::PullsRead, "acme/web"),
                Verdict::Missing { .. }
            ));
            assert!(matches!(
                from_token_check(Some(&c), kind, Capability::IssuesWrite, "acme/web"),
                Verdict::Unknown { .. }
            ));
            assert_eq!(
                from_token_check(Some(&c), kind, Capability::ContentsRead, "acme/web"),
                Verdict::Allowed
            );
            // Not probed: not granted.
            assert!(matches!(
                from_token_check(Some(&c), kind, Capability::ProjectsRead, "acme/web"),
                Verdict::Unknown { .. }
            ));
            // Never checked there.
            assert!(matches!(
                from_token_check(None, kind, Capability::ContentsRead, "acme/web"),
                Verdict::Unknown { .. }
            ));
        }
        // A token cannot hold Checks, whatever its check says.
        assert!(matches!(
            from_token_check(Some(&c), CredentialKind::FineGrained, Capability::ChecksRead, "acme/web"),
            Verdict::Missing { fix, .. } if fix.contains("GraphQL")
        ));
        // A check from before `checked` was recorded: what it probed then counts.
        let legacy = check(&[], &[], &[]);
        let unfinished = RepoCheck {
            error: Some("request timed out".into()),
            ..legacy.clone()
        };
        assert!(matches!(
            from_token_check(
                Some(&unfinished),
                CredentialKind::Token,
                Capability::PullsRead,
                "acme/web"
            ),
            Verdict::Unknown { .. }
        ));
        assert_eq!(
            from_token_check(
                Some(&legacy),
                CredentialKind::Token,
                Capability::PullsRead,
                "acme/web"
            ),
            Verdict::Allowed
        );
        assert!(matches!(
            from_token_check(
                Some(&legacy),
                CredentialKind::Token,
                Capability::IssuesWrite,
                "acme/web"
            ),
            Verdict::Unknown { .. }
        ));
    }

    #[test]
    fn a_role_proves_only_a_lack() {
        let triage = RolePermissions {
            triage: true,
            pull: true,
            ..Default::default()
        };
        for kind in [
            CredentialKind::FineGrained,
            CredentialKind::Classic,
            CredentialKind::Token,
        ] {
            assert!(matches!(
                from_role(
                    &triage,
                    kind,
                    "The token",
                    Capability::IssuesWrite,
                    "acme/web"
                ),
                Verdict::Unknown { .. }
            ));
            let v = from_role(
                &triage,
                kind,
                "The token",
                Capability::PullsWrite,
                "acme/web",
            );
            assert!(
                matches!(&v, Verdict::Missing { cause, .. } if cause.contains("triage access")),
                "{v:?}"
            );
            assert!(matches!(
                from_role(
                    &RolePermissions::default(),
                    kind,
                    "The token",
                    Capability::IssuesRead,
                    "acme/web"
                ),
                Verdict::Missing { .. }
            ));
        }
    }

    #[test]
    fn fix_names_the_place_per_kind() {
        let cap = Capability::IssuesWrite;
        assert!(
            fix(CredentialKind::App, cap, "acme/web", Some("acme"))
                .contains("installation on acme")
        );
        assert!(
            fix(CredentialKind::FineGrained, cap, "acme/web", None).contains("fine-grained token")
        );
        assert!(fix(CredentialKind::Classic, cap, "acme/web", None).contains("repo scope"));
        assert!(fix(CredentialKind::Token, cap, "acme/web", None).contains("triage role"));
        assert_eq!(
            refused(
                CredentialKind::Token,
                "AXL_GITHUB_MERGE_TOKEN",
                Capability::ContentsWrite,
                "acme/web"
            )
            .split(". ")
            .next(),
            Some("AXL_GITHUB_MERGE_TOKEN lacks Contents: write on acme/web")
        );
        assert!(
            refused(CredentialKind::App, "", cap, "acme/web").starts_with("The credential lacks")
        );
    }

    #[test]
    fn kinds_from_prefix_and_words() {
        assert_eq!(
            CredentialKind::from_token("github_pat_x"),
            CredentialKind::FineGrained
        );
        assert_eq!(CredentialKind::from_token("ghp_x"), CredentialKind::Classic);
        assert_eq!(CredentialKind::from_token("ghs_x"), CredentialKind::Token);
        assert_eq!(
            CredentialKind::from_words("GitHub App installation 7 (acme)"),
            CredentialKind::App
        );
        assert_eq!(CredentialKind::from_words("App"), CredentialKind::App);
        assert_eq!(
            CredentialKind::from_words("stored merge token …abcd"),
            CredentialKind::Token
        );
        for k in [
            CredentialKind::App,
            CredentialKind::FineGrained,
            CredentialKind::Classic,
            CredentialKind::Token,
        ] {
            assert_eq!(CredentialKind::parse(k.as_str()), k);
        }
    }

    #[test]
    fn needed_keeps_the_permission_lists_order_and_tokens_have_no_checks() {
        let words =
            |caps: Vec<Capability>| caps.into_iter().map(Capability::words).collect::<Vec<_>>();
        assert_eq!(
            words(needed(false, CredentialKind::App)),
            READ_PERMISSIONS
                .iter()
                // Security alert reads are asked for but not checked: their rule is opt-in.
                .filter(|(n, l)| Capability::from_pair(n, l).is_some())
                .map(|(n, l)| describe(&format!("{n}={l}")))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            needed(true, CredentialKind::App).len(),
            MERGE_PERMISSIONS.len()
        );
        for kind in [
            CredentialKind::FineGrained,
            CredentialKind::Classic,
            CredentialKind::Token,
        ] {
            for write in [false, true] {
                let caps = needed(write, kind);
                assert!(!caps.contains(&Capability::ChecksRead));
                assert_eq!(caps[0], Capability::MetadataRead);
            }
        }
    }

    #[test]
    fn lane_lists_missing_and_unconfirmed() {
        let all_unknown = [Verdict::unknown(Capability::IssuesRead, "env".into())];
        assert_eq!(lane(&all_unknown), (None, vec![], None));
        let mixed = [
            Verdict::Allowed,
            Verdict::missing(Capability::ContentsWrite, "c".into(), "f".into()),
            Verdict::unknown(Capability::IssuesWrite, "404".into()),
        ];
        assert_eq!(
            lane(&mixed),
            (
                Some(vec!["Contents: write".to_string()]),
                vec!["Issues: write".to_string()],
                Some("f".to_string())
            )
        );
    }
}
