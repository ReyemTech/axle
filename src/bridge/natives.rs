//! Per-request session identity (harness adapters design, "Per-request identity"). Most
//! harnesses spawn one bridge per chat, so the bridge process is the session. OpenCode's
//! shared service runs one MCP server for every chat and names the chat on each request in
//! `_meta["ai.opencode/sessionID"]`; for such a harness the bridge maps each native id to an
//! Axle session of its own.
//!
//! Native ids are hashed (SHA-256, first 16 hex) before they are kept or logged anywhere:
//! the map in `~/.axl/sessions/<harness-pid>.natives.json` (0600) holds only hashes.

use std::collections::BTreeMap;
use std::fs::{DirBuilder, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::domain::SessionId;

/// The `_meta` key OpenCode 2 sends with every MCP request: the chat's own session id.
pub const OPENCODE_SESSION_META: &str = "ai.opencode/sessionID";
/// Longest native id taken from a request, in bytes; a longer value is ignored.
const NATIVE_MAX: usize = 256;

/// Where a request's session comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionSource {
    /// The bridge process is the session (one bridge per chat).
    Process,
    /// `_meta[key]` on each request names the chat; requests without it use the process
    /// session.
    RequestMeta(&'static str),
}

impl SessionSource {
    /// The source for a harness label: `opencode` names its chats in request metadata;
    /// every other harness is one session per process.
    pub fn for_harness(harness: &str) -> Self {
        match harness {
            "opencode" => Self::RequestMeta(OPENCODE_SESSION_META),
            _ => Self::Process,
        }
    }
}

/// The native session id in a request's `_meta` under `key`: a non-blank string of at most
/// 256 bytes, trimmed. Anything else is `None`.
pub fn request_native_id(
    meta: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Option<String> {
    let id = meta.get(key)?.as_str()?.trim();
    (!id.is_empty() && id.len() <= NATIVE_MAX).then(|| id.to_string())
}

/// `native` as it is kept: the first 16 hex characters of its SHA-256.
pub fn hash_native(native: &str) -> String {
    Sha256::digest(native.as_bytes())
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The credential context a map belongs to: the first 16 hex characters of a SHA-256 over
/// the server URL, the scope (`X-Axl-Scope`), the project key and a SHA-256 of the token
/// (never the token itself). Sessions belong to the token and scope that registered them,
/// so a map made under another server, scope, project or token is not reused.
pub fn context(
    server_url: &str,
    scope: Option<&str>,
    project_key: Option<&str>,
    token: &str,
) -> String {
    let token_hash = Sha256::digest(token.as_bytes());
    let mut h = Sha256::new();
    h.update(b"axl-natives\n");
    h.update(server_url.as_bytes());
    h.update(b"\nscope:");
    h.update(scope.unwrap_or_default().as_bytes());
    h.update(b"\n");
    h.update(project_key.unwrap_or_default().as_bytes());
    h.update(b"\n");
    h.update(token_hash);
    h.finalize()
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `<home>/.axl/sessions/<harness_pid>.natives.json`.
pub fn path(home: &Path, harness_pid: u32) -> PathBuf {
    super::session_file::path(home, harness_pid).with_extension("natives.json")
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct NativesFile {
    /// The credential context (`context`) the sessions were made under.
    #[serde(default)]
    context: String,
    /// Hashed native id → its Axle session.
    sessions: BTreeMap<String, SessionId>,
}

/// The native id → Axle session map of one harness process. It outlives the bridge, so a
/// bridge the harness restarts resumes the same sessions for the same chats.
#[derive(Debug)]
pub struct NativeMap {
    path: Option<PathBuf>,
    file: NativesFile,
}

impl NativeMap {
    /// The map at `path`; missing or unreadable starts empty. `None` keeps it in memory.
    pub fn load(path: Option<PathBuf>) -> Self {
        let file = path
            .as_deref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Self { path, file }
    }

    /// The Axle session for `native`, and whether it was minted just now.
    pub fn session_for(&mut self, native: &str) -> (SessionId, bool) {
        let key = hash_native(native);
        if let Some(id) = self.file.sessions.get(&key) {
            return (*id, false);
        }
        let id = SessionId::new();
        self.file.sessions.insert(key, id);
        (id, true)
    }

    /// Makes the map belong to credential context `ctx`. A map made under another context
    /// (a new token, another server or project) is emptied, since its sessions belong to
    /// the old token; the sessions dropped are returned.
    pub fn ensure_context(&mut self, ctx: &str) -> Vec<SessionId> {
        if self.file.context == ctx {
            return Vec::new();
        }
        self.file.context = ctx.to_string();
        std::mem::take(&mut self.file.sessions)
            .into_values()
            .collect()
    }

    /// Forgets `session` (the server refused it), so its chat gets a new one; whether it
    /// was mapped.
    pub fn forget(&mut self, session: SessionId) -> bool {
        let before = self.file.sessions.len();
        self.file.sessions.retain(|_, id| *id != session);
        self.file.sessions.len() != before
    }

    /// Every mapped session.
    pub fn sessions(&self) -> impl Iterator<Item = SessionId> + '_ {
        self.file.sessions.values().copied()
    }

    /// Writes the map (mode 0600, parent directories 0700) atomically. In memory: nothing.
    pub fn save(&self) -> std::io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let dir = path
            .parent()
            .ok_or_else(|| std::io::Error::other("natives file path has no parent"))?;
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        let name = path
            .file_name()
            .ok_or_else(|| std::io::Error::other("natives file path has no name"))?
            .to_string_lossy();
        let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(&serde_json::to_vec(&self.file).map_err(std::io::Error::other)?)?;
        drop(file);
        std::fs::rename(&tmp, path).inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn meta(v: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn only_opencode_reads_request_meta() {
        assert_eq!(
            SessionSource::for_harness("opencode"),
            SessionSource::RequestMeta(OPENCODE_SESSION_META)
        );
        for h in ["claude-code", "codex", "test-harness", "unknown"] {
            assert_eq!(SessionSource::for_harness(h), SessionSource::Process, "{h}");
        }
    }

    #[test]
    fn request_native_id_takes_only_a_usable_string() {
        let key = OPENCODE_SESSION_META;
        assert_eq!(
            request_native_id(&meta(json!({ key: " ses_1 " })), key).as_deref(),
            Some("ses_1")
        );
        for bad in [
            json!({}),
            json!({ key: "" }),
            json!({ key: "  " }),
            json!({ key: 7 }),
            json!({ key: null }),
            json!({ key: "x".repeat(257) }),
            json!({ "other": "ses_1" }),
        ] {
            assert_eq!(request_native_id(&meta(bad.clone()), key), None, "{bad}");
        }
    }

    #[test]
    fn native_ids_hashed_outside_map() {
        let h = hash_native("ses_secret");
        assert_eq!(h.len(), 16);
        assert!(h.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(h, hash_native("ses_other"));
        let mut map = NativeMap::load(None);
        map.session_for("ses_secret");
        let text = serde_json::to_string(&map.file).unwrap();
        assert!(!text.contains("ses_secret") && text.contains(&h), "{text}");
    }

    #[test]
    fn native_map_is_scoped_to_its_credentials() {
        let one = context("http://a", None, Some("p"), "axl_one");
        assert_eq!(one.len(), 16);
        assert_eq!(one, context("http://a", None, Some("p"), "axl_one"));
        for other in [
            context("http://b", None, Some("p"), "axl_one"),
            context("http://a", Some("acme"), Some("p"), "axl_one"),
            context("http://a", None, Some("q"), "axl_one"),
            context("http://a", None, None, "axl_one"),
            context("http://a", None, Some("p"), "axl_two"),
        ] {
            assert_ne!(one, other);
        }
        let mut map = NativeMap::load(None);
        assert!(map.ensure_context(&one).is_empty());
        let (a, _) = map.session_for("ses_a");
        assert!(map.ensure_context(&one).is_empty());
        assert_eq!(map.session_for("ses_a"), (a, false));
        let two = context("http://a", None, Some("p"), "axl_two");
        assert_eq!(map.ensure_context(&two), vec![a]);
        let (b, minted) = map.session_for("ses_a");
        assert!(minted && b != a);
        let text = serde_json::to_string(&map.file).unwrap();
        assert!(!text.contains("axl_two") && text.contains(&two), "{text}");
        assert!(map.forget(b));
        assert!(!map.forget(b));
        assert!(
            map.session_for("ses_a").1,
            "a forgotten chat gets a new session"
        );
    }

    #[test]
    fn native_map_persists_across_restart() {
        let dir = std::env::temp_dir().join(format!("axl-natives-{}", SessionId::new()));
        let path = dir.join("sessions").join("42.natives.json");
        let mut map = NativeMap::load(Some(path.clone()));
        let (a, new_a) = map.session_for("ses_a");
        let (b, _) = map.session_for("ses_b");
        assert!(new_a);
        assert_ne!(a, b);
        assert_eq!(map.session_for("ses_a"), (a, false));
        map.save().unwrap();
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let mut again = NativeMap::load(Some(path));
        assert_eq!(again.session_for("ses_a"), (a, false));
        assert_eq!(again.session_for("ses_b"), (b, false));
        assert_eq!(again.sessions().count(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }
}
