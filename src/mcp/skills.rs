//! The MCP Skills extension (SEP-2640, `io.modelcontextprotocol/skills`) on `/mcp`: the
//! skills `skill_get` serves, as `skills/list`, `skills/get` and `resources/read` at
//! `skill://<name>/<path>`. Every file is framed as its source's words, exactly as
//! `skill_get` frames it, and each manifest digest is the SHA-256 of those framed bytes.

use rmcp::model::{Skill, SkillFrontmatter, SkillResource, SkillResources};

use crate::service::skills::{Served, framed_description, framed_text};

/// The URI scheme skills are served under.
pub const SCHEME: &str = "skill://";

/// `path` with every byte outside the URI path's unreserved set and `/` percent-encoded.
fn encode(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The URI of `path` in skill `name`.
pub fn uri(name: &str, path: &str) -> String {
    format!("{SCHEME}{}/{}", encode(name), encode(path))
}

/// Every file `x` serves as `(path in its folder, text)`, its `SKILL.md` first: the
/// frontmatter (name and the framed one-line description), then the framed body; then its
/// other files, framed. A fleet run writes these as files (`/v1/fleet/runs/{id}/bundle`).
pub fn local_files(x: &Served) -> Vec<(String, String)> {
    // JSON strings are valid YAML, so names like `true` or `123` stay strings.
    let name = serde_json::to_string(&x.name).unwrap_or_default();
    let description = serde_json::to_string(&framed_description(x)).unwrap_or_default();
    let skill_md = format!(
        "---\nname: {name}\ndescription: {description}\n---\n\n{}\n",
        framed_text(x, &x.skill.body)
    );
    let mut out = vec![(rmcp::model::SKILL_MD.to_string(), skill_md)];
    for (path, text) in &x.skill.files {
        out.push((path.clone(), framed_text(x, text)));
    }
    out
}

/// [`local_files`] as `(uri, text)`.
pub fn files(x: &Served) -> Vec<(String, String)> {
    local_files(x)
        .into_iter()
        .map(|(path, text)| (uri(&x.name, &path), text))
        .collect()
}

/// `x`'s `skills/list` entry, or `None` when the extension cannot serve it (its name is
/// outside SEP-2640's lowercase rule, or a file path escapes its folder): the tool path
/// (`whoami`, `skill_get`) still serves those.
pub fn skill(x: &Served) -> Option<Skill> {
    let resources = files(x)
        .iter()
        .map(|(uri, text)| SkillResource::from_bytes(uri.as_str(), text.as_bytes()))
        .collect();
    let skill = Skill::new(
        uri(&x.name, rmcp::model::SKILL_MD),
        SkillFrontmatter::new(x.name.as_str(), framed_description(x)),
        SkillResources::Files(resources),
    );
    skill.validate().is_ok().then_some(skill)
}

/// The skill among `served` that serves `uri`, and the text there.
pub fn read<'a>(
    served: impl IntoIterator<Item = &'a Served>,
    uri: &str,
) -> Option<(&'a Served, String)> {
    served
        .into_iter()
        .filter(|x| skill(x).is_some())
        .find_map(|x| {
            files(x)
                .into_iter()
                .find_map(|(u, text)| (u == uri).then_some((x, text)))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::sources::Skill as Source;

    fn served(name: &str, files: &[(&str, &str)]) -> Served {
        Served {
            name: name.into(),
            description: "Review the diff.".into(),
            source: "acme/skills".into(),
            commit: "b".repeat(40),
            layer: "project",
            locked: false,
            skill: Source {
                name: name.into(),
                description: "Review the diff.".into(),
                body: "Read every hunk.".into(),
                always: false,
                path: format!("skills/{name}/SKILL.md"),
                files: files
                    .iter()
                    .map(|(p, t)| (p.to_string(), t.to_string()))
                    .collect(),
            },
        }
    }

    #[test]
    fn skill_md_quotes_names_yaml_would_retype() {
        for name in ["true", "null", "123"] {
            let (_, md) = files(&served(name, &[])).remove(0);
            assert!(md.contains(&format!("\nname: \"{name}\"\n")), "{md}");
        }
    }

    #[test]
    fn manifest_digests_match_the_bytes_read_serves() {
        let x = served("review", &[("refs/check list.md", "Tests pass.")]);
        let skill = skill(&x).expect("servable");
        assert_eq!(skill.uri, "skill://review/SKILL.md");
        let SkillResources::Files(files) = &skill.resources else {
            panic!("a manifest");
        };
        assert_eq!(files[1].uri, "skill://review/refs/check%20list.md");
        for f in files {
            let (_, text) = read([&x], &f.uri).expect("served");
            f.verify(text.as_bytes()).expect("digest matches");
        }
        let (from, md) = read([&x], "skill://review/SKILL.md").unwrap();
        assert_eq!(from.name, "review");
        assert!(md.starts_with("---\nname: \"review\"\ndescription: \"[axl from acme/skills]"));
        assert!(md.contains("[axl from acme/skills@bbbbbbb] Read every hunk."));
        assert!(read([&x], "skill://review/nope.md").is_none());
    }

    #[test]
    fn names_outside_the_extension_rule_stay_tool_only() {
        assert!(skill(&served("Review_Tool", &[])).is_none());
        assert!(skill(&served("bad", &[("../x.md", "x")])).is_none());
    }
}
