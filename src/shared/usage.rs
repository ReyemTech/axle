//! Token usage types and the pricing hook.

use time::OffsetDateTime;

use crate::domain::{Agent, AgentId, Billing, ProjectId, SessionId, TaskId, TokenId, UsageId};

/// Token counts of one model response. `input` is uncached input only; `output` includes
/// `reasoning`, which is informational and never priced twice.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UsageCounts {
    pub input: i64,
    pub output: i64,
    pub cache_write_5m: i64,
    pub cache_write_1h: i64,
    pub cache_read: i64,
    pub reasoning: i64,
}

/// One reported usage record, keyed by the harness's own id for the response.
#[derive(Debug, Clone)]
pub struct NewUsage {
    pub key: String,
    pub model: String,
    pub counts: UsageCounts,
    pub speed: Option<String>,
    pub billing: Billing,
    pub occurred_at: OffsetDateTime,
    /// The task the record's own short-id hint resolved to: it gets the whole record,
    /// before the tasks the session held (`Store::insert_usage`).
    pub task: Option<TaskId>,
}

/// Records reported by one session in one request (see `Store::insert_usage`).
#[derive(Debug, Clone)]
pub struct UsageBatch<'a> {
    pub session: SessionId,
    /// The session's agent: its harness keys the records, its home project is theirs.
    pub agent: &'a Agent,
    pub token: TokenId,
    pub parser: &'a str,
    pub harness_session_id: Option<&'a str>,
    pub records: &'a [NewUsage],
    pub now: OffsetDateTime,
}

/// An API-equivalent price: micro-USD and the price-table entry it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Priced {
    pub cost_micros: i64,
    pub price_ref: String,
}

/// Prices a record's counts; the store calls it inside the write so a merged row is priced
/// from its merged counts.
pub trait Pricer: Send + Sync {
    fn price(&self, model: &str, speed: Option<&str>, counts: &UsageCounts) -> Option<Priced>;
}

/// What `insert_usage` did: new rows, and records whose key was already stored (merged).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UsageWritten {
    pub inserted: u32,
    pub duplicate: u32,
}

/// A stored usage record with its allocation rows.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredUsage {
    pub id: UsageId,
    pub harness: String,
    pub session: SessionId,
    pub agent: AgentId,
    pub project: Option<ProjectId>,
    pub model: String,
    pub counts: UsageCounts,
    pub speed: Option<String>,
    pub billing: Billing,
    pub cost_micros: Option<i64>,
    pub price_ref: Option<String>,
    pub parser: String,
    pub harness_session_id: Option<String>,
    pub occurred_at: OffsetDateTime,
    pub received_at: OffsetDateTime,
    /// `(task, parts)`, `None` = "no task"; ordered by task id text, `None` first.
    pub allocations: Vec<(Option<TaskId>, i64)>,
}

/// Which allocation rows a usage query counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskScope {
    Task { id: TaskId, subtasks: bool },
    NoTask,
}

#[derive(Debug, Clone, Default)]
pub struct UsageFilter {
    /// `occurred_at >= from`
    pub from: Option<OffsetDateTime>,
    /// `occurred_at < to`
    pub to: Option<OffsetDateTime>,
    pub project: Option<ProjectId>,
    /// Any of these agents (a merged agent counts as the one it merged into); empty is any.
    pub agents: Vec<AgentId>,
    /// Any of these harnesses; empty is any.
    pub harnesses: Vec<String>,
    /// Any of these hosts; empty is any.
    pub hosts: Vec<String>,
    pub task: Option<TaskScope>,
    pub model: Option<String>,
    pub billing: Option<Billing>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageGroup {
    Total,
    Project,
    Task,
    Agent,
    Harness,
    Host,
    /// The session's machine account (`sessions.account_name`); `None` is the normal login.
    Account,
    Model,
    Day,
    Hour,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageRow {
    /// Project/agent/task id text, harness, host, account name, model, `YYYY-MM-DD` (Day) or
    /// `YYYY-MM-DDTHH` (Hour), all UTC; `None`: no project / no task; always `None` for Total.
    pub key: Option<String>,
    /// Distinct records touching the group (not split by parts).
    pub requests: i64,
    pub sessions: i64,
    /// Token and cost sums divided by each allocation's `parts`.
    pub input: f64,
    pub output: f64,
    pub cache_write: f64,
    pub cache_read: f64,
    pub cost_micros: f64,
    /// Distinct records with a NULL cost; distinct records with billing other than `api`.
    pub unpriced: i64,
    pub estimated: i64,
    /// The cost of the non-`api` records.
    pub estimated_cost_micros: f64,
}

/// A stored record as the repricer sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct RepriceRow {
    pub project: Option<ProjectId>,
    pub id: UsageId,
    pub model: String,
    pub speed: Option<String>,
    pub counts: UsageCounts,
}
