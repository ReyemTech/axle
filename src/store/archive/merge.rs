//! `axl move --merge`: the rules for importing an archive into a target that already holds
//! data (`docs/superpowers/specs/2026-11-29-move-merge-design.md`).
//!
//! Each archive row goes through [`Merger::row`] before the backend inserts it. The merger
//! rewrites every reference to a row that matched one on the target ([`Merger`]'s remap),
//! shifts sequence numbers past the target's, and looks the row up by its natural key: a
//! match is not inserted ([`Step::Skip`]), and for the tables whose rows carry an id, the
//! source id is remapped to the target's for every later row. The decisions live here once;
//! a backend only provides [`MergeDb`], three small queries on its import transaction.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;

use super::{ArchiveRow, Col, Exported, exported_tables, field_i64, field_str, field_ts, ts_text};
use crate::store::StoreResult;

/// The `actor` of the `setting_events` rows a merge records.
pub const MERGE_ACTOR: &str = "axl move --merge";
/// The most notes a report lists; the rest are counted in `notes_truncated`.
pub const MAX_NOTES: usize = 500;

/// How a merge runs.
#[derive(Debug, Clone, Copy)]
pub struct MergeOptions {
    /// Run the whole import, then roll it back.
    pub dry_run: bool,
    /// When the merge runs: the `at` of the setting decisions it records.
    pub now: OffsetDateTime,
}

/// What became of an archive row that matched a target row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeAction {
    /// The same thing on both sides: the source row folds into the target's.
    Matched,
    /// Both sides had a value; the target's stays.
    KeptTarget,
    /// Both sides had a value; the source's (newer) one replaced the target's.
    TookSource,
}

/// One matched row, for the dry-run summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeNote {
    pub table: String,
    /// The natural key, as a person reads it (`github.com/acme/web`, `user done.auto_ack_days`).
    pub key: String,
    pub action: MergeAction,
    pub detail: String,
}

/// What a merge did (or, for a dry run, would do).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeReport {
    pub dry_run: bool,
    /// Archive rows inserted as new rows, per exported table.
    pub imported: BTreeMap<String, u64>,
    /// Archive rows that matched a target row and were not inserted, per exported table.
    pub matched: BTreeMap<String, u64>,
    /// Rows the merge wrote itself (its settings decisions, the receipts it materialised),
    /// per exported table.
    pub added: BTreeMap<String, u64>,
    /// Rows the merge removed again, per exported table: the cursor of an imported agent
    /// folded into the target's agent of its machine's current name.
    #[serde(default)]
    pub removed: BTreeMap<String, u64>,
    /// Added to every source `messages.seq` (and `agent_cursors.acked_seq`).
    pub message_seq_offset: i64,
    /// Added to every source `setting_events.seq`.
    pub setting_seq_offset: i64,
    pub notes: Vec<MergeNote>,
    pub notes_truncated: u64,
}

/// The queries a merge needs on the import's transaction.
#[async_trait]
pub trait MergeDb: Send {
    /// `cols` of the first row of `table` whose `by` columns equal `values`'s, in
    /// `order_by` order (empty: any). With `nulls_match` a NULL equals a NULL; without it a
    /// NULL in `values` matches nothing (as a unique index treats NULLs).
    async fn find(
        &mut self,
        table: &'static str,
        cols: &[(&'static str, Col)],
        by: &[(&'static str, Col)],
        values: &ArchiveRow,
        nulls_match: bool,
        order_by: &'static str,
    ) -> StoreResult<Option<ArchiveRow>>;
    /// Sets `set` columns of the rows of `table` whose `by` columns equal `values`'s.
    async fn update(
        &mut self,
        table: &'static str,
        set: &[(&'static str, Col)],
        by: &[(&'static str, Col)],
        values: &ArchiveRow,
    ) -> StoreResult<()>;
    /// The highest value of `col` any scope has used, 0 when none has: `MAX(col)` of
    /// `table`, and on Postgres also the column's identity sequence, which every scope
    /// shares (row-level security hides other scopes' rows, not their numbers).
    async fn max_of(&mut self, table: &'static str, col: &'static str) -> StoreResult<i64>;
    /// Gives `agent` a receipt for every project or task message still due to it (the
    /// store's own "pending" rule), as a project merge does before moving cursors. Returns the
    /// receipts written.
    async fn materialize_receipts(&mut self, agent: &str) -> StoreResult<u64>;
    /// The tokens of `agent`'s sessions, distinct.
    async fn agent_tokens(&mut self, agent: &str) -> StoreResult<Vec<String>>;
    /// Folds agent `from` into `into` exactly as a host rename does (the store's
    /// `fold_agent`, after materialising both agents' due mail). Returns the receipts it
    /// wrote and the cursor rows it removed.
    async fn fold_agent(
        &mut self,
        from: &str,
        into: &str,
        now: OffsetDateTime,
    ) -> StoreResult<(u64, u64)>;
    /// Live agents (no `merged_into`) named `host` that have sessions of `token`, as
    /// `{id, project_id, host, harness}` rows.
    async fn live_agents_of(&mut self, token: &str, host: &str) -> StoreResult<Vec<ArchiveRow>>;
    /// Moves agent `a.from` to host name `a.to` exactly as a host rename does (the store's
    /// `rename_agent`, shared with `rename_host`). Returns the agent it now is and the change
    /// in rows per exported table.
    async fn rename_agent(
        &mut self,
        a: &AgentMove,
        now: OffsetDateTime,
    ) -> StoreResult<(String, BTreeMap<String, i64>)>;
    /// Open tasks asking for host `host`.
    async fn tasks_asking_for(&mut self, host: &str) -> StoreResult<Vec<HostTask>>;
    /// Open task `task`, asking for host `from`, asks for `to`, once no live agent that could
    /// claim it is named `from` (the store's `retarget_eligible_host`, which `rename_host`
    /// runs for every task at once).
    async fn retarget_task_host(&mut self, task: &str, from: &str, to: &str) -> StoreResult<()>;
    /// `token`'s host aliases, `(old name, name)`.
    async fn token_aliases(&mut self, token: &str) -> StoreResult<Vec<(String, String)>>;
    /// Points `token`'s alias of `host` at `to`, or removes it (`None`).
    async fn set_token_alias(
        &mut self,
        token: &str,
        host: &str,
        to: Option<&str>,
    ) -> StoreResult<()>;
    /// Sets `col` (a `ty` column) of `table` to `to` wherever it is `from`.
    async fn replace(
        &mut self,
        table: &'static str,
        col: &'static str,
        ty: Col,
        from: &str,
        to: &str,
    ) -> StoreResult<()>;
}

/// The tables whose rows can fold into a target row, so their ids can be remapped.
pub const REMAPPABLE: &[&str] = &[
    "projects",
    "tokens",
    "agents",
    "usage_records",
    "delivery_signals",
    "standing_jobs",
];

/// How a reference is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefKind {
    /// The column's whole value is the id (a UUID column, or text such as `settings.scope`).
    Column,
    /// Ids anywhere inside a JSON column.
    Json,
}

/// Every column of an exported table that refers to a row of another (or the same) table,
/// foreign key or not, with the tables it may name. `tests/store_archive_merge.rs` checks
/// that every UUID column of every exported table is either a row's own `id`, listed here,
/// or in [`NOT_REFERENCES`], and that every foreign key in the schema is listed here: a new
/// reference cannot miss a remap.
pub const REFERENCES: &[(&str, &str, &[&str], RefKind)] = {
    use RefKind::{Column as C, Json as J};
    &[
        ("projects", "merged_into", &["projects"], C),
        ("project_aliases", "project_id", &["projects"], C),
        ("project_forge_repos", "project_id", &["projects"], C),
        ("standing_jobs", "project_id", &["projects"], C),
        ("project_task_sources", "project_id", &["projects"], C),
        (
            "project_task_sources",
            "standing_job_id",
            &["standing_jobs"],
            C,
        ),
        ("tokens", "replaced_by", &["tokens"], C),
        ("host_aliases", "token_id", &["tokens"], C),
        ("host_releases", "token_id", &["tokens"], C),
        ("agents", "project_id", &["projects"], C),
        ("agents", "merged_into", &["agents"], C),
        ("agent_cursors", "agent_id", &["agents"], C),
        ("agent_cursors", "project_id", &["projects"], C),
        ("sessions", "agent_id", &["agents"], C),
        ("sessions", "token_id", &["tokens"], C),
        ("sessions", "wake_task_id", &["tasks"], C),
        ("session_tools", "session_id", &["sessions"], C),
        ("tasks", "project_id", &["projects"], C),
        ("tasks", "parent_id", &["tasks"], C),
        ("tasks", "owner_session_id", &["sessions"], C),
        ("tasks", "pushed_session", &["sessions"], C),
        ("tasks", "owner_agent_id", &["agents"], C),
        ("tasks", "created_by_agent_id", &["agents"], C),
        ("tasks", "created_by_session_id", &["sessions"], C),
        ("tasks", "token_id", &["tokens"], C),
        ("tasks", "waiting_task_id", &["tasks"], C),
        ("tasks", "origin_task_id", &["tasks"], C),
        ("tasks", "request_chain", &["projects"], J),
        ("tasks", "standing_job_id", &["standing_jobs"], C),
        ("task_projects", "task_id", &["tasks"], C),
        ("task_projects", "project_id", &["projects"], C),
        ("task_links", "task_id", &["tasks"], C),
        ("task_links", "target_id", &["tasks"], C),
        ("task_events", "task_id", &["tasks"], C),
        ("task_events", "actor_agent_id", &["agents"], C),
        ("task_events", "actor_session_id", &["sessions"], C),
        ("task_events", "token_id", &["tokens"], C),
        // Payloads name tasks, projects and agents of the time.
        (
            "task_events",
            "payload",
            &["tasks", "projects", "agents"],
            J,
        ),
        ("external_refs", "task_id", &["tasks"], C),
        ("external_refs", "project_id", &["projects"], C),
        // Source identity is a composite natural key (source, host, external_id), not a
        // database UUID. Preserve its three columns when moving the dependent effect row.
        ("task_source_effects", "source", &["external_refs"], C),
        ("task_source_effects", "host", &["external_refs"], C),
        ("task_source_effects", "external_id", &["external_refs"], C),
        ("task_workspaces", "task_id", &["tasks"], C),
        ("task_workspaces", "pin_session", &["sessions"], C),
        ("file_reservations", "task_id", &["tasks"], C),
        ("file_reservations", "agent_id", &["agents"], C),
        ("delegations", "session_id", &["sessions"], C),
        ("delegations", "agent_id", &["agents"], C),
        ("delegations", "project_id", &["projects"], C),
        ("delegations", "task_id", &["tasks"], C),
        ("session_handoffs", "project_id", &["projects"], C),
        ("session_handoffs", "agent_id", &["agents"], C),
        ("session_handoffs", "session_id", &["sessions"], C),
        ("session_handoffs", "to_session_id", &["sessions"], C),
        ("session_handoffs", "task_id", &["tasks"], C),
        ("messages", "project_id", &["projects"], C),
        ("messages", "from_agent_id", &["agents"], C),
        ("messages", "from_session_id", &["sessions"], C),
        ("messages", "token_id", &["tokens"], C),
        (
            "messages",
            "to_id",
            &["agents", "projects", "sessions", "tasks"],
            C,
        ),
        ("messages", "task_id", &["tasks"], C),
        ("messages", "reply_to", &["messages"], C),
        ("message_recipients", "message_id", &["messages"], C),
        ("message_recipients", "recipient_agent_id", &["agents"], C),
        (
            "message_recipients",
            "recipient_session_id",
            &["sessions"],
            C,
        ),
        (
            "message_recipients",
            "acked_by_session_id",
            &["sessions"],
            C,
        ),
        ("settings", "scope", &["projects"], C),
        ("setting_events", "scope", &["projects"], C),
        ("usage_records", "session_id", &["sessions"], C),
        ("usage_records", "agent_id", &["agents"], C),
        ("usage_records", "project_id", &["projects"], C),
        ("usage_records", "token_id", &["tokens"], C),
        ("usage_allocations", "usage_id", &["usage_records"], C),
        ("usage_allocations", "task_id", &["tasks"], C),
        ("project_wake_settings", "project_id", &["projects"], C),
        ("runners", "projects", &["projects"], J),
        ("wake_attempts", "task_id", &["tasks"], C),
        ("wake_attempts", "session_id", &["sessions"], C),
        ("wake_attempts", "from_agent_id", &["agents"], C),
        ("wake_attempts", "runner_id", &["runners"], C),
        ("pending_wakes", "session_id", &["sessions"], C),
        ("pending_wakes", "task_id", &["tasks"], C),
        ("pending_wakes", "from_agent_id", &["agents"], C),
        ("project_delivery", "project_id", &["projects"], C),
        ("task_prs", "task_id", &["tasks"], C),
        ("task_prs", "project_id", &["projects"], C),
        ("task_prs", "stacked_on_task", &["tasks"], C),
        ("pending_pr_merges", "task_id", &["task_prs"], C),
        ("pending_pr_merges", "pr_url", &["task_prs"], C),
        ("untracked_prs", "project_id", &["projects"], C),
        ("untracked_prs", "adopted_task", &["tasks"], C),
        ("review_findings", "task_id", &["tasks"], C),
        ("project_findings", "project_id", &["projects"], C),
        ("project_findings", "task_id", &["tasks"], C),
        ("project_findings", "author_agent_id", &["agents"], C),
        (
            "project_findings",
            "superseded_by",
            &["project_findings"],
            C,
        ),
        (
            "project_finding_events",
            "finding_id",
            &["project_findings"],
            C,
        ),
        ("project_finding_events", "agent_id", &["agents"], C),
        ("process_observations", "task_id", &["tasks"], C),
        ("delivery_merges", "project_id", &["projects"], C),
        ("merge_queue_events", "project_id", &["projects"], C),
        ("delivery_merge_hunks", "repo", &["delivery_merge_files"], C),
        (
            "delivery_merge_hunks",
            "number",
            &["delivery_merge_files"],
            C,
        ),
        ("delivery_merge_hunks", "path", &["delivery_merge_files"], C),
        ("delivery_waits", "task_id", &["tasks"], C),
        ("task_stages", "task_id", &["tasks"], C),
        ("task_spans", "task_id", &["tasks"], C),
        ("task_stages", "signal_id", &["delivery_signals"], C),
        ("delivery_signals", "project_id", &["projects"], C),
        ("delivery_versions", "project_id", &["projects"], C),
        ("delivery_versions", "task_ids", &["tasks"], J),
    ]
};

/// Every unique key (primary key, unique constraint or unique index) of an exported table
/// that includes a reference to a remappable table, so a remap can make two rows equal on
/// it, with what the merge does then. `tests/store_archive_merge.rs` reads the unique keys
/// from the schema and fails when one that includes such a reference is not listed here.
pub const COLLISIONS: &[(&str, &[&str], &str)] = &[
    (
        "host_aliases",
        &["token_id", "host"],
        "the alias already there (the target's) is kept",
    ),
    (
        "agents",
        &["project_id", "host", "harness"],
        "folds into the row already there (its survivor)",
    ),
    (
        "agent_cursors",
        &["agent_id", "project_id"],
        "the higher cursor wins, after the lower side's due mail became receipts",
    ),
    (
        "task_projects",
        &["task_id", "project_id"],
        "dropped: the participation is already recorded (or is the task's lead project)",
    ),
    (
        "message_recipients",
        &["message_id", "recipient_agent_id", "recipient_session_id"],
        "one receipt, with the earliest delivered, read and acked times of the two",
    ),
    (
        "settings",
        &["scope", "key"],
        "the newer value wins, the decision recorded in setting_events",
    ),
    (
        "usage_allocations",
        &["usage_id", "task_id"],
        "a folded usage record's source allocations are dropped",
    ),
    (
        "project_wake_settings",
        &["project_id"],
        "the newer row wins",
    ),
    (
        "standing_jobs",
        &["project_id", "name"],
        "folds into the target's job of the same name",
    ),
    (
        "project_task_sources",
        &["project_id", "source", "host"],
        "the newer source configuration wins",
    ),
    (
        "pending_wakes",
        &["session_id", "task_id"],
        "the target's pending wake is kept",
    ),
    (
        "pending_wakes",
        &["session_id"],
        "the target's taskless inbox wake is kept",
    ),
    ("project_delivery", &["project_id"], "the newer row wins"),
    (
        "project_findings",
        &["project_id", "kind", "fold_key", "status"],
        "the target's open note is kept; the imported one arrives superseded",
    ),
    (
        "delivery_signals",
        &["project_id", "delivery_id"],
        "folds into the signal already there",
    ),
    (
        "delivery_versions",
        &["project_id", "version"],
        "the release record already there is kept",
    ),
    (
        "forge_accounts",
        &["forge", "host", "external_id"],
        "the target's installation binding is kept",
    ),
    (
        "forge_credentials",
        &["forge", "host", "kind", "purpose"],
        "the target's current credential is kept; store the imported one again if wanted",
    ),
];

/// UUID columns that name no row of an exported table, with why.
pub const NOT_REFERENCES: &[(&str, &str, &str)] = &[
    (
        "wake_attempts",
        "run_id",
        "the headless run's own id, which no table holds",
    ),
    (
        "delivery_signals",
        "claim_token",
        "the token of the report holding the claim, which no table holds",
    ),
];

fn position(table: &str) -> usize {
    exported_tables()
        .position(|(t, _)| t == table)
        .unwrap_or(usize::MAX)
}

/// The column references a row's own rewrite cannot reach: they point at a remappable table
/// that is imported at the same point or later (a self-reference, or `task_stages.signal_id`
/// before `delivery_signals`), so the row is in before the match that remaps the id is made.
/// After every row is in, each remap is applied to these with an UPDATE.
pub fn late_references() -> Vec<(&'static str, &'static str, &'static str)> {
    let mut out = Vec::new();
    for (table, col, targets, kind) in REFERENCES {
        if *kind != RefKind::Column {
            continue;
        }
        for target in *targets {
            if REMAPPABLE.contains(target) && position(table) <= position(target) {
                out.push((*table, *col, *target));
            }
        }
    }
    out
}

/// What the backend does with a row after [`Merger::row`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Insert,
    /// It matched a target row: not inserted.
    Skip,
}

const ID: &[(&str, Col)] = &[("id", Col::Uuid)];
const LINK: &[(&str, Col)] = &[("id", Col::Uuid), ("merged_into", Col::Uuid)];

/// The column through which a retired row of `table` names the row that replaced it: a
/// project folded into another, an agent folded by a merge or a host rename. A match on a
/// retired row resolves to its survivor, the row the target's own reads resolve to.
/// (A token's `replaced_by` is no such redirect: a hash names exactly one token.)
pub fn redirect(table: &str) -> Option<&'static str> {
    match table {
        "projects" | "agents" => Some("merged_into"),
        _ => None,
    }
}

/// The id of the live row `found` (selected with [`LINK`]) resolves to.
async fn survivor(
    db: &mut dyn MergeDb,
    table: &'static str,
    mut found: ArchiveRow,
) -> StoreResult<String> {
    if redirect(table).is_some() {
        for _ in 0..32 {
            let Some(next) = s(&found, "merged_into").map(str::to_string) else {
                break;
            };
            match db
                .find(table, LINK, ID, &one("id", &next), false, "")
                .await?
            {
                Some(t) => found = t,
                None => break,
            }
        }
    }
    Ok(s(&found, "id").unwrap_or_default().to_string())
}

const CURSOR_KEY: &[(&str, Col)] = &[("agent_id", Col::Uuid), ("project_id", Col::Uuid)];

/// An open task that asks for a host ([`MergeDb::tasks_asking_for`]).
#[derive(Debug, Clone)]
pub struct HostTask {
    pub id: String,
    /// The harness it asks for, if any.
    pub harness: Option<String>,
    /// Every project it runs in: its own, then those of `task_projects`.
    pub projects: Vec<String>,
}

/// One agent's move to another host name ([`MergeDb::rename_agent`]).
#[derive(Debug, Clone)]
pub struct AgentMove {
    pub from: String,
    pub project: Option<String>,
    pub host: String,
    pub harness: String,
    pub to: String,
    /// The tokens whose sessions move when `shared`.
    pub tokens: Vec<String>,
    /// Sessions of other tokens stay on `from`: only `tokens`' live state moves.
    pub shared: bool,
}

/// The name `host` ends at, following `aliases` (old name → name); `host` itself when it has
/// none. Stops after as many steps as there are aliases, so a cycle cannot loop.
fn chain_end(aliases: &BTreeMap<String, String>, host: &str) -> String {
    let mut at = host.to_string();
    for _ in 0..=aliases.len() {
        match aliases.get(&at) {
            Some(next) if *next != at => at = next.clone(),
            _ => break,
        }
    }
    at
}

/// The cycle `host` lies on in `aliases`, in order from `host`, if it lies on one.
fn alias_cycle(aliases: &BTreeMap<String, String>, host: &str) -> Option<Vec<String>> {
    let mut path = vec![host.to_string()];
    let mut at = host.to_string();
    for _ in 0..=aliases.len() {
        let next = aliases.get(&at)?;
        if next == host {
            return Some(path);
        }
        if path.contains(next) {
            return None; // a cycle, but not through `host`
        }
        path.push(next.clone());
        at = next.clone();
    }
    None
}

/// An agent's old name left its project as a whole ([`Merger::settle_hosts`]): the agent,
/// of `harness`, is now named `to` there.
struct NameLeft {
    project: String,
    harness: String,
    from: String,
    to: String,
}

/// Where an agent's token groups go ([`Merger::settle_hosts`]).
struct HostPlan {
    agent: NewAgent,
    /// Inserted by this merge (it may be renamed in place).
    imported: bool,
    /// Tokens that keep its name.
    staying: usize,
    total: usize,
    /// New name → the tokens that give it.
    moves: BTreeMap<String, Vec<String>>,
}

/// A source agent the merge inserted under its own id.
struct NewAgent {
    id: String,
    project: Option<String>,
    host: String,
    harness: String,
}

/// The cursors that land on one `agent_cursors` row.
struct CursorCollapse {
    /// Where the row ends: the highest cutoff of all of them.
    highest: i64,
    /// Each source cursor's cutoff (shifted).
    source: Vec<i64>,
}

/// How far an import moves the database-wide sequence numbers of the archive's rows, so
/// they never collide with a number any scope of the target has used: `messages.seq` and
/// `agent_cursors.acked_seq` by `message`, `setting_events.seq` by `setting`. A merge and a
/// plain import both apply it; with one scope and an empty target it is zero.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SeqShift {
    pub message: i64,
    pub setting: i64,
}

impl SeqShift {
    /// The target's highest used numbers (`MergeDb::max_of`), read on the import's
    /// transaction under its locks.
    pub async fn read(db: &mut dyn MergeDb) -> StoreResult<Self> {
        Ok(Self {
            message: db.max_of("messages", "seq").await?,
            setting: db.max_of("setting_events", "seq").await?,
        })
    }

    /// Shifts `row`'s sequence column if `table` has one, returning its new value; `None`
    /// for every other table.
    pub fn apply(&self, table: &str, row: &mut ArchiveRow) -> StoreResult<Option<i64>> {
        let (col, by) = match table {
            "messages" => ("seq", self.message),
            "agent_cursors" => ("acked_seq", self.message),
            "setting_events" => ("seq", self.setting),
            _ => return Ok(None),
        };
        let n = field_i64(row, table, col)?.unwrap_or(0) + by;
        row.insert(col.to_string(), Value::from(n));
        Ok(Some(n))
    }
}

/// The state of one merge.
pub struct Merger {
    opts: MergeOptions,
    /// Source id → target id, for every row that folded into a target row.
    remap: HashMap<String, String>,
    /// The same remaps with the table each was made in, in order.
    remapped: Vec<(&'static str, String, String)>,
    shift: SeqShift,
    max_setting_seq: i64,
    /// Target ids of the usage records source records folded into.
    folded_usage: HashSet<String>,
    /// Source PR links the target already owns, keyed by source task and URL.
    skipped_prs: HashSet<(String, String)>,
    /// Project id (either side's) → key, for readable notes.
    project_keys: HashMap<String, String>,
    matched: BTreeMap<String, u64>,
    notes: Vec<MergeNote>,
    notes_truncated: u64,
    /// The settings decisions, appended to `setting_events` at the end.
    events: Vec<ArchiveRow>,
    /// Rows the merge wrote itself, per table (receipts it materialised).
    added: BTreeMap<String, u64>,
    /// Every cursor row the archive reached, `(agent, project)` after the remaps.
    cursors: BTreeMap<(String, String), CursorCollapse>,
    /// Source agents inserted under their own id, for [`Self::settle_hosts`].
    new_agents: Vec<NewAgent>,
    /// Per token, its aliases (old name → name) as the merge leaves them.
    alias_maps: BTreeMap<String, BTreeMap<String, String>>,
    /// `(token, old host)` of each host alias the merge added, for [`Self::settle_hosts`].
    new_aliases: Vec<(String, String)>,
    removed: BTreeMap<String, u64>,
}

fn s<'a>(row: &'a ArchiveRow, col: &str) -> Option<&'a str> {
    row.get(col).and_then(Value::as_str)
}

fn one(col: &str, value: &str) -> ArchiveRow {
    let mut r = ArchiveRow::new();
    r.insert(col.to_string(), Value::String(value.to_string()));
    r
}

fn rewrite_json(v: &mut Value, remap: &HashMap<String, String>) {
    match v {
        Value::String(s) => {
            if let Some(to) = remap.get(s.as_str()) {
                *s = to.clone();
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|i| rewrite_json(i, remap)),
        Value::Object(map) => map.values_mut().for_each(|i| rewrite_json(i, remap)),
        _ => {}
    }
}

impl Merger {
    /// Reads the target's sequence maxima, the offsets every source seq moves by.
    pub async fn start(db: &mut dyn MergeDb, opts: MergeOptions) -> StoreResult<Self> {
        let shift = SeqShift::read(db).await?;
        Ok(Self {
            opts,
            remap: HashMap::new(),
            remapped: Vec::new(),
            shift,
            max_setting_seq: shift.setting,
            folded_usage: HashSet::new(),
            skipped_prs: HashSet::new(),
            project_keys: HashMap::new(),
            matched: exported_tables().map(|(t, _)| (t.to_string(), 0)).collect(),
            notes: Vec::new(),
            notes_truncated: 0,
            events: Vec::new(),
            added: exported_tables().map(|(t, _)| (t.to_string(), 0)).collect(),
            cursors: BTreeMap::new(),
            new_agents: Vec::new(),
            alias_maps: BTreeMap::new(),
            new_aliases: Vec::new(),
            removed: exported_tables().map(|(t, _)| (t.to_string(), 0)).collect(),
        })
    }

    /// The target id a source id now stands for (itself when it did not fold).
    pub fn resolve(&self, id: uuid::Uuid) -> uuid::Uuid {
        self.remap
            .get(&id.to_string())
            .and_then(|t| uuid::Uuid::parse_str(t).ok())
            .unwrap_or(id)
    }

    fn note(&mut self, table: &str, key: String, action: MergeAction, detail: String) {
        if self.notes.len() < MAX_NOTES {
            self.notes.push(MergeNote {
                table: table.to_string(),
                key,
                action,
                detail,
            });
        } else {
            self.notes_truncated += 1;
        }
    }

    /// A project id as a person reads it: its key when this merge has seen it.
    fn project_text(&self, id: Option<&str>) -> String {
        match id {
            None => String::new(),
            Some(id) => self
                .project_keys
                .get(id)
                .cloned()
                .unwrap_or_else(|| id.to_string()),
        }
    }

    /// A settings scope: `user`, or the project's key.
    fn scope_text(&self, scope: &str) -> String {
        if uuid::Uuid::parse_str(scope).is_ok() {
            self.project_text(Some(scope))
        } else {
            scope.to_string()
        }
    }

    /// Rewrites every reference in `row` to a folded row's id: UUID columns, text columns
    /// whose whole value is such an id (`settings.scope`), and strings inside JSON columns.
    fn rewrite(&self, spec: &Exported, row: &mut ArchiveRow) {
        if self.remap.is_empty() {
            return;
        }
        for (col, ty) in spec.columns {
            let Some(v) = row.get_mut(*col) else {
                continue;
            };
            match ty {
                Col::Uuid | Col::Text => {
                    if let Value::String(s) = v
                        && let Some(to) = self.remap.get(s.as_str())
                    {
                        *s = to.clone();
                    }
                }
                Col::Json => rewrite_json(v, &self.remap),
                _ => {}
            }
        }
    }

    /// Prepares one archive row for the target; see the module docs.
    pub async fn row(
        &mut self,
        db: &mut dyn MergeDb,
        table: &'static str,
        spec: &'static Exported,
        row: &mut ArchiveRow,
    ) -> StoreResult<Step> {
        self.rewrite(spec, row);
        let step = match table {
            "projects" => self.project(db, row).await?,
            "tokens" => {
                let by: &[(&str, Col)] = &[("hash", Col::Text)];
                match self.fold(db, table, by, row, false).await? {
                    None => Step::Insert,
                    Some(to) => {
                        let label = s(row, "label").unwrap_or("").to_string();
                        self.note(
                            table,
                            label,
                            MergeAction::Matched,
                            format!("→ existing {to}"),
                        );
                        Step::Skip
                    }
                }
            }
            "host_aliases" => {
                let by: &[(&str, Col)] = &[("token_id", Col::Uuid), ("host", Col::Text)];
                let cols: &[(&str, Col)] = &[("to_host", Col::Text)];
                match db.find(table, cols, by, row, false, "").await? {
                    None => {
                        if let (Some(t), Some(h)) = (s(row, "token_id"), s(row, "host")) {
                            self.new_aliases.push((t.to_string(), h.to_string()));
                        }
                        Step::Insert
                    }
                    Some(found) => {
                        let (theirs, ours) = (s(&found, "to_host"), s(row, "to_host"));
                        let detail = if theirs == ours {
                            "already on the target".to_string()
                        } else {
                            format!(
                                "the target's name {} is kept (the source's was {})",
                                theirs.unwrap_or(""),
                                ours.unwrap_or("")
                            )
                        };
                        let host = s(row, "host").unwrap_or("").to_string();
                        self.note(table, host, MergeAction::KeptTarget, detail);
                        Step::Skip
                    }
                }
            }
            "agents" => {
                let by: &[(&str, Col)] = &[
                    ("project_id", Col::Uuid),
                    ("host", Col::Text),
                    ("harness", Col::Text),
                ];
                match self.fold(db, table, by, row, true).await? {
                    None => {
                        if let (Some(id), Some(host), Some(harness)) =
                            (s(row, "id"), s(row, "host"), s(row, "harness"))
                        {
                            self.new_agents.push(NewAgent {
                                id: id.to_string(),
                                project: s(row, "project_id").map(str::to_string),
                                host: host.to_string(),
                                harness: harness.to_string(),
                            });
                        }
                        Step::Insert
                    }
                    Some(to) => {
                        let key = self.agent_text(row);
                        self.note(table, key, MergeAction::Matched, format!("→ existing {to}"));
                        Step::Skip
                    }
                }
            }
            "agent_cursors" => self.cursor(db, row).await?,
            "messages" => {
                self.shift.apply(table, row)?;
                Step::Insert
            }
            "message_recipients" => self.receipt(db, row).await?,
            "task_projects" => {
                // Two source projects folded into one target project, or into the task's
                // own lead project: the participation is already recorded.
                let by: &[(&str, Col)] = &[("task_id", Col::Uuid), ("project_id", Col::Uuid)];
                let lead: &[(&str, Col)] = &[("id", Col::Uuid), ("project_id", Col::Uuid)];
                let mut task = ArchiveRow::new();
                task.insert(
                    "id".into(),
                    row.get("task_id").cloned().unwrap_or(Value::Null),
                );
                task.insert(
                    "project_id".into(),
                    row.get("project_id").cloned().unwrap_or(Value::Null),
                );
                if db.find(table, by, by, row, false, "").await?.is_some()
                    || db
                        .find("tasks", ID, lead, &task, false, "")
                        .await?
                        .is_some()
                {
                    Step::Skip
                } else {
                    Step::Insert
                }
            }
            "settings" => self.setting(db, row).await?,
            "setting_events" => {
                let seq = self.shift.apply(table, row)?.unwrap_or_default();
                self.max_setting_seq = self.max_setting_seq.max(seq);
                Step::Insert
            }
            "usage_records" => {
                let by: &[(&str, Col)] = &[("harness", Col::Text), ("dedupe_key", Col::Text)];
                match self.fold(db, table, by, row, false).await? {
                    None => Step::Insert,
                    Some(to) => {
                        self.folded_usage.insert(to);
                        Step::Skip
                    }
                }
            }
            // A folded usage record keeps the target's allocation: its cost is not split twice.
            "usage_allocations" => match s(row, "usage_id") {
                Some(u) if self.folded_usage.contains(u) => Step::Skip,
                _ => Step::Insert,
            },
            "project_wake_settings" | "project_delivery" => {
                let by: &[(&str, Col)] = &[("project_id", Col::Uuid)];
                let key = self.project_text(s(row, "project_id"));
                self.newer_wins(db, table, spec, by, row, key).await?
            }
            "standing_jobs" => {
                let by: &[(&str, Col)] = &[("project_id", Col::Uuid), ("name", Col::Text)];
                match self.fold(db, table, by, row, false).await? {
                    None => Step::Insert,
                    Some(_) => Step::Skip,
                }
            }
            "project_task_sources" => {
                let by: &[(&str, Col)] = &[
                    ("project_id", Col::Uuid),
                    ("source", Col::Text),
                    ("host", Col::Text),
                ];
                let key = format!(
                    "{} {} {}",
                    self.project_text(s(row, "project_id")),
                    s(row, "source").unwrap_or(""),
                    s(row, "host").unwrap_or("")
                );
                self.newer_wins(db, table, spec, by, row, key).await?
            }
            "server_settings" => {
                let by: &[(&str, Col)] = &[("id", Col::Int)];
                self.newer_wins(db, table, spec, by, row, "server".to_string())
                    .await?
            }
            "delivery_signals" => {
                let by: &[(&str, Col)] = &[("project_id", Col::Uuid), ("delivery_id", Col::Text)];
                match self.fold(db, table, by, row, false).await? {
                    None => Step::Insert,
                    Some(_) => Step::Skip,
                }
            }
            "delivery_versions" => {
                let by: &[(&str, Col)] = &[("project_id", Col::Uuid), ("version", Col::Text)];
                let cols: &[(&str, Col)] = &[("version", Col::Text)];
                match db.find(table, cols, by, row, false, "").await? {
                    None => Step::Insert,
                    Some(_) => {
                        let key = format!(
                            "{} {}",
                            self.project_text(s(row, "project_id")),
                            s(row, "version").unwrap_or("")
                        );
                        self.note(
                            table,
                            key,
                            MergeAction::KeptTarget,
                            "the target's release record is kept".into(),
                        );
                        Step::Skip
                    }
                }
            }
            "pending_wakes" => {
                let by: &[(&str, Col)] = &[("session_id", Col::Uuid), ("task_id", Col::Uuid)];
                if db.find(table, by, by, row, true, "").await?.is_some() {
                    Step::Skip
                } else {
                    Step::Insert
                }
            }
            "project_forge_repos" => {
                let by: &[(&str, Col)] = &[
                    ("forge", Col::Text),
                    ("host", Col::Text),
                    ("account_external_id", Col::Text),
                    ("repo_id", Col::Int),
                ];
                let cols: &[(&str, Col)] = &[("project_id", Col::Uuid)];
                match db.find(table, cols, by, row, false, "").await? {
                    None => Step::Insert,
                    Some(_) => {
                        let key = format!(
                            "{} {} {} {}",
                            s(row, "forge").unwrap_or(""),
                            s(row, "host").unwrap_or(""),
                            s(row, "account_external_id").unwrap_or(""),
                            s(row, "full_name").unwrap_or("")
                        );
                        self.note(
                            table,
                            key,
                            MergeAction::KeptTarget,
                            "the target's repository link is kept".into(),
                        );
                        Step::Skip
                    }
                }
            }
            "forge_accounts" => {
                let by: &[(&str, Col)] = &[
                    ("forge", Col::Text),
                    ("host", Col::Text),
                    ("external_id", Col::Text),
                ];
                match db.find(table, ID, by, row, false, "").await? {
                    None => Step::Insert,
                    Some(_) => {
                        let key = format!(
                            "{} {} {}",
                            s(row, "forge").unwrap_or(""),
                            s(row, "host").unwrap_or(""),
                            s(row, "external_id").unwrap_or("")
                        );
                        self.note(
                            table,
                            key,
                            MergeAction::KeptTarget,
                            "the target's installation binding is kept".into(),
                        );
                        Step::Skip
                    }
                }
            }
            // A revoked row is history and never collides; a current one collides with the
            // target's current credential of the same slot, which is kept.
            "forge_credentials" if s(row, "status") != Some("revoked") => {
                let by: &[(&str, Col)] = &[
                    ("forge", Col::Text),
                    ("host", Col::Text),
                    ("kind", Col::Text),
                    ("purpose", Col::Text),
                ];
                let cols: &[(&str, Col)] = &[("status", Col::Text)];
                // Current rows sort first (false before true on both backends).
                let found = db
                    .find(table, cols, by, row, false, "status = 'revoked'")
                    .await?;
                match found {
                    Some(t) if s(&t, "status") != Some("revoked") => {
                        let key = format!(
                            "{} {} {} {}",
                            s(row, "forge").unwrap_or(""),
                            s(row, "host").unwrap_or(""),
                            s(row, "kind").unwrap_or(""),
                            s(row, "purpose").unwrap_or("")
                        );
                        self.note(
                            table,
                            key,
                            MergeAction::KeptTarget,
                            "the target's current credential is kept; store the imported \
                             one again if wanted"
                                .into(),
                        );
                        Step::Skip
                    }
                    _ => Step::Insert,
                }
            }
            "task_prs" => self.task_pr(db, row).await?,
            // One open note per project, kind and fold key: the target's stays open.
            "project_findings" if s(row, "status") == Some("open") => {
                let by: &[(&str, Col)] = &[
                    ("project_id", Col::Uuid),
                    ("kind", Col::Text),
                    ("fold_key", Col::Text),
                    ("status", Col::Text),
                ];
                if db.find(table, ID, by, row, false, "").await?.is_some() {
                    row.insert("status".into(), Value::String("superseded".into()));
                    let key = format!(
                        "{} {}",
                        self.project_text(s(row, "project_id")),
                        s(row, "fold_key").unwrap_or("")
                    );
                    self.note(
                        table,
                        key,
                        MergeAction::KeptTarget,
                        "the target's open note is kept; the imported one is superseded".into(),
                    );
                }
                Step::Insert
            }
            "pending_pr_merges" => {
                // The source PR link can be skipped when the target already owns it.
                let skipped = s(row, "task_id")
                    .zip(s(row, "pr_url"))
                    .is_some_and(|(task, url)| {
                        self.skipped_prs
                            .contains(&(task.to_owned(), url.to_owned()))
                    });
                if skipped { Step::Skip } else { Step::Insert }
            }
            _ => Step::Insert,
        };
        if step == Step::Skip {
            *self.matched.entry(table.to_string()).or_default() += 1;
        }
        Ok(step)
    }

    /// Looks `row` up by `by` and, on a match, remaps its id to the target row's.
    async fn fold(
        &mut self,
        db: &mut dyn MergeDb,
        table: &'static str,
        by: &[(&'static str, Col)],
        row: &ArchiveRow,
        nulls_match: bool,
    ) -> StoreResult<Option<String>> {
        let cols = if redirect(table).is_some() { LINK } else { ID };
        let Some(found) = db.find(table, cols, by, row, nulls_match, "").await? else {
            return Ok(None);
        };
        let to = survivor(db, table, found).await?;
        if let Some(from) = s(row, "id") {
            self.remap_id(table, from, &to);
        }
        Ok(Some(to))
    }

    fn remap_id(&mut self, table: &'static str, from: &str, to: &str) {
        self.remap.insert(from.to_string(), to.to_string());
        self.remapped
            .push((table, from.to_string(), to.to_string()));
    }

    /// After every row is in: each remap reaches the references imported before the match
    /// was made ([`late_references`]), such as `task_stages.signal_id`.
    pub async fn relink(&self, db: &mut dyn MergeDb) -> StoreResult<()> {
        for (table, col, target) in late_references() {
            for (t, from, to) in &self.remapped {
                if *t == target {
                    db.replace(table, col, Col::Uuid, from, to).await?;
                }
            }
        }
        Ok(())
    }

    /// A project matches by key, then by one of the target's aliases (a renamed or adopted
    /// project keeps resolving its old key), then by local folder; a target project folded
    /// into another resolves to the one it was folded into.
    async fn project(&mut self, db: &mut dyn MergeDb, row: &ArchiveRow) -> StoreResult<Step> {
        let table = "projects";
        let key = s(row, "key").unwrap_or("").to_string();
        if let Some(id) = s(row, "id") {
            self.project_keys.insert(id.to_string(), key.clone());
        }
        let by_key: &[(&str, Col)] = &[("key", Col::Text)];
        let mut found = db.find(table, LINK, by_key, row, false, "").await?;
        let mut how = "";
        if found.is_none() {
            let cols: &[(&str, Col)] = &[("project_id", Col::Uuid)];
            if let Some(alias) = db
                .find(
                    "project_aliases",
                    cols,
                    by_key,
                    row,
                    false,
                    "created_at DESC, id DESC",
                )
                .await?
                && let Some(pid) = s(&alias, "project_id")
            {
                found = db.find(table, LINK, ID, &one("id", pid), false, "").await?;
                how = " (through its alias)";
            }
        }
        if found.is_none() && s(row, "local_folder").is_some() {
            let by: &[(&str, Col)] = &[("local_host", Col::Text), ("local_folder", Col::Text)];
            found = db.find(table, LINK, by, row, false, "").await?;
            how = " (the same local folder)";
        }
        let Some(target) = found else {
            return Ok(Step::Insert);
        };
        let to = survivor(db, table, target).await?;
        if let Some(from) = s(row, "id") {
            self.remap_id(table, from, &to);
        }
        self.project_keys.insert(to.clone(), key.clone());
        self.note(
            table,
            key,
            MergeAction::Matched,
            format!("→ existing {to}{how}"),
        );
        Ok(Step::Skip)
    }

    /// The newer `updated_at` wins; a tie keeps the target's. Differing values are recorded
    /// in `setting_events`, so the key's history ends with the value it now has.
    async fn setting(&mut self, db: &mut dyn MergeDb, row: &ArchiveRow) -> StoreResult<Step> {
        let table = "settings";
        let by: &[(&str, Col)] = &[("scope", Col::Text), ("key", Col::Text)];
        let cols: &[(&str, Col)] = &[
            ("value", Col::Json),
            ("updated_at", Col::Ts),
            ("updated_by", Col::Text),
        ];
        let Some(found) = db.find(table, cols, by, row, false, "").await? else {
            return Ok(Step::Insert);
        };
        let ours = row.get("value").cloned().unwrap_or(Value::Null);
        let theirs = found.get("value").cloned().unwrap_or(Value::Null);
        if ours == theirs {
            return Ok(Step::Skip);
        }
        let newer = match (
            field_ts(row, table, "updated_at")?,
            field_ts(&found, table, "updated_at")?,
        ) {
            (Some(a), Some(b)) => a > b,
            (Some(_), None) => true,
            _ => false,
        };
        let scope = s(row, "scope").unwrap_or("").to_string();
        let key_name = s(row, "key").unwrap_or("").to_string();
        let (value, previous, action, detail) = if newer {
            db.update(table, cols, by, row).await?;
            (
                ours.clone(),
                theirs.clone(),
                MergeAction::TookSource,
                format!("the source's newer value {ours} replaces the target's {theirs}"),
            )
        } else {
            (
                theirs.clone(),
                ours.clone(),
                MergeAction::KeptTarget,
                format!("the target's newer value {theirs} is kept over the source's {ours}"),
            )
        };
        let mut event = ArchiveRow::new();
        event.insert("scope".into(), Value::String(scope.clone()));
        event.insert("key".into(), Value::String(key_name.clone()));
        event.insert("value".into(), value);
        event.insert("previous".into(), previous);
        event.insert("at".into(), Value::String(ts_text(self.opts.now)));
        event.insert("actor".into(), Value::String(MERGE_ACTOR.into()));
        self.events.push(event);
        let key = format!("{} {key_name}", self.scope_text(&scope));
        self.note(table, key, action, detail);
        Ok(Step::Skip)
    }

    /// A one-row-per-key table: the newer row wins as a whole.
    async fn newer_wins(
        &mut self,
        db: &mut dyn MergeDb,
        table: &'static str,
        spec: &'static Exported,
        by: &[(&'static str, Col)],
        row: &ArchiveRow,
        key: String,
    ) -> StoreResult<Step> {
        let cols: &[(&str, Col)] = &[("updated_at", Col::Ts)];
        let Some(found) = db.find(table, cols, by, row, false, "").await? else {
            return Ok(Step::Insert);
        };
        let newer = match (
            field_ts(row, table, "updated_at")?,
            field_ts(&found, table, "updated_at")?,
        ) {
            (Some(a), Some(b)) => a > b,
            _ => false,
        };
        if newer {
            let set: Vec<(&'static str, Col)> = spec
                .columns
                .iter()
                .filter(|(c, _)| !by.iter().any(|(k, _)| k == c))
                .copied()
                .collect();
            db.update(table, &set, by, row).await?;
            self.note(
                table,
                key,
                MergeAction::TookSource,
                "the source's newer settings replace the target's".into(),
            );
        } else {
            self.note(
                table,
                key,
                MergeAction::KeptTarget,
                "the target's newer settings are kept".into(),
            );
        }
        Ok(Step::Skip)
    }

    /// A cursor `(agent, project)` after the remaps. Several cursors can collapse into one
    /// row: the target's and a source agent's that folds into its agent, or two source agents
    /// that fold into one survivor (both names of a renamed machine), or all of these. The
    /// row ends at the highest of them, and every contributor's own pending mail is kept:
    /// [`Self::deliver_pending`] turns what is still due after that contributor's cutoff into
    /// receipts before the cursor moves past it.
    ///
    /// A contributor's cutoff applies to its own side's messages only, so each is delivered
    /// while exactly those are in: the target's when its row is first matched (no source
    /// message is in yet), each lower source cutoff in [`Self::settle_cursors`] once every
    /// message is in (a source cutoff is past every target message, by the shift).
    async fn cursor(&mut self, db: &mut dyn MergeDb, row: &mut ArchiveRow) -> StoreResult<Step> {
        let table = "agent_cursors";
        let acked = self.shift.apply(table, row)?.unwrap_or_default();
        let (Some(agent), Some(project)) = (s(row, "agent_id"), s(row, "project_id")) else {
            return Ok(Step::Insert);
        };
        let key = (agent.to_string(), project.to_string());
        let cols: &[(&str, Col)] = &[("acked_seq", Col::Int)];
        let Some(found) = db.find(table, cols, CURSOR_KEY, row, false, "").await? else {
            self.cursors.insert(
                key,
                CursorCollapse {
                    highest: acked,
                    source: vec![acked],
                },
            );
            return Ok(Step::Insert);
        };
        let theirs = field_i64(&found, table, "acked_seq")?.unwrap_or(0);
        if !self.cursors.contains_key(&key) {
            // The target's own cursor: its pending mail is all target mail, all in now.
            self.deliver_pending(db, &key, theirs).await?;
            self.cursors.insert(
                key.clone(),
                CursorCollapse {
                    highest: theirs,
                    source: Vec::new(),
                },
            );
        }
        let Some(collapse) = self.cursors.get_mut(&key) else {
            return Ok(Step::Skip);
        };
        collapse.source.push(acked);
        if acked > collapse.highest {
            collapse.highest = acked;
            let set: &[(&str, Col)] = &[("acked_seq", Col::Int), ("updated_at", Col::Ts)];
            db.update(table, set, CURSOR_KEY, row).await?;
        }
        Ok(Step::Skip)
    }

    /// Receipts for what is due to `key`'s agent after `cutoff`: the cursor is set to
    /// `cutoff`, the store's own pending rule (the one a project merge uses) materialises
    /// receipts, and the caller moves the cursor on. Receipts for mail that stays pending at
    /// the final cursor change nothing a reader sees.
    async fn deliver_pending(
        &mut self,
        db: &mut dyn MergeDb,
        key: &(String, String),
        cutoff: i64,
    ) -> StoreResult<()> {
        let mut at = ArchiveRow::new();
        at.insert("agent_id".into(), Value::String(key.0.clone()));
        at.insert("project_id".into(), Value::String(key.1.clone()));
        at.insert("acked_seq".into(), Value::from(cutoff));
        let set: &[(&str, Col)] = &[("acked_seq", Col::Int)];
        db.update("agent_cursors", set, CURSOR_KEY, &at).await?;
        let n = db.materialize_receipts(&key.0).await?;
        *self.added.entry("message_recipients".into()).or_default() += n;
        Ok(())
    }

    /// After every message is in: each collapsed cursor's lower source cutoffs deliver their
    /// pending mail, then the row is set to the highest cutoff (where it already stands).
    pub async fn settle_cursors(&mut self, db: &mut dyn MergeDb) -> StoreResult<()> {
        let cursors = std::mem::take(&mut self.cursors);
        for (key, c) in &cursors {
            let mut lower: Vec<i64> = c
                .source
                .iter()
                .copied()
                .filter(|a| *a < c.highest)
                .collect();
            if lower.is_empty() {
                continue;
            }
            lower.sort_unstable();
            lower.dedup();
            for cutoff in lower {
                self.deliver_pending(db, key, cutoff).await?;
            }
            let mut at = ArchiveRow::new();
            at.insert("agent_id".into(), Value::String(key.0.clone()));
            at.insert("project_id".into(), Value::String(key.1.clone()));
            at.insert("acked_seq".into(), Value::from(c.highest));
            let set: &[(&str, Col)] = &[("acked_seq", Col::Int)];
            db.update("agent_cursors", set, CURSOR_KEY, &at).await?;
        }
        self.cursors = cursors;
        Ok(())
    }

    /// `host/harness in project`, as a person reads an agent.
    fn agent_text(&self, row: &ArchiveRow) -> String {
        let mut key = format!(
            "{}/{}",
            s(row, "host").unwrap_or(""),
            s(row, "harness").unwrap_or("")
        );
        if let Some(p) = s(row, "project_id") {
            key = format!("{key} in {}", self.project_text(Some(p)));
        }
        key
    }

    /// After every row is in: agents whose machine the target now knows under another name.
    /// A token's host aliases (`host_aliases`, what `Store::host_alias` and identity
    /// resolution read) map an old name to the current one, so a bridge sending `mac`
    /// resolves to `macbook`; every agent must be named as its sessions' tokens resolve it, or
    /// those sessions fail with a session/agent mismatch. Two kinds are checked:
    ///
    /// - every imported agent that matched nothing, against all of its tokens' aliases;
    /// - every live agent (on the target, or matched into it) that has sessions of a token
    ///   whose alias for its name the merge itself added: the source's rename now applies to
    ///   the target too.
    ///
    /// For each, its tokens are grouped by the name they give it. Tokens that keep its name
    /// stay. If every token gives one other name, the whole agent moves: an imported agent is
    /// renamed in place (or folded into the agent already named so), any other agent moves as
    /// a host rename moves it (`rename_agent`: found, revived or created under the new name
    /// and folded into it). If its tokens disagree, it is split: each group's sessions and
    /// claims move to the agent of its name, the rest stay. Whenever an agent's old name
    /// leaves, open tasks that asked for it ask for the new one (`retarget_eligible_host`).
    pub async fn settle_hosts(&mut self, db: &mut dyn MergeDb) -> StoreResult<()> {
        let mut todo: Vec<(NewAgent, bool)> = std::mem::take(&mut self.new_agents)
            .into_iter()
            .map(|a| (a, true))
            .collect();
        let new_aliases = std::mem::take(&mut self.new_aliases);
        // Each token's final alias map, once, before anything is planned: the target's and the
        // source's aliases together. Where the two histories contradict each other (a cycle,
        // `A → B` on one side and `B → A` on the other) the source's aliases on the cycle are
        // dropped and the target's kept, and the report says so: no name is guessed.
        let mut imported: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (token, host) in &new_aliases {
            imported
                .entry(token.clone())
                .or_default()
                .insert(host.clone());
        }
        for (token, hosts) in &imported {
            self.break_alias_cycles(db, token, hosts).await?;
        }
        for (token, host) in new_aliases {
            for r in db.live_agents_of(&token, &host).await? {
                let Some(id) = s(&r, "id").map(str::to_string) else {
                    continue;
                };
                if todo.iter().any(|(a, _)| a.id == id) {
                    continue;
                }
                todo.push((
                    NewAgent {
                        id,
                        project: s(&r, "project_id").map(str::to_string),
                        host: s(&r, "host").unwrap_or_default().to_string(),
                        harness: s(&r, "harness").unwrap_or_default().to_string(),
                    },
                    false,
                ));
            }
        }
        // Every destination is decided before anything moves, from the aliases alone (which
        // settling never changes) and each agent's sessions as imported: the outcome cannot
        // depend on the order agents are settled in.
        let mut plans = Vec::new();
        for (a, imported) in todo {
            if let Some(p) = self.plan_agent(db, a, imported).await? {
                plans.push(p);
            }
        }
        // An agent some token group moves to keeps its row live: it is never folded away
        // (only the sessions leaving it move), so no move lands on a row another move of this
        // settle retired, and a host still named by an alias keeps a live agent.
        let destinations: HashSet<(Option<String>, String, String)> = plans
            .iter()
            .flat_map(|p| {
                p.moves.keys().map(|name| {
                    (
                        p.agent.project.clone(),
                        name.clone(),
                        p.agent.harness.clone(),
                    )
                })
            })
            .collect();
        let mut left_names: Vec<NameLeft> = Vec::new();
        for p in &plans {
            let key = (
                p.agent.project.clone(),
                p.agent.host.clone(),
                p.agent.harness.clone(),
            );
            let whole = p.staying == 0 && p.moves.len() == 1 && !destinations.contains(&key);
            if let Some(left) = self.settle_agent(db, p, whole).await? {
                left_names.push(left);
            }
        }
        // Every alias now leads to the end of its chain, the name its machine's agent has
        // after the moves, from the same map the moves were planned from.
        self.flatten_aliases(db).await?;
        // Host eligibility, per task, once every move is done. In each project, the old name
        // of an agent that moved as a whole went to the name(s) it moved to there, for that
        // agent's harness. A task runs in its own project and in those of `task_projects`,
        // and any of them may claim it, but only with the harness it asks for (if any): it
        // takes the new name when every move of the old name in its projects, by an agent it
        // could be claimed by, went to one and the same name; if they disagree it keeps the
        // old name (no single machine answers to it). The store's guard then keeps it on the
        // old name while a live agent of the old name that could claim it remains.
        let mut moved: BTreeMap<(String, String), BTreeSet<(String, String)>> = BTreeMap::new();
        for m in left_names {
            moved
                .entry((m.project, m.from))
                .or_default()
                .insert((m.harness, m.to));
        }
        let olds: BTreeSet<String> = moved.keys().map(|(_, from)| from.clone()).collect();
        for from in olds {
            for task in db.tasks_asking_for(&from).await? {
                let names: BTreeSet<&String> = task
                    .projects
                    .iter()
                    .filter_map(|p| moved.get(&(p.clone(), from.clone())))
                    .flatten()
                    .filter(|(harness, _)| task.harness.as_ref().is_none_or(|h| h == harness))
                    .map(|(_, to)| to)
                    .collect();
                if let [to] = names.into_iter().collect::<Vec<_>>().as_slice() {
                    db.retarget_task_host(&task.id, &from, to).await?;
                }
            }
        }
        Ok(())
    }

    /// Where each of `a`'s token groups goes: the name its tokens' alias chains end at, else
    /// its own name. `None` when every token keeps its name.
    async fn plan_agent(
        &mut self,
        db: &mut dyn MergeDb,
        a: NewAgent,
        imported: bool,
    ) -> StoreResult<Option<HostPlan>> {
        let tokens = db.agent_tokens(&a.id).await?;
        let mut moves: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for t in &tokens {
            let name = self.final_name(db, t, &a.host).await?;
            moves.entry(name).or_default().push(t.clone());
        }
        let staying = moves.remove(&a.host).map_or(0, |v| v.len());
        if moves.is_empty() {
            return Ok(None);
        }
        Ok(Some(HostPlan {
            agent: a,
            imported,
            staying,
            total: tokens.len(),
            moves,
        }))
    }

    /// `token`'s aliases (old name → name), read once per merge and kept in step with every
    /// change the merge makes to them.
    async fn alias_map(
        &mut self,
        db: &mut dyn MergeDb,
        token: &str,
    ) -> StoreResult<&mut BTreeMap<String, String>> {
        if !self.alias_maps.contains_key(token) {
            let map: BTreeMap<String, String> =
                db.token_aliases(token).await?.into_iter().collect();
            self.alias_maps.insert(token.to_string(), map);
        }
        Ok(self.alias_maps.entry(token.to_string()).or_default())
    }

    /// The end of `host`'s alias chain for `token` (itself when it has no alias). The map is
    /// acyclic once [`Self::break_alias_cycles`] ran; the step limit only guards against a
    /// map changed elsewhere.
    async fn final_name(
        &mut self,
        db: &mut dyn MergeDb,
        token: &str,
        host: &str,
    ) -> StoreResult<String> {
        let map = self.alias_map(db, token).await?;
        Ok(chain_end(map, host))
    }

    /// Where `token`'s aliases contradict each other, a cycle through an alias this merge
    /// imported (`hosts`), the imported aliases on the cycle are removed again, the target's
    /// kept, and the contradiction reported; repeated until no cycle is left.
    async fn break_alias_cycles(
        &mut self,
        db: &mut dyn MergeDb,
        token: &str,
        hosts: &BTreeSet<String>,
    ) -> StoreResult<()> {
        loop {
            let map = self.alias_map(db, token).await?.clone();
            let Some(cycle) = hosts.iter().find_map(|h| alias_cycle(&map, h)) else {
                return Ok(());
            };
            let drop: Vec<&String> = cycle.iter().filter(|h| hosts.contains(*h)).collect();
            let shown = cycle
                .iter()
                .chain(cycle.first())
                .cloned()
                .collect::<Vec<_>>()
                .join(" → ");
            for h in drop {
                db.set_token_alias(token, h, None).await?;
                if let Some(map) = self.alias_maps.get_mut(token) {
                    map.remove(h);
                }
                *self.removed.entry("host_aliases".into()).or_default() += 1;
                self.note(
                    "host_aliases",
                    h.clone(),
                    MergeAction::KeptTarget,
                    format!(
                        "contradiction for token {token}: the two servers' renames form the \
                         cycle {shown}; the source's alias is dropped and the target's kept"
                    ),
                );
            }
        }
    }

    /// After every move: each alias leads straight to the end of its chain (an alias of a
    /// name to itself goes), so every name a running bridge may still send resolves to the
    /// agent its sessions are on. Each rewrite is in the report.
    async fn flatten_aliases(&mut self, db: &mut dyn MergeDb) -> StoreResult<()> {
        let maps = self.alias_maps.clone();
        for (token, map) in maps {
            for (host, to) in &map {
                let end = chain_end(&map, host);
                if end == *host {
                    db.set_token_alias(&token, host, None).await?;
                    *self.removed.entry("host_aliases".into()).or_default() += 1;
                } else if end != *to {
                    db.set_token_alias(&token, host, Some(&end)).await?;
                    self.note(
                        "host_aliases",
                        host.clone(),
                        MergeAction::TookSource,
                        format!(
                            "now leads to {end} (it led to {to}, which moved), for token {token}"
                        ),
                    );
                }
            }
            let flat: BTreeMap<String, String> = map
                .keys()
                .map(|h| (h.clone(), chain_end(&map, h)))
                .filter(|(h, end)| h != end)
                .collect();
            self.alias_maps.insert(token, flat);
        }
        Ok(())
    }

    fn apply_delta(&mut self, delta: &BTreeMap<String, i64>) {
        for (t, n) in delta {
            if *n > 0 {
                *self.added.entry(t.clone()).or_default() += *n as u64;
            } else if *n < 0 {
                *self.removed.entry(t.clone()).or_default() += n.unsigned_abs();
            }
        }
    }

    /// Carries out one agent's plan. `whole`: every token leaves for one name and no other
    /// move lands on this agent, so the agent itself moves (renamed or folded); otherwise each
    /// group's sessions and claims move and the agent stays. Returns the move when the
    /// agent's old name left its project, for host eligibility.
    async fn settle_agent(
        &mut self,
        db: &mut dyn MergeDb,
        p: &HostPlan,
        whole: bool,
    ) -> StoreResult<Option<NameLeft>> {
        let (a, imported, total) = (&p.agent, p.imported, p.total);
        let names = p.moves.clone();
        let left = |to: &str| {
            a.project.clone().map(|project| NameLeft {
                project,
                harness: a.harness.clone(),
                from: a.host.clone(),
                to: to.to_string(),
            })
        };
        let mut old = ArchiveRow::new();
        old.insert(
            "project_id".into(),
            a.project.clone().map_or(Value::Null, Value::String),
        );
        old.insert("host".into(), Value::String(a.host.clone()));
        old.insert("harness".into(), Value::String(a.harness.clone()));
        let key = self.agent_text(&old);
        if whole && imported {
            let name = names.keys().next().cloned().unwrap_or_default();
            let mut agent = old.clone();
            agent.insert("id".into(), Value::String(a.id.clone()));
            agent.insert("host".into(), Value::String(name.clone()));
            let by: &[(&str, Col)] = &[
                ("project_id", Col::Uuid),
                ("host", Col::Text),
                ("harness", Col::Text),
            ];
            match db.find("agents", LINK, by, &agent, true, "").await? {
                None => {
                    let set: &[(&str, Col)] = &[("host", Col::Text)];
                    db.update("agents", set, ID, &agent).await?;
                    self.note(
                        "agents",
                        key,
                        MergeAction::KeptTarget,
                        format!("renamed {name}, the target's name for this machine"),
                    );
                }
                Some(found) => {
                    // The agent of that name, made live: a row another machine's fold
                    // retired moves to a retired name and a live agent takes its place
                    // (`rename_agent` with `free_slot`); it is never followed to that
                    // machine's survivor, and its own old id keeps resolving there.
                    let into = if found.get("merged_into").is_none_or(Value::is_null) {
                        let into = s(&found, "id").unwrap_or_default().to_string();
                        let (receipts, cursors) =
                            db.fold_agent(&a.id, &into, self.opts.now).await?;
                        *self.added.entry("message_recipients".into()).or_default() += receipts;
                        *self.removed.entry("agent_cursors".into()).or_default() += cursors;
                        into
                    } else {
                        let m = AgentMove {
                            from: a.id.clone(),
                            project: a.project.clone(),
                            host: a.host.clone(),
                            harness: a.harness.clone(),
                            to: name.clone(),
                            tokens: Vec::new(),
                            shared: false,
                        };
                        let (into, delta) = db.rename_agent(&m, self.opts.now).await?;
                        self.apply_delta(&delta);
                        into
                    };
                    self.note(
                        "agents",
                        key,
                        MergeAction::Matched,
                        format!("→ existing {into} ({name}, the target's name for this machine)"),
                    );
                }
            }
            return Ok(left(&name));
        }
        let mut out = None;
        for (name, group) in names {
            if whole {
                out = left(&name);
            }
            let m = AgentMove {
                from: a.id.clone(),
                project: a.project.clone(),
                host: a.host.clone(),
                harness: a.harness.clone(),
                to: name.clone(),
                tokens: group.clone(),
                shared: !whole,
            };
            let (into, delta) = db.rename_agent(&m, self.opts.now).await?;
            self.apply_delta(&delta);
            let detail = if whole {
                format!(
                    "target agent {} → {name} (alias from source): its sessions and claims \
                     move to {into}",
                    a.host
                )
            } else {
                format!(
                    "split: the sessions of {} of its {total} tokens → {name} ({into}), as \
                     their alias names this machine",
                    group.len()
                )
            };
            let action = if whole {
                MergeAction::TookSource
            } else {
                MergeAction::Matched
            };
            self.note("agents", key.clone(), action, detail);
        }
        Ok(out)
    }

    /// Two source agents folded into one survivor (say both names of a renamed machine) can
    /// each hold a receipt for one broadcast; once remapped they are the same receipt. The
    /// first one in stays and takes the furthest state of both: each of `delivered_at`,
    /// `read_at` and `acked_at` is the earliest the two have (a receipt read or acked under
    /// either name is read or acked), and `acked_by_session_id` comes with the `acked_at` kept.
    async fn receipt(&mut self, db: &mut dyn MergeDb, row: &ArchiveRow) -> StoreResult<Step> {
        let table = "message_recipients";
        let by: &[(&str, Col)] = &[
            ("message_id", Col::Uuid),
            ("recipient_agent_id", Col::Uuid),
            ("recipient_session_id", Col::Uuid),
        ];
        let cols: &[(&str, Col)] = &[
            ("delivered_at", Col::Ts),
            ("read_at", Col::Ts),
            ("acked_at", Col::Ts),
            ("acked_by_session_id", Col::Uuid),
        ];
        let Some(found) = db.find(table, cols, by, row, true, "").await? else {
            return Ok(Step::Insert);
        };
        let mut merged = row.clone();
        for col in ["delivered_at", "read_at", "acked_at"] {
            let earliest = match (field_ts(&found, table, col)?, field_ts(row, table, col)?) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            merged.insert(
                col.into(),
                earliest.map_or(Value::Null, |t| Value::String(ts_text(t))),
            );
        }
        let kept_theirs = match (
            field_ts(&found, table, "acked_at")?,
            field_ts(row, table, "acked_at")?,
        ) {
            (Some(a), Some(b)) => a <= b,
            (Some(_), None) => true,
            _ => false,
        };
        if kept_theirs {
            merged.insert(
                "acked_by_session_id".into(),
                found
                    .get("acked_by_session_id")
                    .cloned()
                    .unwrap_or(Value::Null),
            );
        }
        db.update(table, cols, by, &merged).await?;
        Ok(Step::Skip)
    }

    /// A PR already linked on the target (same repo and number, or same URL) stays with the
    /// target's task; the source task imports without its link.
    async fn task_pr(&mut self, db: &mut dyn MergeDb, row: &ArchiveRow) -> StoreResult<Step> {
        let table = "task_prs";
        let cols: &[(&str, Col)] = &[("task_id", Col::Uuid)];
        let mut found = None;
        if field_str(row, table, "repo")?.is_some() && field_i64(row, table, "number")?.is_some() {
            let by: &[(&str, Col)] = &[("repo", Col::Text), ("number", Col::Int)];
            found = db.find(table, cols, by, row, false, "").await?;
        }
        if found.is_none() && field_str(row, table, "url")?.is_some() {
            let by: &[(&str, Col)] = &[("url", Col::Text)];
            found = db.find(table, cols, by, row, false, "").await?;
        }
        let Some(found) = found else {
            return Ok(Step::Insert);
        };
        let key = s(row, "url").unwrap_or("").to_string();
        if let Some(task) = s(row, "task_id") {
            self.skipped_prs.insert((task.to_owned(), key.clone()));
        }
        let detail = format!(
            "already linked to the target's task {}; the source task {} imports without it",
            s(&found, "task_id").unwrap_or(""),
            s(row, "task_id").unwrap_or("")
        );
        self.note(table, key, MergeAction::KeptTarget, detail);
        Ok(Step::Skip)
    }

    /// The rows the merge adds (its `setting_events` decisions, numbered after every other
    /// event) and the report so far; the backend fills in `imported` and `added`.
    pub fn finish(self) -> (Vec<ArchiveRow>, MergeReport) {
        let mut events = self.events;
        for (i, e) in events.iter_mut().enumerate() {
            e.insert(
                "seq".into(),
                Value::from(self.max_setting_seq + 1 + i as i64),
            );
        }
        let report = MergeReport {
            dry_run: self.opts.dry_run,
            imported: BTreeMap::new(),
            matched: self.matched,
            added: self.added,
            removed: self.removed,
            message_seq_offset: self.shift.message,
            setting_seq_offset: self.shift.setting,
            notes: self.notes,
            notes_truncated: self.notes_truncated,
        };
        (events, report)
    }
}
