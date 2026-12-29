//! Codex: the `[mcp_servers.axle]` bridge, a marker block of `[[hooks.*]]` tables and the
//! instructions block, all user-level under `~/.codex/`. `config.toml` is edited with
//! `toml_edit`, so comments, key order and blank lines outside what Axle owns survive.
//!
//! Hooks follow the Codex hooks docs (https://learn.chatgpt.com/docs/hooks.md, read
//! 2026-11-27): inline `[[hooks.<Event>]]` groups in `config.toml`, each with a
//! `[[hooks.<Event>.hooks]]` handler (`type = "command"`, `command`, `timeout` in seconds).
//! The commands are `axl hook <event> --harness codex`; Codex says non-managed hooks must
//! be reviewed and trusted before they run, so the summary tells the user it will ask.
//!
//! Hand-made setups are adopted (spec §5): an existing `[mcp_servers.axle]` in any shape,
//! and any `axl hook <event>` handler at any path for the events Axle manages, are
//! replaced by the managed form and recorded. An `axl hook` handler for an event Axle does
//! not register in Codex (user-prompt-submit) is left alone.
//!
//! Install also turns on `[features] multi_agent_v2`, so a Codex session can hand claimed
//! work to a subagent, unless the user already set that key either way. With a Codex of at
//! least the adapter's `MINIMUM` on the PATH, it also registers the delegation hooks
//! (`DELEGATION_EVENTS`: PreToolUse on `spawn_agent`, SubagentStart, SubagentStop), so Axle
//! tracks those subagents as delegations; an older or missing Codex gets none of them.

use std::path::{Path, PathBuf};

use serde_json::Value;
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table};

use super::claude_code::{plan_server_url, read, shell_word};
use super::fsutil::{remove_marked_block, upsert_marked_block};
use super::{
    BLOCK_END, BLOCK_START, EditError, EntryKind, FileEdit, Harness, INSTRUCTIONS, Manifest,
    ManifestEntry, Plan, is_axl_hook_command, remove_block, upsert_block,
};
use crate::client::AxlDir;

/// One registered Codex hook: the event name, its group's `matcher` (if any), the
/// `axl hook` argument and the timeout in seconds.
type HookSpec = (&'static str, Option<&'static str>, &'static str, i64);

/// The hooks every Codex install registers.
const EVENTS: [HookSpec; 4] = [
    ("SessionStart", None, "session-start", HOOK_TIMEOUT_SECS),
    ("PostToolUse", None, "post-tool-use", HOOK_TIMEOUT_SECS),
    ("Stop", None, "stop", HOOK_TIMEOUT_SECS),
    ("SessionEnd", None, "session-end", 3),
];

/// The delegation hooks (multi_agent_v2 subagents), registered only when `codex --version`
/// is at least the adapter's `MINIMUM` (see `delegation_hooks`): PreToolUse on
/// `spawn_agent` records the dispatch, SubagentStart links the child thread to it and
/// SubagentStop closes it.
pub const DELEGATION_EVENTS: [HookSpec; 3] = [
    (
        "PreToolUse",
        Some("spawn_agent"),
        "pre-tool-use",
        HOOK_TIMEOUT_SECS,
    ),
    ("SubagentStart", None, "subagent-start", HOOK_TIMEOUT_SECS),
    ("SubagentStop", None, "subagent-stop", HOOK_TIMEOUT_SECS),
];

/// Whether this machine's Codex takes the delegation hooks: the first `codex` on
/// `path_env` reports a version of at least the adapter's `MINIMUM`. No Codex, or one that
/// prints no version, is no.
pub fn delegation_hooks(path_env: Option<&str>) -> bool {
    use crate::bridge::adapters::codex::{MINIMUM, codex_version, find_codex_in};
    find_codex_in(path_env)
        .and_then(|bin| codex_version(&bin))
        .is_some_and(|v| v >= MINIMUM)
}

/// Whether the managed block in `~/.codex/config.toml` already registers the delegation
/// hooks: the choice an earlier install made, kept by a refresh that must not start `codex`.
pub fn installed_delegations(home: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(Paths::new(home).config) else {
        return false;
    };
    let Some(start) = text.find(BLOCK_START) else {
        return false;
    };
    let block = &text[start..];
    let block = block.find(BLOCK_END).map_or(block, |end| &block[..end]);
    // SubagentStart and SubagentStop are registered for delegations only.
    block.contains("[[hooks.SubagentStart]]")
}

/// The hooks an install registers: `EVENTS`, plus `DELEGATION_EVENTS` when `delegations`.
fn events(delegations: bool) -> Vec<HookSpec> {
    let mut out = EVENTS.to_vec();
    if delegations {
        out.extend(DELEGATION_EVENTS);
    }
    out
}

const BRIDGE_ARGS: [&str; 3] = ["bridge", "--harness", "codex"];
const MCP_KEY: &str = "mcp_servers.axle";
/// Codex's multi-agent v2 feature flag, which lets an agent hand claimed work to a subagent.
pub const MULTI_AGENT_KEY: &str = "features.multi_agent_v2";
/// Codex kills a hook after this many seconds; `axl hook` gives up after 5 s on its own, so
/// it always finishes first. SessionEnd uses a shorter 3 s: the session is already closing.
const HOOK_TIMEOUT_SECS: i64 = 10;

struct Paths {
    home: PathBuf,
    config: PathBuf,
    agents: PathBuf,
    axl_config: PathBuf,
}

impl Paths {
    fn new(home: &Path) -> Self {
        Self {
            home: home.to_path_buf(),
            config: home.join(".codex").join("config.toml"),
            agents: home.join(".codex").join("AGENTS.md"),
            axl_config: AxlDir::new(home).config_path(),
        }
    }
}

fn toml_string(s: &str) -> String {
    toml_edit::Value::from(s).to_string().trim().to_string()
}

fn hook_command(axl: &str, arg: &str) -> String {
    format!("{} hook {arg} --harness codex", shell_word(axl))
}

/// The text between the markers in `config.toml`.
fn hooks_body(axl: &str, delegations: bool) -> String {
    events(delegations)
        .iter()
        .map(|(event, matcher, arg, timeout)| {
            let matcher = matcher
                .map(|m| format!("matcher = {}\n", toml_string(m)))
                .unwrap_or_default();
            format!(
                "[[hooks.{event}]]\n{matcher}[[hooks.{event}.hooks]]\ntype = \"command\"\ncommand = {}\ntimeout = {timeout}\n",
                toml_string(&hook_command(axl, arg))
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn mcp_snippet(axl: &str) -> String {
    format!(
        "[mcp_servers.axle]\ncommand = {}\nargs = [\"bridge\", \"--harness\", \"codex\"]\n",
        toml_string(axl)
    )
}

fn snippet(axl: &str, delegations: bool) -> String {
    format!(
        "{}\n{BLOCK_START}\n{}{BLOCK_END}\n",
        mcp_snippet(axl),
        hooks_body(axl, delegations)
    )
}

fn mcp_table(axl: &str) -> Table {
    let mut t = Table::new();
    t.insert("command", toml_edit::value(axl));
    t.insert("args", toml_edit::value(bridge_args()));
    t
}

fn mcp_inline(axl: &str) -> InlineTable {
    let mut t = InlineTable::new();
    t.insert("command", toml_edit::Value::from(axl));
    t.insert("args", toml_edit::Value::Array(bridge_args()));
    t
}

fn bridge_args() -> Array {
    let mut a = Array::new();
    for s in BRIDGE_ARGS {
        a.push(s);
    }
    a
}

/// `item` as JSON, for the manifest's record of what was replaced.
fn item_json(item: &Item) -> Value {
    let mut doc = DocumentMut::new();
    doc.insert("x", item.clone());
    toml::from_str::<Value>(&doc.to_string())
        .ok()
        .and_then(|v| v.get("x").cloned())
        .unwrap_or(Value::Null)
}

struct Ctx<'a> {
    manifest: &'a Manifest,
    paths: Paths,
    axl: String,
    plan: Plan,
    entries: Vec<ManifestEntry>,
    adopted: Vec<String>,
    urls: Vec<String>,
    /// Register `DELEGATION_EVENTS` too.
    delegations: bool,
}

impl Ctx<'_> {
    fn known(&self, file: &Path, key: &str) -> bool {
        self.manifest
            .entries
            .iter()
            .any(|e| e.harness == Harness::Codex && e.file == file && e.key == key)
    }

    fn push(&mut self, file: &Path, kind: EntryKind, key: &str, original: Option<Value>) {
        self.entries.push(ManifestEntry {
            harness: Harness::Codex,
            file: file.to_path_buf(),
            kind,
            key: key.to_string(),
            original,
        });
    }

    fn adopt(&mut self, file: &Path, key: &str, what: String, original: Value) {
        if !self.known(file, key) {
            self.adopted.push(what);
        }
        self.push(file, EntryKind::Adopted, key, Some(original));
    }

    fn manual(&self, file: &Path, reason: impl Into<String>) -> EditError {
        EditError::NeedsManual {
            file: file.to_path_buf(),
            reason: reason.into(),
            snippet: snippet(&self.axl, self.delegations),
        }
    }
}

/// Plans an install. Returns the plan, the manifest entries to record, and a description
/// of each hand-made entry that was adopted. `delegations` (see `delegation_hooks`) also
/// registers the delegation hooks.
pub fn plan_install(
    home: &Path,
    axl: &Path,
    manifest: &Manifest,
    delegations: bool,
) -> Result<(Plan, Vec<ManifestEntry>, Vec<String>), EditError> {
    let mut cx = Ctx {
        manifest,
        paths: Paths::new(home),
        axl: axl.to_string_lossy().into_owned(),
        plan: Plan::default(),
        entries: Vec::new(),
        adopted: Vec::new(),
        urls: Vec::new(),
        delegations,
    };
    plan_config(&mut cx)?;
    plan_agents(&mut cx)?;
    if let Some(url) = cx.urls.first().cloned() {
        let file = cx.paths.axl_config.clone();
        if plan_server_url(&file, &url, &mut cx.plan)? {
            cx.push(&file, EntryKind::Added, "server_url", None);
        }
    }
    Ok((cx.plan, cx.entries, cx.adopted))
}

fn plan_config(cx: &mut Ctx) -> Result<(), EditError> {
    let file = cx.paths.config.clone();
    let before = read(&file)?;
    let text = before.clone().unwrap_or_default();
    // Edit the file without the managed block: a table added here (`[features]`) would
    // otherwise be appended inside the block and dropped when the block is rewritten.
    let outside = remove_block(&text).map_err(|e| cx.manual(&file, e.describe(&file)))?;
    let mut doc: DocumentMut = outside.parse().map_err(|e: toml_edit::TomlError| {
        cx.manual(
            &file,
            format!("it is not valid TOML ({e}); axl will not rewrite it"),
        )
    })?;
    edit_mcp(cx, &file, &mut doc)?;
    edit_multi_agent(cx, &file, &mut doc);
    edit_writable_roots(cx, &file, &mut doc);
    adopt_hooks(cx, &file, &mut doc)?;

    let body = hooks_body(&cx.axl, cx.delegations);
    let after = upsert_block(&doc.to_string(), &body).expect("orphan markers checked above");
    // A `hooks` table written in a shape that cannot take more `[[hooks.*]]` entries makes
    // the result invalid; then nothing is changed.
    if let Err(e) = toml::from_str::<toml::Table>(&after) {
        return Err(cx.manual(
            &file,
            format!("the result would not be valid TOML ({e}); is `hooks` defined in a form axl cannot extend?"),
        ));
    }
    let block = format!("{BLOCK_START}\n{body}{BLOCK_END}\n");
    if !text.contains(&block) {
        cx.plan.notes.push(
            "Codex asks you to trust new hooks on its next start (review them with /hooks)"
                .to_string(),
        );
    }
    if before.is_none() {
        cx.push(&file, EntryKind::CreatedFile, "file", None);
    }
    cx.push(&file, EntryKind::Block, "block", None);
    cx.plan.edits.push(FileEdit {
        path: file,
        before,
        after: Some(after),
    });
    Ok(())
}

/// Sets `[mcp_servers.axle]` to the managed table, adopting whatever was there.
fn edit_mcp(cx: &mut Ctx, file: &Path, doc: &mut DocumentMut) -> Result<(), EditError> {
    let axl = cx.axl.clone();
    let desired = serde_json::json!({"command": axl, "args": BRIDGE_ARGS});
    let existing: Option<Value> = match doc.get("mcp_servers") {
        None => None,
        Some(Item::Table(t)) => t.get("axle").map(item_json),
        Some(Item::Value(toml_edit::Value::InlineTable(t))) => {
            t.get("axle").map(|v| item_json(&Item::Value(v.clone())))
        }
        Some(_) => return Err(cx.manual(file, "`mcp_servers` is not a table")),
    };
    match &existing {
        Some(current) if *current == desired => {}
        Some(current) => {
            if let Some(u) = current
                .get("env")
                .and_then(|e| e.get("AXL_SERVER_URL"))
                .and_then(Value::as_str)
            {
                cx.urls.push(u.to_string());
            }
            if let Some(env) = current.get("env").and_then(Value::as_object) {
                let extra: Vec<&str> = env
                    .keys()
                    .map(String::as_str)
                    .filter(|k| *k != "AXL_SERVER_URL")
                    .collect();
                if !extra.is_empty() {
                    cx.plan.notes.push(format!(
                        "the old axle entry set env {}; the managed entry does not (originals are in the manifest and the backup)",
                        extra.join(", ")
                    ));
                }
            }
        }
        None => {}
    }
    if existing.as_ref() != Some(&desired) {
        match doc.get_mut("mcp_servers") {
            None => {
                let mut servers = Table::new();
                servers.set_implicit(true);
                servers.insert("axle", Item::Table(mcp_table(&axl)));
                doc.insert("mcp_servers", Item::Table(servers));
            }
            Some(Item::Table(t)) => {
                t.insert("axle", Item::Table(mcp_table(&axl)));
            }
            Some(Item::Value(toml_edit::Value::InlineTable(t))) => {
                t.insert("axle", toml_edit::Value::InlineTable(mcp_inline(&axl)));
            }
            Some(_) => unreachable!("shape checked above"),
        }
    }
    match existing {
        Some(current) if current != desired => cx.adopt(
            file,
            MCP_KEY,
            format!("{MCP_KEY} in {}", file.display()),
            current,
        ),
        _ => cx.push(file, EntryKind::Added, MCP_KEY, None),
    }
    Ok(())
}

/// Sets `[features] multi_agent_v2 = true`, unless the user set it (true or false) on their
/// own: then nothing is changed or recorded. A re-run keeps the first record, which says
/// whether install also created the `[features]` table.
fn edit_multi_agent(cx: &mut Ctx, file: &Path, doc: &mut DocumentMut) {
    let ours = cx.known(file, MULTI_AGENT_KEY);
    let current = match doc.get("features") {
        None => None,
        Some(Item::Table(t)) => t.get("multi_agent_v2").map(|i| i.as_bool()),
        Some(Item::Value(toml_edit::Value::InlineTable(t))) => {
            t.get("multi_agent_v2").map(toml_edit::Value::as_bool)
        }
        Some(_) => {
            cx.plan.notes.push(format!(
                "`features` in {} is not a table, so axl did not turn on Codex's multi_agent_v2; \
                 add `multi_agent_v2 = true` under `[features]` yourself",
                file.display()
            ));
            return;
        }
    };
    match current {
        // The user's own setting, either way.
        Some(_) if !ours => return,
        // Ours, still on: keep the record.
        Some(Some(true)) => {}
        // Ours once, but changed since: the user's now.
        Some(_) => return,
        None => {
            let created = match doc.get_mut("features") {
                Some(Item::Table(t)) => {
                    t.insert("multi_agent_v2", toml_edit::value(true));
                    false
                }
                Some(Item::Value(toml_edit::Value::InlineTable(t))) => {
                    t.insert("multi_agent_v2", toml_edit::Value::from(true));
                    false
                }
                Some(_) => unreachable!("shape checked above"),
                None => {
                    let mut t = Table::new();
                    t.insert("multi_agent_v2", toml_edit::value(true));
                    doc.insert("features", Item::Table(t));
                    true
                }
            };
            cx.push(
                file,
                EntryKind::Added,
                MULTI_AGENT_KEY,
                Some(serde_json::json!({ "created_table": created })),
            );
            return;
        }
    }
    let original = cx
        .manifest
        .entries
        .iter()
        .find(|e| e.harness == Harness::Codex && e.file == file && e.key == MULTI_AGENT_KEY)
        .and_then(|e| e.original.clone());
    cx.push(file, EntryKind::Added, MULTI_AGENT_KEY, original);
}

/// The manifest key prefix of one `sandbox_workspace_write.writable_roots` entry install
/// added; the root's path follows the colon.
pub const WRITABLE_ROOT_KEY: &str = "sandbox_workspace_write.writable_roots:";

/// The directories Codex's workspace-write sandbox must be able to write so cargo works in
/// Axle's shared build slots: the slot cache root (`scripts/install-cargo-sweeper.sh` points
/// `~/.cargo/config.toml`'s `target-dir`/`build-dir` into it, and `scripts/axl-cargo` keeps
/// its `slot-N.lock` files there) and `~/.cargo`. Only the ones that exist: a missing root
/// would make Codex's Linux sandbox fail to start.
pub fn sandbox_roots(home: &Path) -> Vec<PathBuf> {
    let env = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    // Same lookup order as the scripts.
    let cache = env("AXLE_CARGO_CACHE_ROOT").unwrap_or_else(|| {
        env("XDG_CACHE_HOME")
            .unwrap_or_else(|| home.join(".cache"))
            .join("axle")
            .join("cargo")
    });
    [cache, home.join(".cargo")]
        .into_iter()
        .filter(|p| p.is_dir())
        .collect()
}

/// Adds `sandbox_roots` to `[sandbox_workspace_write] writable_roots`, keeping the user's
/// own entries, and records each root it added (one entry per root, so a re-run that adds
/// another keeps the first records). A table or array in a shape axl cannot extend is left
/// alone with a note.
fn edit_writable_roots(cx: &mut Ctx, file: &Path, doc: &mut DocumentMut) {
    let roots = sandbox_roots(&cx.paths.home);
    if roots.is_empty() {
        return;
    }
    let skip = |cx: &mut Ctx, what: &str| {
        cx.plan.notes.push(format!(
            "{what} in {} is not in a shape axl can extend, so Codex's sandbox may not write \
             cargo's build dirs; add {} to `[sandbox_workspace_write] writable_roots` yourself",
            file.display(),
            roots
                .iter()
                .map(|r| format!("\"{}\"", r.display()))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    };
    let created = doc.get("sandbox_workspace_write").is_none();
    if created {
        doc.insert("sandbox_workspace_write", Item::Table(Table::new()));
    }
    let Some(table) = doc["sandbox_workspace_write"].as_table_like_mut() else {
        return skip(cx, "`sandbox_workspace_write`");
    };
    if table.get("writable_roots").is_none() {
        table.insert("writable_roots", toml_edit::value(Array::new()));
    }
    let Some(array) = table
        .get_mut("writable_roots")
        .and_then(Item::as_value_mut)
        .and_then(toml_edit::Value::as_array_mut)
    else {
        return skip(cx, "`sandbox_workspace_write.writable_roots`");
    };
    let mut added = Vec::new();
    for root in &roots {
        let root = root.to_string_lossy().into_owned();
        let key = format!("{WRITABLE_ROOT_KEY}{root}");
        let present = array.iter().any(|v| v.as_str() == Some(root.as_str()));
        if !present {
            array.push(root.as_str());
            added.push(root.clone());
        } else if !cx.known(file, &key) {
            // The user's own entry.
            continue;
        }
        cx.push(
            file,
            EntryKind::Added,
            &key,
            Some(serde_json::json!({ "created_table": created })),
        );
    }
    if !added.is_empty() {
        cx.plan.notes.push(format!(
            "Codex's workspace-write sandbox may now write {} (cargo's shared build slots)",
            added.join(", ")
        ));
    }
}

/// Removes every `axl hook <event>` handler (any path) for the events this install
/// registers, along with groups and event arrays it empties, and records each event as
/// adopted.
fn adopt_hooks(cx: &mut Ctx, file: &Path, doc: &mut DocumentMut) -> Result<(), EditError> {
    match doc.get("hooks") {
        None => return Ok(()),
        Some(Item::Table(_)) => {}
        Some(_) => return Err(cx.manual(file, "`hooks` is not a table")),
    }
    let hooks = doc["hooks"].as_table_mut().expect("checked above");
    let mut originals: Vec<(String, Vec<Value>)> = Vec::new();
    for (event, _, _, _) in events(cx.delegations) {
        let Some(groups) = hooks.get_mut(event).and_then(Item::as_array_of_tables_mut) else {
            continue;
        };
        let mut found: Vec<Value> = Vec::new();
        let mut gi = 0;
        while gi < groups.len() {
            let group = groups.get_mut(gi).expect("in range");
            let removed = remove_axl_handlers(group, &mut found);
            let empty = group
                .get("hooks")
                .map(|h| match h {
                    Item::ArrayOfTables(a) => a.is_empty(),
                    Item::Value(v) => v.as_array().is_some_and(Array::is_empty),
                    _ => false,
                })
                .unwrap_or(true);
            if removed && empty {
                groups.remove(gi);
            } else {
                gi += 1;
            }
        }
        if !found.is_empty() {
            originals.push((event.to_string(), found));
            if groups.is_empty() {
                hooks.remove(event);
            }
        }
    }
    if hooks.is_empty() {
        doc.remove("hooks");
    }
    for (event, values) in originals {
        let key = format!("hooks.{event}");
        let what = format!(
            "{key} ({}) in {}",
            values
                .iter()
                .filter_map(|v| v.get("command").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(", "),
            file.display()
        );
        cx.adopt(file, &key, what, Value::Array(values));
    }
    Ok(())
}

fn is_axl_hook(handler: &Table) -> bool {
    handler
        .get("command")
        .and_then(Item::as_str)
        .is_some_and(|c| is_axl_hook_command(c).is_some())
}

/// Removes the `axl hook` handlers of one group (an `[[hooks.E.hooks]]` array of tables, or
/// an inline `hooks = [{..}]` array), pushing each one's JSON onto `found`. True if any.
fn remove_axl_handlers(group: &mut Table, found: &mut Vec<Value>) -> bool {
    let before = found.len();
    match group.get_mut("hooks") {
        Some(Item::ArrayOfTables(handlers)) => {
            let mut i = 0;
            while i < handlers.len() {
                let h = handlers.get(i).expect("in range");
                if is_axl_hook(h) {
                    found.push(item_json(&Item::Table(h.clone())));
                    handlers.remove(i);
                } else {
                    i += 1;
                }
            }
        }
        Some(Item::Value(toml_edit::Value::Array(handlers))) => {
            let mut i = 0;
            while i < handlers.len() {
                let hit = handlers
                    .get(i)
                    .and_then(toml_edit::Value::as_inline_table)
                    .and_then(|t| t.get("command"))
                    .and_then(toml_edit::Value::as_str)
                    .is_some_and(|c| is_axl_hook_command(c).is_some());
                if hit {
                    let v = handlers.get(i).expect("in range").clone();
                    found.push(item_json(&Item::Value(v)));
                    handlers.remove(i);
                } else {
                    i += 1;
                }
            }
        }
        _ => {}
    }
    found.len() > before
}

fn plan_agents(cx: &mut Ctx) -> Result<(), EditError> {
    let file = cx.paths.agents.clone();
    let before = read(&file)?;
    let after = upsert_block(before.as_deref().unwrap_or(""), INSTRUCTIONS).map_err(|e| {
        EditError::NeedsManual {
            reason: e.describe(&file),
            snippet: INSTRUCTIONS.to_string(),
            file: file.clone(),
        }
    })?;
    if before.is_none() {
        cx.push(&file, EntryKind::CreatedFile, "file", None);
    }
    cx.push(&file, EntryKind::Block, "block", None);
    cx.plan.edits.push(FileEdit {
        path: file,
        before,
        after: Some(after),
    });
    Ok(())
}

/// The `cx` launcher's own markers, so it never replaces (or, on uninstall, removes) another
/// `# >>> axle >>>` block in the same shell profile.
pub const LAUNCHER_START: &str = "# >>> axle codex launcher >>>";
pub const LAUNCHER_END: &str = "# <<< axle codex launcher <<<";

fn launcher_orphan(file: &Path, e: &super::BlockError) -> String {
    format!(
        "{}:{}: `{LAUNCHER_START}` has no matching `{LAUNCHER_END}`; add the end line or remove the start line, then re-run",
        file.display(),
        e.line
    )
}

/// Adds the `cx` function that wraps `axl codex` in the active shell profile.
pub fn plan_launcher(
    home: &Path,
    axl: &Path,
    _manifest: &Manifest,
) -> Result<(Plan, Vec<ManifestEntry>), EditError> {
    let shell = std::env::var("SHELL").unwrap_or_default();
    let name = Path::new(&shell)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let word = super::claude_code::shell_word(&axl.to_string_lossy());
    let (file, body) = match name {
        "zsh" => (
            home.join(".zshrc"),
            format!("cx() {{ {word} codex \"$@\"; }}"),
        ),
        "bash" => (
            home.join(".bashrc"),
            format!("cx() {{ {word} codex \"$@\"; }}"),
        ),
        "fish" => (
            home.join(".config/fish/config.fish"),
            format!("function cx\n    {word} codex $argv\nend"),
        ),
        _ => (
            home.join(".profile"),
            format!("cx() {{ {word} codex \"$@\"; }}"),
        ),
    };
    let before = read(&file)?;
    let after = upsert_marked_block(
        before.as_deref().unwrap_or(""),
        LAUNCHER_START,
        LAUNCHER_END,
        &body,
    )
    .map_err(|e| EditError::NeedsManual {
        reason: launcher_orphan(&file, &e),
        snippet: body.clone(),
        file: file.clone(),
    })?;
    let mut entries = Vec::new();
    if before.is_none() {
        entries.push(ManifestEntry {
            harness: Harness::Codex,
            file: file.clone(),
            kind: EntryKind::CreatedFile,
            key: "codex-launcher-file".into(),
            original: None,
        });
    }
    entries.push(ManifestEntry {
        harness: Harness::Codex,
        file: file.clone(),
        kind: EntryKind::Block,
        key: "codex-launcher".into(),
        original: None,
    });
    Ok((
        Plan {
            edits: vec![FileEdit {
                path: file,
                before,
                after: Some(after),
            }],
            ..Plan::default()
        },
        entries,
    ))
}

/// Plans the removal of what install added: the `axle` MCP table, `features.multi_agent_v2`,
/// the hooks block and the instructions block. Adopted hand-made entries are not restored (the backups keep them).
/// A file install created is deleted once nothing else is left in it.
pub fn plan_uninstall(home: &Path, manifest: &Manifest) -> Result<Plan, EditError> {
    let paths = Paths::new(home);
    let mine: Vec<&ManifestEntry> = manifest
        .entries
        .iter()
        .filter(|e| e.harness == Harness::Codex)
        .collect();
    let created = |file: &Path| {
        mine.iter()
            .any(|e| e.file == file && e.kind == EntryKind::CreatedFile)
    };
    let has = |file: &Path, key: &str| mine.iter().any(|e| e.file == file && e.key == key);
    let mut plan = Plan::default();

    let config = &paths.config;
    let roots: Vec<&ManifestEntry> = mine
        .iter()
        .copied()
        .filter(|e| e.file == *config && e.key.starts_with(WRITABLE_ROOT_KEY))
        .collect();
    if (has(config, MCP_KEY)
        || has(config, "block")
        || has(config, MULTI_AGENT_KEY)
        || !roots.is_empty())
        && let Some(before) = read(config)?
    {
        let manual = |reason: String| EditError::NeedsManual {
            file: config.clone(),
            reason,
            snippet: "remove the `axle` MCP server and the `# >>> axle >>>` block by hand".into(),
        };
        let mut text = before.clone();
        if has(config, "block") {
            text = remove_block(&text).map_err(|e| manual(e.describe(config)))?;
        }
        if has(config, MCP_KEY) || has(config, MULTI_AGENT_KEY) || !roots.is_empty() {
            let mut doc: DocumentMut = text.parse().map_err(|e: toml_edit::TomlError| {
                manual(format!(
                    "it is not valid TOML ({e}); axl will not rewrite it"
                ))
            })?;
            if has(config, MCP_KEY) {
                remove_mcp(&mut doc);
            }
            if let Some(e) = mine
                .iter()
                .find(|e| e.file == *config && e.key == MULTI_AGENT_KEY)
            {
                let created = e
                    .original
                    .as_ref()
                    .and_then(|o| o.get("created_table"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                remove_multi_agent(&mut doc, created);
            }
            if !roots.is_empty() {
                remove_writable_roots(&mut doc, &roots);
            }
            text = doc.to_string();
        }
        let gone = created(config) && text.trim().is_empty();
        plan.edits.push(FileEdit {
            path: config.clone(),
            before: Some(before),
            after: (!gone).then_some(text),
        });
    }

    let agents = &paths.agents;
    if has(agents, "block")
        && let Some(before) = read(agents)?
    {
        let after = remove_block(&before).map_err(|e| EditError::NeedsManual {
            reason: e.describe(agents),
            snippet: "remove the `# >>> axle >>>` block by hand".into(),
            file: agents.clone(),
        })?;
        let gone = created(agents) && after.trim().is_empty();
        plan.edits.push(FileEdit {
            path: agents.clone(),
            before: Some(before),
            after: (!gone).then_some(after),
        });
    }
    for entry in mine.iter().filter(|e| e.key == "codex-launcher") {
        let file = &entry.file;
        if let Some(before) = read(file)? {
            let after =
                remove_marked_block(&before, LAUNCHER_START, LAUNCHER_END).map_err(|e| {
                    EditError::NeedsManual {
                        reason: launcher_orphan(file, &e),
                        snippet: format!("remove the `{LAUNCHER_START}` block by hand"),
                        file: file.clone(),
                    }
                })?;
            let gone = created(file) && after.trim().is_empty();
            plan.edits.push(FileEdit {
                path: file.clone(),
                before: Some(before),
                after: (!gone).then_some(after),
            });
        }
    }
    Ok(plan)
}

/// Removes `mcp_servers.axle`, and `mcp_servers` itself when that leaves it empty and install
/// is the one that wrote it (an implicit table, or an inline one).
fn remove_mcp(doc: &mut DocumentMut) {
    let empty = match doc.get_mut("mcp_servers") {
        Some(Item::Table(t)) => {
            t.remove("axle");
            t.is_empty() && t.is_implicit()
        }
        Some(Item::Value(toml_edit::Value::InlineTable(t))) => {
            t.remove("axle");
            false
        }
        _ => false,
    };
    if empty {
        doc.remove("mcp_servers");
    }
}

/// Takes `features.multi_agent_v2` out again while it is still the `true` install wrote (a
/// value the user changed since is theirs), and `[features]` too when install created it
/// and nothing else is left in it.
fn remove_multi_agent(doc: &mut DocumentMut, created_table: bool) {
    let empty = match doc.get_mut("features") {
        Some(Item::Table(t)) => {
            if t.get("multi_agent_v2").and_then(Item::as_bool) == Some(true) {
                t.remove("multi_agent_v2");
            }
            t.is_empty()
        }
        Some(Item::Value(toml_edit::Value::InlineTable(t))) => {
            if t.get("multi_agent_v2").and_then(toml_edit::Value::as_bool) == Some(true) {
                t.remove("multi_agent_v2");
            }
            t.is_empty()
        }
        _ => false,
    };
    if empty && created_table {
        doc.remove("features");
    }
}

/// Takes the roots install added out of `sandbox_workspace_write.writable_roots` (the
/// user's stay), the array once empty, and the table too when install created it and
/// nothing else is left in it.
fn remove_writable_roots(doc: &mut DocumentMut, entries: &[&ManifestEntry]) {
    let created = entries.iter().any(|e| {
        e.original
            .as_ref()
            .and_then(|o| o.get("created_table"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    });
    let ours: Vec<&str> = entries
        .iter()
        .map(|e| &e.key[WRITABLE_ROOT_KEY.len()..])
        .collect();
    let Some(table) = doc
        .get_mut("sandbox_workspace_write")
        .and_then(Item::as_table_like_mut)
    else {
        return;
    };
    if let Some(array) = table
        .get_mut("writable_roots")
        .and_then(Item::as_value_mut)
        .and_then(toml_edit::Value::as_array_mut)
    {
        array.retain(|v| !v.as_str().is_some_and(|s| ours.contains(&s)));
        if array.is_empty() {
            table.remove("writable_roots");
        }
    }
    if created && table.is_empty() {
        doc.remove("sandbox_workspace_write");
    }
}

/// `axl status`'s view of `features.multi_agent_v2` in `~/.codex/config.toml`:
/// `on (set by axl)`, `on (yours)`, `off (yours)` or `not set`.
pub fn multi_agent_status(home: &Path, manifest: &Manifest) -> String {
    let file = Paths::new(home).config;
    let text = match std::fs::read_to_string(&file) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return "not set".into(),
        Err(e) => return format!("unknown ({} unreadable: {e})", file.display()),
    };
    let doc: toml::Table = match toml::from_str(&text) {
        Ok(d) => d,
        Err(_) => return format!("unknown ({} is not valid TOML)", file.display()),
    };
    let ours = manifest
        .entries
        .iter()
        .any(|e| e.harness == Harness::Codex && e.file == file && e.key == MULTI_AGENT_KEY);
    match doc.get("features").and_then(|f| f.get("multi_agent_v2")) {
        None => "not set".into(),
        Some(toml::Value::Boolean(true)) if ours => "on (set by axl)".into(),
        Some(toml::Value::Boolean(true)) => "on (yours)".into(),
        Some(toml::Value::Boolean(false)) => "off (yours)".into(),
        Some(v) => format!("{v} (yours; not a boolean)"),
    }
}

// ---------------------------------------------------------------- remote control

/// The manifest key for the remote control `axl install` turned on.
pub const REMOTE_CONTROL_KEY: &str = "codex-remote-control";

/// What the remote-control step of `axl install` did.
#[derive(Debug, Clone, PartialEq)]
pub enum RemoteControl {
    /// Turned on now; the manifest entry to record.
    Enabled(ManifestEntry),
    /// Already on (by the user, or an earlier install).
    AlreadyOn,
    /// The dry run would turn it on.
    WouldEnable,
    /// Not turned on: no consent, no daemon, or the command failed. The note says why and
    /// what to do.
    Off(String),
}

/// Whether a person agreed to turn remote control on: the flag, or a yes on a terminal.
/// `--yes` alone is not consent, since this changes Codex's own behaviour.
pub struct Consent<'a> {
    pub flag: bool,
    pub interactive: bool,
    pub ask: &'a dyn Fn(&str) -> std::io::Result<String>,
}

pub const REMOTE_CONTROL_QUESTION: &str = "Turn on remote control for Codex's app-server \
     daemon, so Axle can wake idle Codex sessions? It changes Codex's daemon settings; \
     `axl uninstall` turns it off again. [y/N]";

/// The remote-control step: with the daemon running and remote control off, runs
/// `codex app-server daemon enable-remote-control` only with consent, and returns the
/// manifest entry that lets uninstall turn it off again.
pub fn remote_control_step(
    bin: &Path,
    codex_home: &Path,
    consent: &Consent<'_>,
    dry_run: bool,
) -> RemoteControl {
    use crate::bridge::adapters::codex::{
        daemon_settings_path, daemon_status, remote_control_enabled,
    };
    match daemon_status(bin) {
        Some(d) if d.running => {}
        _ => {
            return RemoteControl::Off(
                "Codex's app-server daemon is not running, so Axle cannot wake idle Codex \
                 sessions; start Codex with `axl codex` for that"
                    .into(),
            );
        }
    }
    if remote_control_enabled(codex_home) {
        return RemoteControl::AlreadyOn;
    }
    let agreed = consent.flag
        || (consent.interactive
            && (consent.ask)(REMOTE_CONTROL_QUESTION)
                .map(|a| matches!(a.trim().to_ascii_lowercase().as_str(), "y" | "yes"))
                .unwrap_or(false));
    if !agreed {
        return RemoteControl::Off(
            "Codex remote control is off, so Axle cannot wake idle Codex sessions; run \
             `axl install --codex-remote-control` to turn it on"
                .into(),
        );
    }
    if dry_run {
        return RemoteControl::WouldEnable;
    }
    match daemon_command(bin, "enable-remote-control") {
        Ok(()) => RemoteControl::Enabled(ManifestEntry {
            harness: Harness::Codex,
            file: daemon_settings_path(codex_home),
            kind: EntryKind::Setting,
            key: REMOTE_CONTROL_KEY.to_string(),
            original: Some(serde_json::json!({ "remoteControlEnabled": false })),
        }),
        Err(e) => RemoteControl::Off(format!(
            "could not turn on Codex remote control ({e}); run \
             `codex app-server daemon enable-remote-control` yourself"
        )),
    }
}

/// Turns remote control off again when the manifest says install turned it on. `Ok(true)`
/// when it ran.
pub fn undo_remote_control(bin: &Path, manifest: &Manifest) -> Result<bool, String> {
    let ours = manifest
        .entries
        .iter()
        .any(|e| e.harness == Harness::Codex && e.key == REMOTE_CONTROL_KEY);
    if !ours {
        return Ok(false);
    }
    daemon_command(bin, "disable-remote-control").map_err(|e| {
        format!(
            "could not turn off Codex remote control ({e}); run \
             `codex app-server daemon disable-remote-control` yourself"
        )
    })?;
    Ok(true)
}

/// `codex app-server daemon <command>`, which must exit 0.
fn daemon_command(bin: &Path, command: &str) -> Result<(), String> {
    let status = std::process::Command::new(bin)
        .args(["app-server", "daemon", command])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map_err(|e| format!("cannot run {}: {e}", bin.display()))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "codex app-server daemon {command} exited with {status}"
        ))
    }
}
