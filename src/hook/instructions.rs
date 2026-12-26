//! The agent instructions SessionStart injects (`service::context`): fetched from
//! `GET /v1/context` with the cached rev as `If-None-Match`, cached at
//! `~/.axl/cache/<project>/context.json`. The cache is read only when its digest matches its
//! text; when the server and the cache both fail, the session gets the compiled-in rules
//! alone. Nothing here ever fails the hook.

use std::path::{Path, PathBuf};

use super::budget::{self, PART_SEP, json_len, take};
use crate::bridge::session_file::{self, SessionInfo};
use crate::shared::context::{Context, MAX_COMPOSED, rev};

/// Of what is left after the handoff, at least this much stays for the held tasks and mail.
const RESERVE: usize = 800;

/// The line after a cut: where the rest is.
pub const CUT: &str = "[Cut to fit this hook: call the axle `whoami` tool and read its \
     `context.instructions` for the rest.]";

/// `c` when its text is within the cap and its rev is its digest; `None` otherwise.
pub fn checked(c: Context) -> Option<Context> {
    (c.instructions.len() <= MAX_COMPOSED && rev(&c.instructions) == c.bundle_rev).then_some(c)
}

/// `<home>/.axl/cache/<project key>/context.json`; `None` without a key, or with one that
/// is not a plain relative path.
pub fn cache_path(home: &Path, project_key: Option<&str>) -> Option<PathBuf> {
    let key = project_key?;
    let parts: Vec<&str> = key.split('/').collect();
    let plain =
        |p: &&str| !p.is_empty() && *p != "." && *p != ".." && !p.contains(['\\', ':', '\0']);
    if !parts.iter().all(plain) {
        return None;
    }
    let mut path = home.join(".axl").join("cache");
    path.extend(parts);
    Some(path.join("context.json"))
}

/// The cached context, digest-checked.
pub fn read_cache(path: &Path) -> Option<Context> {
    let bytes = std::fs::read(path).ok()?;
    checked(serde_json::from_slice(&bytes).ok()?)
}

/// `GET /v1/context`: the server's context (the cached one on `304`), `Ok(None)` from a
/// server without the endpoint, else why it failed. A reply that fails the digest check is
/// a failure, so the caller falls back to the cache. With `skills_mcp` it asks the server to
/// leave out the skills the harness lists through the MCP Skills extension.
pub(super) async fn fetch(
    client: &reqwest::Client,
    info: &SessionInfo,
    token: &str,
    cached: Option<&Context>,
    skills_mcp: bool,
) -> Result<Option<Context>, String> {
    let url = format!("{}/v1/context", info.server_url.trim_end_matches('/'));
    let mut req = client.get(url).bearer_auth(token).header(
        crate::shared::protocol::SESSION_HEADER,
        info.session_id.to_string(),
    );
    if skills_mcp {
        req = req.header(crate::shared::protocol::SKILLS_HEADER, "mcp");
    }
    if let Some(c) = cached {
        req = req.header(
            reqwest::header::IF_NONE_MATCH,
            format!("\"{}\"", c.bundle_rev),
        );
    }
    let res = req
        .send()
        .await
        .map_err(|e| format!("axle server unreachable: {}", e.without_url()))?;
    match res.status() {
        reqwest::StatusCode::NOT_MODIFIED => cached
            .cloned()
            .map(Some)
            .ok_or_else(|| "unexpected 304".to_string()),
        reqwest::StatusCode::NOT_FOUND => Ok(None),
        s if s.is_success() => {
            let c: Context = res
                .json()
                .await
                .map_err(|e| format!("bad context: {}", e.without_url()))?;
            checked(c)
                .map(Some)
                .ok_or_else(|| "bad context digest".to_string())
        }
        s => Err(super::refused(s)),
    }
}

/// What this session gets: the server's context (cached when it changed), or on any failure
/// the cache. `None` when neither has one (an older server, or offline with no cache).
pub(super) async fn resolve(
    client: &reqwest::Client,
    info: &SessionInfo,
    token: &str,
    home: &Path,
) -> Option<Context> {
    let path = cache_path(home, info.project_key.as_deref());
    let cached = path.as_deref().and_then(read_cache);
    // This harness's last bridge saw it declare the MCP Skills extension.
    let skills_mcp = session_file::skills_marker_path(home, &info.harness)
        .is_some_and(|p| p.exists());
    match fetch(client, info, token, cached.as_ref(), skills_mcp).await {
        Ok(Some(c)) => {
            if let Some(path) = path.filter(|_| cached.as_ref() != Some(&c)) {
                let _ = session_file::write_private_json(&path, &c);
            }
            Some(c)
        }
        Ok(None) => None,
        Err(_) => cached,
    }
}

/// The cache of `info`'s project, for a start whose server reads all failed.
pub(super) fn offline(home: &Path, info: &SessionInfo) -> Option<Context> {
    read_cache(&cache_path(home, info.project_key.as_deref())?)
}

/// The instructions block within what is `left`, keeping `RESERVE` when it can. A fresh
/// start gets the text, whole or cut at a line and ended with `CUT`; a compaction or resume
/// only a pointer. `None` for blank instructions or when not even the pointer fits.
pub(super) fn block(c: &Context, full: bool, left: &mut usize) -> Option<String> {
    if c.instructions.trim().is_empty() {
        return None;
    }
    let pointer = format!(
        "Axle instructions (bundle_rev {}): in the axle `whoami` tool's `context`; \
         read them after a compaction or resume.",
        c.bundle_rev
    );
    let room = left
        .saturating_sub(RESERVE.min(*left / 2))
        .saturating_sub(PART_SEP);
    let text = if full {
        let head = format!(
            "Axle instructions from the owner (bundle_rev {}); follow them with the rules above:",
            c.bundle_rev
        );
        let whole = format!("{head}\n\n{}", c.instructions);
        if json_len(&whole) <= room {
            whole
        } else {
            let fixed = json_len(&head) + json_len(CUT) + 2 * PART_SEP;
            let cut = budget::prefix(&c.instructions, room.saturating_sub(fixed)).trim_end();
            if cut.is_empty() {
                pointer
            } else {
                format!("{head}\n\n{cut}\n\n{CUT}")
            }
        }
    } else {
        pointer
    };
    (json_len(&text) <= room && take(left, json_len(&text) + PART_SEP)).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(text: &str) -> Context {
        Context {
            instructions: text.to_string(),
            bundle_rev: rev(text),
        }
    }

    #[test]
    fn the_cache_path_stays_under_the_cache_dir() {
        let home = Path::new("/h");
        assert_eq!(
            cache_path(home, Some("github.com/acme/x")).unwrap(),
            Path::new("/h/.axl/cache/github.com/acme/x/context.json")
        );
        for bad in ["../x", "a//b", "/abs", "a/./b", "c:\\x"] {
            assert_eq!(cache_path(home, Some(bad)), None, "{bad}");
        }
        assert_eq!(cache_path(home, None), None);
    }

    #[test]
    fn a_tampered_or_oversize_context_is_refused() {
        assert!(checked(ctx("hi")).is_some());
        let mut c = ctx("hi");
        c.instructions.push('!');
        assert!(checked(c).is_none());
        assert!(checked(ctx(&"a".repeat(MAX_COMPOSED + 1))).is_none());
    }

    #[test]
    fn the_block_fits_whole_cut_or_as_a_pointer() {
        let c = ctx(&"line of owner text\n".repeat(400));
        let mut left = 3_000;
        let b = block(&c, true, &mut left).unwrap();
        assert!(b.ends_with(CUT), "{b}");
        assert!(left >= RESERVE, "{left}");
        let mut left = 3_000;
        let b = block(&ctx("short"), true, &mut left).unwrap();
        assert!(b.ends_with("\n\nshort"), "{b}");
        let mut left = 3_000;
        assert!(block(&c, false, &mut left).unwrap().contains("bundle_rev"));
        assert_eq!(block(&ctx("  "), true, &mut 3_000), None);
        assert_eq!(block(&c, true, &mut 50), None);
    }
}
