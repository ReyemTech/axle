//! OpenHands (Agent Canvas and its Agent Server, or the OpenHands SDK): a local plugin at
//! `~/.openhands/plugins/axle/` (`$OH_PERSISTENCE_DIR/plugins/axle/` when set), which the
//! SDK loads into every conversation (`openhands.sdk.plugin.discovery`):
//! - `.plugin/plugin.json`: the manifest;
//! - `.mcp.json`: a stdio `axle` server running `axl bridge --harness openhands`. The SDK
//!   starts it once per conversation, in the conversation's workspace, so every conversation
//!   gets its own Axle session;
//! - `hooks/hooks.json`: SessionStart, UserPromptSubmit and Stop running
//!   `axl hook <event> --harness openhands`. The hooks run under the Agent Server, not under
//!   the bridge, so they pair with it by workspace (`hook::openhands_session`);
//! - `skills/axle/SKILL.md`: Axle's instructions.
//!
//! Every file is recorded in the manifest; uninstall deletes them and the folder, backing a
//! file up outside the plugins folder first when it no longer holds what axl wrote.
//!
//! The HTTP fallback, for an Agent Server where `axl` cannot run (remote, or in Docker), is an
//! `axle` entry in `agent_settings.mcp_config` of `settings.json`. axl never writes that file;
//! the functions under "HTTP fallback" check it and print the entry to add.
//! What the Agent Server source says (OpenHands/software-agent-sdk, checked 2026-12-06):
//! - The file belongs to the Agent Server's `FileSettingsStore`: it carries a
//!   `schema_version` that the server migrates, the server rewrites it whole on every
//!   settings save under its own `.settings.lock`, and it encrypts every MCP `headers` /
//!   `env` value with Fernet under `OH_SECRET_KEY` when it saves. The supported ways in are
//!   the Canvas MCP page and `POST /api/settings/mcp/<name>`.
//! - Remote servers are `{transport, url, headers}`. At conversation start the server
//!   expands `${VAR}` in them from the conversation's secrets, then from its own
//!   environment, so the token is referenced as `${AXL_TOKEN}` and never written anywhere
//!   by axl.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use super::claude_code::{read, shell_word};
use super::jsonc::{self, number, object, string, strings};
use super::{EditError, EntryKind, FileEdit, Harness, INSTRUCTIONS, Manifest, ManifestEntry, Plan};
use crate::client::{AxlDir, load_config, process_selection, resolve_target, target_or_default};
use jsonc_parser::cst::CstInputValue;

/// The server's name in `mcp_config`.
pub const SERVER_NAME: &str = "axle";
/// The OpenHands secret (or Agent Server environment variable) the entry reads the token
/// from.
pub const TOKEN_VAR: &str = "AXL_TOKEN";
const FILE_NAME: &str = "settings.json";
const DOCKER_HOST: &str = "host.docker.internal";
/// What every Fernet token starts with: a value OpenHands encrypted.
const FERNET_PREFIX: &str = "gAAAAA";

/// Why axl prints the entry instead of writing it.
const OWNED: &str = "OpenHands' Agent Server owns settings.json (versioned, header values encrypted on save), so axl does not edit it";

/// OpenHands' persistence directory: `$OH_PERSISTENCE_DIR` (`~` expanded), else
/// `~/.openhands`.
pub fn persistence_dir(home: &Path, env_dir: Option<&str>) -> PathBuf {
    match env_dir.map(str::trim).filter(|d| !d.is_empty()) {
        Some("~") => home.to_path_buf(),
        Some(d) if d.starts_with("~/") => home.join(&d[2..]),
        Some(d) => PathBuf::from(d),
        None => home.join(".openhands"),
    }
}

/// The persistence directory for the current environment, for detection.
pub fn home_dir(home: &Path) -> PathBuf {
    persistence_dir(home, std::env::var("OH_PERSISTENCE_DIR").ok().as_deref())
}

/// The `settings.json` the Agent Server reads.
pub fn settings_path(home: &Path) -> PathBuf {
    home_dir(home).join(FILE_NAME)
}

/// The Axle server the entry should point at, and the identity headers it sends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    /// The server's base URL, without a trailing `/`.
    pub url: String,
    /// This machine's name (`X-Axl-Host`), when known.
    pub host: Option<String>,
    /// The scope to name in `X-Axl-Scope`, when one is chosen.
    pub scope: Option<String>,
    /// Where this server's token lives on this machine (named, never read).
    pub token_path: PathBuf,
}

impl Endpoint {
    /// The server `~/.axl` under `home` is connected to (`axl --server`/`--scope` pick
    /// another). Deliberately not the binding of the folder `axl` runs in: the entry is
    /// machine-wide, OpenHands' conversations do not run in that folder, and `axl status`
    /// must give the same answer from any folder.
    pub fn for_home(home: &Path) -> Self {
        let dir = AxlDir::new(home);
        let cfg = load_config(&dir).ok();
        // No repository binding; a config that does not resolve falls back to the default
        // server, as everywhere else.
        let target = cfg
            .as_ref()
            .and_then(|c| resolve_target(c, &dir, &process_selection(), None).ok())
            .unwrap_or_else(|| target_or_default(&dir, None).0);
        let host = cfg.and_then(|c| c.host);
        Self {
            url: target.url.trim_end_matches('/').to_string(),
            host,
            scope: target.scope,
            token_path: target.token_path,
        }
    }

    /// The `/mcp` URL.
    pub fn mcp_url(&self) -> String {
        format!("{}/mcp", self.url)
    }

    /// The `/mcp` URL as a container reaches the host, when the server is on loopback.
    pub fn docker_mcp_url(&self) -> Option<String> {
        let mut u = url::Url::parse(&self.mcp_url()).ok()?;
        let loopback = match u.host()? {
            url::Host::Domain(d) => d.eq_ignore_ascii_case("localhost"),
            url::Host::Ipv4(ip) => ip.is_loopback(),
            url::Host::Ipv6(ip) => ip.is_loopback(),
        };
        if !loopback {
            return None;
        }
        u.set_host(Some(DOCKER_HOST)).ok()?;
        Some(u.to_string())
    }

    /// The headers the entry sends, in order. The token is a `${AXL_TOKEN}` reference.
    pub fn headers(&self) -> Vec<(&'static str, String)> {
        let mut h = vec![
            ("Authorization", format!("Bearer ${{{TOKEN_VAR}}}")),
            ("X-Axl-Harness", "openhands".to_string()),
        ];
        if let Some(host) = &self.host {
            h.push(("X-Axl-Host", host.clone()));
        }
        if let Some(scope) = &self.scope {
            h.push(("X-Axl-Scope", scope.clone()));
        }
        h
    }
}

/// The `axle` server entry, as `POST /api/settings/mcp/axle` takes it.
pub fn server_entry(ep: &Endpoint) -> Value {
    let headers: Map<String, Value> = ep
        .headers()
        .into_iter()
        .map(|(k, v)| (k.to_string(), Value::String(v)))
        .collect();
    json!({
        "transport": "streamable-http",
        "url": ep.mcp_url(),
        "headers": headers,
    })
}

/// What to add by hand: the entry in the SDK's `mcp_config` shape, then how to add it in
/// the Canvas and where the token goes. It holds no token.
pub fn snippet(ep: &Endpoint) -> String {
    let config = json!({"mcpServers": {SERVER_NAME: server_entry(ep)}});
    let mut s = serde_json::to_string_pretty(&config).unwrap();
    s.push_str("\n\nIn Agent Canvas: Customize > MCP Servers > add a custom server named `axle`, ");
    s.push_str(&format!(
        "type SHTTP, URL {}, auth Header, headers:\n",
        ep.mcp_url()
    ));
    for (k, v) in ep.headers() {
        s.push_str(&format!("  {k}={v}\n"));
    }
    s.push_str(&format!(
        "Then save this machine's Axle token (the contents of {}) as the OpenHands secret \
         {TOKEN_VAR}, or set {TOKEN_VAR} in the Agent Server's environment.\n",
        ep.token_path.display()
    ));
    if let Some(docker) = ep.docker_mcp_url() {
        s.push_str(&format!(
            "OpenHands in Docker: use {docker} instead (run the container with \
             --add-host host.docker.internal:host-gateway, and bind Axle where the \
             container can reach it).\n"
        ));
    }
    s
}

fn manual(file: &Path, reason: &str, ep: &Endpoint) -> EditError {
    EditError::NeedsManual {
        file: file.to_path_buf(),
        reason: format!("{reason}; {OWNED}"),
        snippet: snippet(ep),
    }
}

/// The `axle` server in parsed settings, if any: `agent_settings.mcp_config.axle`, also
/// inside an `mcpServers` wrapper.
fn axle_entry(settings: &Value) -> Option<&Value> {
    let config = settings.get("agent_settings")?.get("mcp_config")?;
    let servers = config.get("mcpServers").unwrap_or(config);
    servers.get(SERVER_NAME)
}

/// The header names and values an entry sends: top-level `headers`, and `auth.headers`
/// (the Canvas's Header auth). A Bearer or API-key `auth` counts as an Authorization
/// header.
fn entry_headers(entry: &Value) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    let mut take = |v: Option<&Value>| {
        if let Some(map) = v.and_then(Value::as_object) {
            for (k, v) in map {
                out.push((k.to_ascii_lowercase(), v.as_str().map(str::to_string)));
            }
        }
    };
    take(entry.get("headers"));
    let auth = entry.get("auth");
    take(auth.and_then(|a| a.get("headers")));
    if let Some(strategy) = auth.and_then(|a| a.get("strategy")).and_then(Value::as_str)
        && matches!(strategy, "bearer" | "api_key")
    {
        out.push(("authorization".into(), None));
    }
    out
}

/// Why `entry` does not reach this server as OpenHands, or `None` when it does.
fn entry_problem(entry: &Value, ep: &Endpoint) -> Option<String> {
    if !entry.is_object() {
        return Some("the `axle` MCP server is not an object".into());
    }
    if entry.get("enabled") == Some(&Value::Bool(false)) {
        return Some("the `axle` MCP server is switched off".into());
    }
    let want = ep.mcp_url();
    let docker = ep.docker_mcp_url();
    let url = entry.get("url").and_then(Value::as_str).unwrap_or("");
    let url = url.trim_end_matches('/');
    let matches = url == want || docker.as_deref().map(|d| d.trim_end_matches('/')) == Some(url);
    if !matches {
        return Some(format!(
            "the `axle` MCP server points at {}, not {want}",
            if url.is_empty() { "no URL" } else { url }
        ));
    }
    let headers = entry_headers(entry);
    if !headers.iter().any(|(k, _)| k == "authorization") {
        return Some("the `axle` MCP server sends no Authorization header".into());
    }
    match headers.iter().find(|(k, _)| k == "x-axl-harness") {
        None => Some("the `axle` MCP server sends no X-Axl-Harness header".into()),
        Some((_, Some(v))) if !v.starts_with(FERNET_PREFIX) && v.trim() != "openhands" => Some(
            format!("the `axle` MCP server sends X-Axl-Harness `{v}`, not `openhands`"),
        ),
        Some(_) => None,
    }
}

/// With a scope chosen, the entry must name it in `X-Axl-Scope`: a token granted several
/// scopes is refused without it. `Ok(Some(note))` when the value is encrypted and so cannot
/// be compared; `Err(reason)` when the header is missing or names another scope.
fn scope_check(entry: &Value, ep: &Endpoint) -> Result<Option<String>, String> {
    let Some(want) = ep.scope.as_deref() else {
        return Ok(None);
    };
    match entry_headers(entry)
        .into_iter()
        .find(|(k, _)| k == "x-axl-scope")
    {
        None => Err(format!(
            "the `axle` MCP server sends no X-Axl-Scope header (this machine uses scope `{want}`)"
        )),
        Some((_, Some(v))) if v.starts_with(FERNET_PREFIX) => Ok(Some(format!(
            "OpenHands encrypted the `axle` server's X-Axl-Scope header, so axl cannot check that it names scope `{want}`."
        ))),
        Some((_, Some(v))) if v.trim() != want => Err(format!(
            "the `axle` MCP server sends X-Axl-Scope `{}`, not `{want}`",
            v.trim()
        )),
        Some(_) => Ok(None),
    }
}

/// The HTTP fallback: an empty plan (with the pull-only note) when `file` already has an
/// `axle` entry that reaches `ep` as OpenHands; otherwise a manual step with the entry to
/// add. Never edits.
pub fn http_check_at(file: &Path, ep: &Endpoint) -> Result<Plan, EditError> {
    let Some(text) = read(file)? else {
        return Err(manual(file, "no `axle` MCP server yet", ep));
    };
    let settings: Value =
        serde_json::from_str(&text).map_err(|_| manual(file, "the file is not valid JSON", ep))?;
    let Some(entry) = axle_entry(&settings) else {
        return Err(manual(file, "no `axle` MCP server yet", ep));
    };
    if let Some(reason) = entry_problem(entry, ep) {
        return Err(manual(file, &reason, ep));
    }
    let scope_note = scope_check(entry, ep).map_err(|reason| manual(file, &reason, ep))?;
    // No edits: nothing is written, backed up or recorded.
    let mut plan = Plan::default();
    plan.notes.push(HTTP_PULL_ONLY_NOTE.into());
    plan.notes.extend(scope_note);
    Ok(plan)
}

/// The note the HTTP fallback check carries for a configured entry.
pub const HTTP_PULL_ONLY_NOTE: &str = "Over HTTP OpenHands is pull only: every conversation shares one Axle session, no hooks deliver mail, and mail is read with fetch_inbox inside a turn.";

/// Whether `settings.json` in `dir` has an `axle` MCP server (the HTTP fallback), whatever
/// it points at.
pub fn http_entry_present_in(dir: &Path) -> bool {
    read(&dir.join(FILE_NAME))
        .ok()
        .flatten()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .is_some_and(|settings| axle_entry(&settings).is_some())
}

/// The note uninstall prints while settings.json still has an `axle` server.
pub const UNINSTALL_NOTE: &str = "axl did not write the HTTP `axle` MCP server in OpenHands' settings.json, so it leaves it; delete it in Agent Canvas (Customize > MCP Servers) or with DELETE /api/settings/mcp/axle on the Agent Server.";

// ---- The plugin ----

/// The plugin's name and folder name.
pub const PLUGIN_NAME: &str = "axle";

/// The plugin's manifest, relative to its folder.
pub const MANIFEST_FILE: &str = ".plugin/plugin.json";
/// The plugin's hooks, relative to its folder.
pub const HOOKS_FILE: &str = "hooks/hooks.json";
/// The plugin's MCP config, relative to its folder.
pub const MCP_FILE: &str = ".mcp.json";

/// The plugin's files, relative to its folder, in the order they are written and removed.
/// The hooks and the MCP config name the `axl` the plugin runs, which tells whether a file
/// is still as axl wrote it (`pristine`), so they come last.
pub const PLUGIN_FILES: [&str; 4] = [MANIFEST_FILE, "skills/axle/SKILL.md", HOOKS_FILE, MCP_FILE];

/// The hook events the plugin registers, with `axl hook`'s argument and the timeout (s).
const EVENTS: [(&str, &str); 3] = [
    ("SessionStart", "session-start"),
    ("UserPromptSubmit", "user-prompt-submit"),
    ("Stop", "stop"),
];
const HOOK_TIMEOUT: u32 = 10;

/// `<dir>/plugins/axle`, for an OpenHands persistence directory `dir`.
pub fn plugin_dir_in(dir: &Path) -> PathBuf {
    dir.join("plugins").join(PLUGIN_NAME)
}

/// The plugin folder for the current environment.
pub fn plugin_dir(home: &Path) -> PathBuf {
    plugin_dir_in(&home_dir(home))
}

/// Whether the Axle plugin's manifest is in the persistence directory `env_dir` (the value
/// of `OH_PERSISTENCE_DIR`) names, else in `~/.openhands`.
pub fn plugin_installed(home: &Path, env_dir: Option<&str>) -> bool {
    plugin_dir_in(&persistence_dir(home, env_dir))
        .join(MANIFEST_FILE)
        .is_file()
}

fn hook_command(axl: &str, arg: &str) -> String {
    format!("{} hook {arg} --harness openhands", shell_word(axl))
}

/// The plugin's files and their contents, for the `axl` at `axl`.
pub fn plugin_files(axl: &str) -> Vec<(&'static str, String)> {
    let manifest = jsonc::render(object(vec![
        ("name", string(PLUGIN_NAME)),
        ("version", string(crate::version::VERSION)),
        (
            "description",
            string("Axle: message other coding agents and claim tasks under leases"),
        ),
    ]));
    let mcp = jsonc::render(object(vec![(
        "mcpServers",
        object(vec![(
            SERVER_NAME,
            object(vec![
                ("command", string(axl)),
                ("args", strings(&["bridge", "--harness", "openhands"])),
            ]),
        )]),
    )]));
    let hooks = jsonc::render(object(
        EVENTS
            .iter()
            .map(|(event, arg)| {
                (
                    *event,
                    CstInputValue::Array(vec![object(vec![
                        ("matcher", string("*")),
                        (
                            "hooks",
                            CstInputValue::Array(vec![object(vec![
                                ("type", string("command")),
                                ("command", string(&hook_command(axl, arg))),
                                ("timeout", number(HOOK_TIMEOUT)),
                            ])]),
                        ),
                    ])]),
                )
            })
            .collect(),
    ));
    let skill = format!(
        "---\nname: axle\ndescription: How to coordinate with other agents through the axle MCP tools\n---\n\n{INSTRUCTIONS}"
    );
    vec![
        (MANIFEST_FILE, manifest),
        (PLUGIN_FILES[1], skill),
        (HOOKS_FILE, hooks),
        (MCP_FILE, mcp),
    ]
}

/// Writes the plugin under `~/.openhands` (or `$OH_PERSISTENCE_DIR`).
pub fn plan_install(
    home: &Path,
    axl: &Path,
    manifest: &Manifest,
) -> Result<(Plan, Vec<ManifestEntry>, Vec<String>), EditError> {
    plan_install_in(&home_dir(home), axl, manifest)
}

/// `plan_install` in the persistence directory `dir`: the plugin's four files, each
/// recorded in the manifest. A note names an HTTP `axle` entry still in `settings.json`.
pub fn plan_install_in(
    dir: &Path,
    axl: &Path,
    _manifest: &Manifest,
) -> Result<(Plan, Vec<ManifestEntry>, Vec<String>), EditError> {
    let axl = axl.to_string_lossy();
    let plugin = plugin_dir_in(dir);
    let mut plan = Plan::default();
    let mut entries = Vec::new();
    for (rel, content) in plugin_files(&axl) {
        let path = plugin.join(rel);
        plan.edits.push(FileEdit {
            before: read(&path)?,
            path: path.clone(),
            after: Some(content),
        });
        entries.push(ManifestEntry {
            harness: Harness::Openhands,
            file: path,
            kind: EntryKind::CreatedFile,
            key: "file".into(),
            original: None,
        });
    }
    if http_entry_present_in(dir) {
        plan.notes.push(HTTP_ALSO_NOTE.into());
    }
    Ok((plan, entries, Vec::new()))
}

/// The note install and status give while the HTTP fallback entry is also configured.
pub const HTTP_ALSO_NOTE: &str = "OpenHands' settings.json also has an HTTP `axle` MCP server: conversations then see two Axle servers, the plugin's own session and one session shared over HTTP. Remove the HTTP entry unless this Agent Server is remote.";

/// The persistence directories earlier installs wrote the plugin to (`$OH_PERSISTENCE_DIR`
/// may have changed since), so a refresh goes back there.
pub fn recorded_dirs(manifest: &Manifest) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for e in manifest
        .entries
        .iter()
        .filter(|e| e.harness == Harness::Openhands && e.kind == EntryKind::CreatedFile)
    {
        // <dir>/plugins/axle/.plugin/plugin.json
        if e.file.ends_with(MANIFEST_FILE)
            && let Some(dir) = e.file.ancestors().nth(4)
            && plugin_dir_in(dir).join(MANIFEST_FILE) == e.file
            && !dirs.iter().any(|d| d == dir)
        {
            dirs.push(dir.to_path_buf());
        }
    }
    dirs
}

/// Whether `path` is a file of an Axle OpenHands plugin folder (`<dir>/plugins/axle/…`).
pub fn is_plugin_file(path: &Path) -> bool {
    path.ancestors().any(|a| {
        a.file_name().is_some_and(|n| n == PLUGIN_NAME)
            && a.parent()
                .and_then(Path::file_name)
                .is_some_and(|n| n == "plugins")
    })
}

/// The plugin folder a recorded plugin file belongs to.
pub fn plugin_root_of(path: &Path) -> Option<PathBuf> {
    path.ancestors()
        .find(|a| {
            a.file_name().is_some_and(|n| n == PLUGIN_NAME)
                && a.parent()
                    .and_then(Path::file_name)
                    .is_some_and(|n| n == "plugins")
        })
        .map(Path::to_path_buf)
}

/// Removes the recorded plugin files; `cli::uninstall` then removes the emptied folder. A
/// file that no longer holds what axl wrote is backed up outside `plugins/` first
/// (`plugin_backup`). An HTTP `axle` entry in settings.json is named in a note.
pub fn plan_uninstall(home: &Path, manifest: &Manifest) -> Result<Plan, EditError> {
    let mut plan = Plan::default();
    let mut files: Vec<&PathBuf> = manifest
        .entries
        .iter()
        .filter(|e| {
            e.harness == Harness::Openhands
                && e.kind == EntryKind::CreatedFile
                && is_plugin_file(&e.file)
        })
        .map(|e| &e.file)
        .collect();
    // In `PLUGIN_FILES` order: the others are checked against the `axl` the last two name.
    files.sort_by_key(|f| PLUGIN_FILES.iter().position(|rel| f.ends_with(rel)));
    for file in files {
        let Some(current) = read(file)? else {
            continue;
        };
        if !pristine(file, &current) {
            plan.notes.push(format!(
                "{} was changed after install; a copy is kept in an `axle-plugin.axl-backup-<time>` folder beside `plugins`",
                file.display()
            ));
        }
        plan.edits.push(FileEdit {
            path: file.clone(),
            before: Some(current),
            after: None,
        });
    }
    if http_entry_present_in(&home_dir(home)) {
        plan.notes.push(UNINSTALL_NOTE.into());
    }
    Ok(plan)
}

/// Whether the plugin file at `path` still holds what axl wrote: the content this axl
/// writes for the `axl` the plugin's `.mcp.json` names, with `plugin.json`'s version
/// ignored (an older axl wrote its own).
fn pristine(path: &Path, current: &str) -> bool {
    let Some(root) = plugin_root_of(path) else {
        return false;
    };
    let Ok(rel) = path.strip_prefix(&root) else {
        return false;
    };
    let same = |expected: &str| {
        if rel != Path::new(MANIFEST_FILE) {
            return current == expected;
        }
        let strip = |t: &str| {
            serde_json::from_str::<Value>(t).ok().map(|mut v| {
                if let Some(o) = v.as_object_mut() {
                    o.remove("version");
                }
                v
            })
        };
        strip(current).is_some() && strip(current) == strip(expected)
    };
    written_axls(&root).into_iter().any(|axl| {
        plugin_files(&axl)
            .into_iter()
            .find(|(r, _)| Path::new(r) == rel)
            .is_some_and(|(_, c)| same(&c))
    })
}

/// Where `fsutil::apply` backs up `path` before changing it, when `path` is a file of an
/// Axle OpenHands plugin folder: `None` for any other file (the usual backup beside it);
/// `Some(None)` when it still holds what axl wrote (no backup); else
/// `Some(Some(<dir>/axle-plugin.axl-backup-<stamp>/<file>))`, outside `plugins/`, since
/// OpenHands loads every folder there and a backup beside the file would keep the plugin
/// folder alive after uninstall.
pub fn plugin_backup(path: &Path, stamp: &str) -> Option<Option<PathBuf>> {
    let root = plugin_root_of(path)?;
    if !root.join(".plugin").is_dir() {
        return None;
    }
    let current = std::fs::read_to_string(path).ok();
    if current.as_deref().is_some_and(|c| pristine(path, c)) {
        return Some(None);
    }
    let dir = root.parent()?.parent()?;
    let rel = path.strip_prefix(&root).ok()?;
    Some(Some(
        dir.join(format!("axle-plugin.axl-backup-{stamp}"))
            .join(rel),
    ))
}

/// The `axl` paths the plugin at `root` names: its `.mcp.json` command, and the program of
/// its first hook command (so a user's edit to one file does not make the others look
/// changed too).
fn written_axls(root: &Path) -> Vec<String> {
    let json = |rel: &str| -> Option<Value> {
        serde_json::from_str(&std::fs::read_to_string(root.join(rel)).ok()?).ok()
    };
    let mut out = Vec::new();
    if let Some(cmd) = json(MCP_FILE).and_then(|v| {
        v.pointer(&format!("/mcpServers/{SERVER_NAME}/command"))?
            .as_str()
            .map(str::to_string)
    }) {
        out.push(cmd);
    }
    if let Some(prog) = json(HOOKS_FILE).and_then(|v| {
        let cmd = v
            .pointer(&format!("/{}/0/hooks/0/command", EVENTS[0].0))?
            .as_str()?;
        let word = cmd.strip_suffix(&format!(" hook {} --harness openhands", EVENTS[0].1))?;
        Some(unshell_word(word))
    }) && !out.contains(&prog)
    {
        out.push(prog);
    }
    out
}

/// `shell_word` undone: a single-quoted word with `'\''` escapes, or a bare one.
fn unshell_word(word: &str) -> String {
    match word.strip_prefix('\'').and_then(|w| w.strip_suffix('\'')) {
        Some(inner) => inner.replace("'\\''", "'"),
        None => word.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ep(url: &str) -> Endpoint {
        Endpoint {
            url: url.into(),
            host: Some("mac".into()),
            scope: None,
            token_path: PathBuf::from("/home/u/.axl/token"),
        }
    }

    #[test]
    fn unshell_word_undoes_shell_word() {
        for p in ["/usr/bin/axl", "/opt/my tools/axl", "/o'dd/axl"] {
            assert_eq!(unshell_word(&shell_word(p)), p);
        }
    }

    #[test]
    fn persistence_dir_follows_oh_persistence_dir() {
        let home = Path::new("/home/u");
        assert_eq!(persistence_dir(home, None), Path::new("/home/u/.openhands"));
        assert_eq!(
            persistence_dir(home, Some("  ")),
            Path::new("/home/u/.openhands")
        );
        assert_eq!(persistence_dir(home, Some("~/oh")), Path::new("/home/u/oh"));
        assert_eq!(persistence_dir(home, Some("/srv/oh")), Path::new("/srv/oh"));
    }

    #[test]
    fn docker_url_only_for_loopback() {
        assert_eq!(
            ep("http://127.0.0.1:7420").docker_mcp_url().as_deref(),
            Some("http://host.docker.internal:7420/mcp")
        );
        assert_eq!(
            ep("http://localhost:7420").docker_mcp_url().as_deref(),
            Some("http://host.docker.internal:7420/mcp")
        );
        assert_eq!(ep("https://axle.example.com").docker_mcp_url(), None);
    }

    #[test]
    fn encrypted_header_values_still_count() {
        let e = ep("http://127.0.0.1:7420");
        let entry = json!({
            "url": "http://host.docker.internal:7420/mcp",
            "auth": {"strategy": "header", "headers": {
                "Authorization": "gAAAAAB-encrypted",
                "X-Axl-Harness": "gAAAAAB-encrypted",
            }},
        });
        assert_eq!(entry_problem(&entry, &e), None);
        let wrong = json!({
            "url": "http://127.0.0.1:7420/mcp",
            "headers": {"Authorization": "x", "X-Axl-Harness": "codex"},
        });
        assert!(
            entry_problem(&wrong, &e)
                .unwrap()
                .contains("not `openhands`")
        );
    }
}
