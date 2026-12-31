//! `axl sources add|list|refresh|remove|validate|disable|enable` (`docs/sources.md`): the owner's agent
//! context sources, on the server's `/v1/admin/sources*` routes. Like `axl registry`, every
//! command acts as the owner: with `AXL_ADMIN_SECRET`, else a `github` owner grant approved in
//! the browser.

use std::fmt::Write as _;

use serde_json::{Value, json};

use super::github::{GithubEnv, OwnerClient};
use crate::client::ClientError;

pub enum SourcesCommand {
    /// `owner/repo[@ref][:path]`, `auto|serve|install`, and project keys (none: every project).
    Add {
        spec: String,
        mode: String,
        projects: Vec<String>,
        /// Replace where a subscribed source applies instead of widening it.
        replace: bool,
    },
    List,
    Refresh(String),
    Remove(String),
    /// `owner/repo[@ref][:path]`, read and not saved.
    Validate(String),
    /// Turn a source, or with `skill` one of its skills, off (`off`) or back on for a project.
    Switch {
        repo: String,
        skill: Option<String>,
        project: String,
        off: bool,
    },
}

/// Runs one command and prints its answer (the server's JSON with `json`).
pub async fn run(
    env: &mut GithubEnv<'_>,
    command: SourcesCommand,
    json_out: bool,
    no_browser: bool,
) -> Result<Value, ClientError> {
    let client = OwnerClient::connect(env, no_browser).await?;
    let answer = match &command {
        SourcesCommand::List => client.get("/v1/admin/sources").await?,
        SourcesCommand::Add {
            spec,
            mode,
            projects,
            replace,
        } => {
            // --all and --workspace write the same owner row until workspaces have members.
            let applies_to = if projects.is_empty() {
                json!("all")
            } else {
                json!(projects)
            };
            client
                .post(
                    "/v1/admin/sources",
                    &json!({ "repo": spec, "mode": mode, "applies_to": applies_to, "replace": replace }),
                )
                .await?
        }
        SourcesCommand::Refresh(repo) => post(&client, "refresh", repo).await?,
        SourcesCommand::Remove(repo) => post(&client, "remove", repo).await?,
        SourcesCommand::Validate(spec) => post(&client, "validate", spec).await?,
        SourcesCommand::Switch {
            repo,
            skill,
            project,
            off,
        } => {
            let verb = if *off { "disable" } else { "enable" };
            client
                .post(
                    &format!("/v1/admin/sources/{verb}"),
                    &json!({ "project": project, "repo": repo, "skill": skill }),
                )
                .await?
        }
    };
    let text = if json_out {
        format!(
            "{}\n",
            serde_json::to_string_pretty(&answer).unwrap_or_default()
        )
    } else {
        match (&command, &answer) {
            (_, Value::Array(list)) if list.is_empty() => "No sources.\n".to_string(),
            (_, Value::Array(list)) => list.iter().map(render).collect(),
            (SourcesCommand::Validate(_), checked) => render_check(checked),
            (SourcesCommand::Remove(_), one) => format!("Removed {}\n", s(one, "repo")),
            (SourcesCommand::Switch { off, .. }, one) => format!(
                "{} {} {} for {}\n",
                if *off { "Disabled" } else { "Enabled" },
                s(one, "kind"),
                s(one, "target"),
                s(one, "project")
            ),
            (_, one) => format!("{}{}", render(one), render_check(&one["check"])),
        }
    };
    let _ = env.out.write_all(text.as_bytes());
    Ok(answer)
}

async fn post(client: &OwnerClient, verb: &str, repo: &str) -> Result<Value, ClientError> {
    client
        .post(
            &format!("/v1/admin/sources/{verb}"),
            &json!({ "repo": repo }),
        )
        .await
}

fn s(v: &Value, k: &str) -> String {
    v[k].as_str().unwrap_or_default().to_string()
}

fn short(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

/// `owner/repo@ref[:path]`.
fn spec(v: &Value) -> String {
    let path = s(v, "path");
    format!(
        "{}@{}{}",
        s(v, "repo"),
        s(v, "ref"),
        if path.is_empty() {
            String::new()
        } else {
            format!(":{path}")
        }
    )
}

/// One source on one line.
pub fn render(v: &Value) -> String {
    let applies = match &v["applies_to"] {
        Value::Array(keys) => keys
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(", "),
        other => other.as_str().unwrap_or_default().to_string(),
    };
    let from = match v["from"].as_str() {
        Some(".axle/config.toml") => {
            "  From the project's .axle/config.toml (read-only: change it in its file)"
        }
        Some(_) => "  From the workspace repo's axle.toml (read-only: change it in its file)",
        None => "",
    };
    // A file's copy an added source for the same repo takes the place of (`shadowed_in`).
    let shadowed = match &v["shadowed_in"] {
        Value::Array(keys) => format!(
            " (not served in {}: the added source takes its place)",
            keys.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::String(_) => " (not served: the added source takes its place)".into(),
        _ => String::new(),
    };
    // A file entry that follows a ref: its update PR, or why Axle can't open one.
    let follows = match v["follows"].as_str() {
        Some(r) => {
            let mut out = format!("\n  Follows {r}");
            if let Some(n) = v["update_pr"]["number"].as_u64() {
                let _ = write!(out, ": update PR #{n} open");
            }
            if let Some(w) = v["warning"].as_str() {
                let _ = write!(out, ": {w}");
            }
            out
        }
        None => String::new(),
    };
    format!(
        "{}  mode {}  policy {}  commit {}  applies to {}{from}{shadowed}{follows}\n",
        spec(v),
        s(v, "mode"),
        s(v, "policy"),
        short(&s(v, "revision")),
        applies,
    )
}

/// What a read found: its commit, one line per skill and per dropped part, and whether the
/// owner must approve an install.
pub fn render_check(c: &Value) -> String {
    let mut out = format!("{} at commit {}\n", spec(c), short(&s(c, "commit")));
    if c["update"] == "gone" {
        out.push_str("  the repository moved or is gone: pinned at this commit; follow it again from its card in Needs you\n");
        return out;
    }
    let skills = c["skills"].as_array().cloned().unwrap_or_default();
    if skills.is_empty() {
        out.push_str("  no skills\n");
    }
    for skill in skills {
        let _ = writeln!(out, "  skill {}  {}", s(&skill, "name"), s(&skill, "path"));
    }
    for d in c["dropped"].as_array().cloned().unwrap_or_default() {
        let _ = writeln!(out, "  dropped {}: {}", s(&d, "path"), s(&d, "reason"));
    }
    match c["update"].as_str() {
        Some("applied") => {
            out.push_str("  applied: the update serves now; revert it in Needs you\n")
        }
        Some("review") => out.push_str("  update card opened for review in Needs you\n"),
        Some("at_head") => out.push_str("  already at the head of its ref\n"),
        Some("unchanged_path") => out.push_str(
            "  the ref moved, but nothing under this source's path changed; it stays at its commit\n",
        ),
        Some("decided") => out.push_str(
            "  behind its ref: you already rejected or reverted that head in Needs you\n",
        ),
        _ => {}
    }
    if let Some(newer) = c["newer_commit"].as_str() {
        let _ = writeln!(
            out,
            "  newer commit {} on {} waits for review; this source stays at its commit",
            short(newer),
            s(c, "ref")
        );
    }
    if c["requires_install_approval"].as_bool() == Some(true) {
        out.push_str("  runs code: the owner approves its install in Needs you\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_a_source_and_its_check() {
        let source = json!({
            "repo": "acme/skills", "ref": "main", "path": "plugins/a", "mode": "auto",
            "policy": "review", "revision": "0123456789abcdef0123456789abcdef01234567",
            "applies_to": ["github.com/acme/web", "github.com/acme/api"],
        });
        assert_eq!(
            render(&source),
            "acme/skills@main:plugins/a  mode auto  policy review  commit 0123456789ab  applies to github.com/acme/web, github.com/acme/api\n"
        );
        let check = json!({
            "repo": "acme/skills", "ref": "main", "path": "", "commit": "abc",
            "skills": [{"name": "review", "path": "skills/review/SKILL.md"}],
            "dropped": [{"path": "hooks/hooks.json", "reason": "runs code"}],
            "requires_install_approval": true,
        });
        assert_eq!(
            render_check(&check),
            "acme/skills@main at commit abc\n  skill review  skills/review/SKILL.md\n  dropped hooks/hooks.json: runs code\n  runs code: the owner approves its install in Needs you\n"
        );
    }

    #[test]
    fn names_the_file_a_read_only_source_comes_from() {
        let row = |from: &str| {
            json!({
                "repo": "acme/tools", "ref": "", "path": "", "mode": "serve", "policy": "pin",
                "revision": "abc", "applies_to": "all", "from": from,
            })
        };
        assert_eq!(
            render(&row(".axle/config.toml")),
            "acme/tools@  mode serve  policy pin  commit abc  applies to all  From the project's .axle/config.toml (read-only: change it in its file)\n"
        );
        assert!(render(&row("axle.toml")).contains("From the workspace repo's axle.toml"));
    }

    #[test]
    fn says_where_an_added_source_takes_a_file_rows_place() {
        let row = |shadowed_in: Value| {
            json!({
                "repo": "acme/tools", "ref": "", "path": "", "mode": "serve", "policy": "pin",
                "revision": "abc", "applies_to": "all", "from": "axle.toml",
                "shadowed_in": shadowed_in,
            })
        };
        assert!(!render(&row(Value::Null)).contains("not served"));
        assert!(render(&row(json!("all"))).ends_with(
            "(read-only: change it in its file) (not served: the added source takes its place)\n"
        ));
        assert!(
            render(&row(json!(["github.com/a", "github.com/b"]))).ends_with(
                " (not served in github.com/a, github.com/b: the added source takes its place)\n"
            )
        );
    }

    #[test]
    fn says_a_newer_commit_waits_for_review() {
        let check = json!({
            "repo": "acme/skills", "ref": "main", "path": "", "commit": "abc",
            "skills": [], "newer_commit": "0123456789abcdef0123456789abcdef01234567",
        });
        assert!(render_check(&check).contains(
            "  newer commit 0123456789ab on main waits for review; this source stays at its commit\n"
        ));
    }

    #[test]
    fn says_what_each_refresh_update_did() {
        let said = |update: &str| {
            render_check(&json!({
                "repo": "acme/skills", "ref": "main", "path": "", "commit": "abc",
                "skills": [], "update": update,
            }))
        };
        assert!(said("at_head").contains("already at the head of its ref"));
        assert!(said("unchanged_path").contains("nothing under this source's path changed"));
        assert!(said("decided").contains("you already rejected or reverted that head"));
        let gone = said("gone");
        assert!(gone.contains("moved or is gone: pinned at this commit"));
        assert!(!gone.contains("no skills"), "{gone}");
    }
}
