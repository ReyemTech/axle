//! Rollups: hourly pre-aggregates of large append-mostly tables, kept exact by their writers.
//!
//! A rollup table holds one row per cell: a UTC hour (`bucket`, `YYYY-MM-DDTHH`), typed
//! dimensions, and additive measures (sums and counts only, so any delta can be added). The
//! cell's `cell_key` is computed in Rust ([`UsageCell::key`]) and is unique per scope; the
//! migration's backfill and the rebuild compute the same text in SQL.
//!
//! - **Writers** change the raw rows and, in the same transaction, add the difference to
//!   the cells (`apply_deltas` in each backend): the deltas merged per cell and sorted by
//!   `cell_key`, then `INSERT … ON CONFLICT DO UPDATE SET m = m + excluded.m`. On Postgres a
//!   writer holds the domain's rollup lock shared; a rebuild holds it exclusively, so a
//!   rebuild never interleaves with a writer. SQLite's single writer needs no lock.
//! - **Readers** split a time range ([`split_range`]) into whole hours, read from the
//!   rollup, and the two partial hours at its edges, read from the raw rows.
//! - **Rebuild** (`Store::rebuild_rollup`) recomputes every bucket that holds a raw row
//!   received since a time (all of them without one) and records it in `rollup_state`. The
//!   leader runs it every [`RECONCILE_EVERY`] from the state's cursor minus
//!   [`RECONCILE_MARGIN`]; `axl stats rebuild` runs it by hand; an archive import rebuilds
//!   in its own transaction.
//!
//! The domains: `usage` (`usage_rollup`, see [`UsageCell`]), `task_flow`
//! (`task_flow_rollup` over the `task_flow` fact rows, see
//! [`TaskFlowFacts`](crate::store::TaskFlowFacts)) and `ci_episodes` (fact rows only, one
//! per CI failure episode; see `store::process_metrics::episodes`).
//!
//! `rollup_state` also holds rows that are not rollups, outside `RollupDomain`: the task
//! spans backfill's progress (`store::SPAN_BACKFILL`) and the delivery engine's last
//! reconcile pass (`store::ENGINE_PASS`).

use time::{Duration, OffsetDateTime, Time, UtcOffset};

use crate::domain::{AgentId, Billing, ProjectId, SessionId, TaskId};

/// How often the leader reconciles each rollup.
pub const RECONCILE_EVERY: std::time::Duration = std::time::Duration::from_secs(600);
/// How far before the stored cursor a reconcile starts: covers writes whose `received_at`
/// was taken before the cursor but that committed after it.
pub const RECONCILE_MARGIN: Duration = Duration::minutes(15);

/// A rolled-up domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RollupDomain {
    /// `usage_rollup` over `usage_records` and `usage_allocations`.
    Usage,
    /// `task_flow` (one fact row per task) and `task_flow_rollup` over `tasks`,
    /// `task_events` and `task_stages`.
    TaskFlow,
    /// `ci_episodes` (one fact row per CI failure episode of a PR head) over the CI rows of
    /// `process_observations`: the process metrics' flakes.
    CiEpisodes,
}

impl RollupDomain {
    pub const ALL: [RollupDomain; 3] = [
        RollupDomain::Usage,
        RollupDomain::TaskFlow,
        RollupDomain::CiEpisodes,
    ];

    /// The `rollup_state.domain` text.
    pub fn as_str(self) -> &'static str {
        match self {
            RollupDomain::Usage => "usage",
            RollupDomain::TaskFlow => "task_flow",
            RollupDomain::CiEpisodes => "ci_episodes",
        }
    }

    /// The version of the domain's cell format. A stored state with another version is
    /// rebuilt in full by the next reconcile.
    pub fn version(self) -> i64 {
        match self {
            RollupDomain::Usage => 1,
            RollupDomain::TaskFlow => 1,
            RollupDomain::CiEpisodes => 1,
        }
    }
}

impl std::str::FromStr for RollupDomain {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        RollupDomain::ALL
            .into_iter()
            .find(|d| d.as_str() == s)
            .ok_or_else(|| {
                format!("unknown rollup domain {s:?} (known: usage, task_flow, ci_episodes)")
            })
    }
}

/// A domain's `rollup_state` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollupState {
    pub domain: String,
    pub version: i64,
    /// Raw rows received before this were reconciled; `None` when there were none.
    pub cursor: Option<OffsetDateTime>,
    pub rebuilt_at: OffsetDateTime,
}

/// What a rebuild did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RollupRebuilt {
    /// Buckets recomputed (`None`: the whole rollup).
    pub buckets: Option<u64>,
    /// Rollup rows written.
    pub rows: u64,
}

/// The UTC hour `t` falls in, as a bucket: `YYYY-MM-DDTHH`.
pub fn bucket_of(t: OffsetDateTime) -> String {
    let t = t.to_offset(UtcOffset::UTC);
    format!(
        "{:04}-{:02}-{:02}T{:02}",
        t.year(),
        u8::from(t.month()),
        t.day(),
        t.hour()
    )
}

/// The start of the UTC hour `t` falls in.
pub fn floor_hour(t: OffsetDateTime) -> OffsetDateTime {
    let t = t.to_offset(UtcOffset::UTC);
    t.replace_time(Time::from_hms(t.hour(), 0, 0).expect("an hour of a valid time"))
}

/// The first hour boundary at or after `t`.
pub fn ceil_hour(t: OffsetDateTime) -> OffsetDateTime {
    let f = floor_hour(t);
    if f == t { f } else { f + Duration::hours(1) }
}

/// A time range split for a rollup read: `[from, to)` (either end open) as the whole
/// buckets inside it and the raw ranges left at its edges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitRange {
    /// Buckets `>= .0` and `< .1` (an end `None` is open); `None` when no whole hour fits.
    pub buckets: Option<(Option<String>, Option<String>)>,
    /// The partial hours, read from the raw rows: each `[start, end)`, both ends set.
    pub raw: Vec<(OffsetDateTime, OffsetDateTime)>,
}

/// Splits `[from, to)` into whole hours and the partial hours at its edges.
pub fn split_range(from: Option<OffsetDateTime>, to: Option<OffsetDateTime>) -> SplitRange {
    let lo = from.map(ceil_hour);
    let hi = to.map(floor_hour);
    if let (Some(from), Some(to)) = (from, to) {
        if to <= from {
            return SplitRange {
                buckets: None,
                raw: Vec::new(),
            };
        }
        if lo >= hi {
            return SplitRange {
                buckets: None,
                raw: vec![(from, to)],
            };
        }
    }
    let mut raw = Vec::new();
    if let (Some(from), Some(lo)) = (from, lo)
        && from < lo
    {
        raw.push((from, lo));
    }
    if let (Some(to), Some(hi)) = (to, hi)
        && hi < to
    {
        raw.push((hi, to));
    }
    SplitRange {
        buckets: Some((lo.map(bucket_of), hi.map(bucket_of))),
        raw,
    }
}

/// One `usage_rollup` cell: the grain is (hour, session, model, billing, task); the
/// record's agent, project and harness are copied (and part of the key, so a cell never
/// mixes two). Merged agents and projects, and hosts, are resolved when the rollup is read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageCell {
    pub bucket: String,
    pub session: SessionId,
    pub model: String,
    pub billing: Billing,
    /// `None`: the "no task" allocation.
    pub task: Option<TaskId>,
    pub agent: AgentId,
    pub project: Option<ProjectId>,
    pub harness: String,
}

impl UsageCell {
    /// `bucket|session|task|agent|project|billing|<harness chars>:harness|model`, `-` for a
    /// missing task or project. The free-text fields come last, the harness length-prefixed,
    /// so no two cells share a key. The SQL backfill and rebuild build the same text.
    pub fn key(&self) -> String {
        let opt = |v: Option<String>| v.unwrap_or_else(|| "-".to_string());
        format!(
            "{}|{}|{}|{}|{}|{}|{}:{}|{}",
            self.bucket,
            self.session,
            opt(self.task.map(|t| t.to_string())),
            self.agent,
            opt(self.project.map(|p| p.to_string())),
            self.billing.as_str(),
            self.harness.chars().count(),
            self.harness,
            self.model
        )
    }
}

/// A cell's additive measures. Token and cost sums are already divided by the allocation's
/// `parts`. A record counts once in `alloc_*` per allocation and once in `lead_*`, on its
/// lead allocation: the one with the lowest task id text (`None` lowest).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct UsageMeasures {
    pub input: f64,
    pub output: f64,
    pub cache_write: f64,
    pub cache_read: f64,
    pub cost_micros: f64,
    pub alloc_requests: i64,
    pub lead_requests: i64,
    pub alloc_unpriced: i64,
    pub lead_unpriced: i64,
}

impl UsageMeasures {
    fn add(&mut self, o: &UsageMeasures) {
        self.input += o.input;
        self.output += o.output;
        self.cache_write += o.cache_write;
        self.cache_read += o.cache_read;
        self.cost_micros += o.cost_micros;
        self.alloc_requests += o.alloc_requests;
        self.lead_requests += o.lead_requests;
        self.alloc_unpriced += o.alloc_unpriced;
        self.lead_unpriced += o.lead_unpriced;
    }

    fn negated(&self) -> UsageMeasures {
        UsageMeasures {
            input: -self.input,
            output: -self.output,
            cache_write: -self.cache_write,
            cache_read: -self.cache_read,
            cost_micros: -self.cost_micros,
            alloc_requests: -self.alloc_requests,
            lead_requests: -self.lead_requests,
            alloc_unpriced: -self.alloc_unpriced,
            lead_unpriced: -self.lead_unpriced,
        }
    }

    fn is_zero(&self) -> bool {
        *self == UsageMeasures::default()
    }
}

/// A change to one cell.
#[derive(Debug, Clone, PartialEq)]
pub struct CellDelta {
    pub key: String,
    pub cell: UsageCell,
    pub measures: UsageMeasures,
}

/// What a usage record contributes to the rollup: its cell dimensions, counts, cost and
/// allocations (`(task, parts)`).
#[derive(Debug, Clone)]
pub struct UsageFacts {
    pub occurred_at: OffsetDateTime,
    pub session: SessionId,
    pub model: String,
    pub billing: Billing,
    pub agent: AgentId,
    pub project: Option<ProjectId>,
    pub harness: String,
    pub counts: crate::store::UsageCounts,
    pub cost_micros: Option<i64>,
    pub allocations: Vec<(Option<TaskId>, i64)>,
}

impl UsageFacts {
    /// The cells this record adds to, one per allocation.
    pub fn deltas(&self) -> Vec<CellDelta> {
        let bucket = bucket_of(self.occurred_at);
        let lead = self
            .allocations
            .iter()
            .map(|(t, _)| t.map(|t| t.to_string()).unwrap_or_default())
            .min();
        let unpriced = i64::from(self.cost_micros.is_none());
        self.allocations
            .iter()
            .map(|(task, parts)| {
                let parts = (*parts).max(1) as f64;
                let is_lead = i64::from(
                    lead.as_deref() == Some(&task.map(|t| t.to_string()).unwrap_or_default()),
                );
                let c = &self.counts;
                let cell = UsageCell {
                    bucket: bucket.clone(),
                    session: self.session,
                    model: self.model.clone(),
                    billing: self.billing,
                    task: *task,
                    agent: self.agent,
                    project: self.project,
                    harness: self.harness.clone(),
                };
                CellDelta {
                    key: cell.key(),
                    cell,
                    measures: UsageMeasures {
                        input: c.input as f64 / parts,
                        output: c.output as f64 / parts,
                        cache_write: (c.cache_write_5m + c.cache_write_1h) as f64 / parts,
                        cache_read: c.cache_read as f64 / parts,
                        cost_micros: self.cost_micros.map_or(0.0, |m| m as f64 / parts),
                        alloc_requests: 1,
                        lead_requests: is_lead,
                        alloc_unpriced: unpriced,
                        lead_unpriced: unpriced * is_lead,
                    },
                }
            })
            .collect()
    }

    /// The deltas that turn `old`'s contribution into `self`'s (the same record after a
    /// merge or a reprice): the counts are no longer added, only the changed sums and the
    /// change in "unpriced".
    pub fn change_from(&self, old: &UsageFacts) -> Vec<CellDelta> {
        let mut out = self.deltas();
        out.extend(old.deltas().into_iter().map(|mut d| {
            d.measures = d.measures.negated();
            d
        }));
        merge_deltas(out)
    }
}

/// `deltas` merged per cell, without the cells whose change is zero, sorted by `cell_key`
/// (the order every writer applies them in, so two writers never wait on each other's
/// cells in opposite orders).
pub fn merge_deltas(deltas: Vec<CellDelta>) -> Vec<CellDelta> {
    let mut by_key: std::collections::BTreeMap<String, CellDelta> = Default::default();
    for d in deltas {
        match by_key.get_mut(&d.key) {
            Some(e) => e.measures.add(&d.measures),
            None => {
                by_key.insert(d.key.clone(), d);
            }
        }
    }
    by_key
        .into_values()
        .filter(|d| !d.measures.is_zero())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    #[test]
    fn buckets_are_utc_hours() {
        assert_eq!(
            bucket_of(datetime!(2026-12-12 15:44:10 UTC)),
            "2026-12-12T15"
        );
        assert_eq!(
            bucket_of(datetime!(2026-12-12 01:30 +02:00)),
            "2026-12-11T23"
        );
        assert_eq!(
            ceil_hour(datetime!(2026-12-12 15:00 UTC)),
            datetime!(2026-12-12 15:00 UTC)
        );
        assert_eq!(
            ceil_hour(datetime!(2026-12-12 15:00:00.001 UTC)),
            datetime!(2026-12-12 16:00 UTC)
        );
    }

    #[test]
    fn split_range_keeps_whole_hours_in_the_rollup() {
        let s = split_range(
            Some(datetime!(2026-12-12 10:30 UTC)),
            Some(datetime!(2026-12-12 14:15 UTC)),
        );
        assert_eq!(
            s.buckets,
            Some((Some("2026-12-12T11".into()), Some("2026-12-12T14".into())))
        );
        assert_eq!(
            s.raw,
            vec![
                (
                    datetime!(2026-12-12 10:30 UTC),
                    datetime!(2026-12-12 11:00 UTC)
                ),
                (
                    datetime!(2026-12-12 14:00 UTC),
                    datetime!(2026-12-12 14:15 UTC)
                ),
            ]
        );
        // Inside one hour: raw only.
        let s = split_range(
            Some(datetime!(2026-12-12 10:10 UTC)),
            Some(datetime!(2026-12-12 10:50 UTC)),
        );
        assert_eq!(s.buckets, None);
        assert_eq!(s.raw.len(), 1);
        // Open ends and aligned ends.
        let s = split_range(None, Some(datetime!(2026-12-12 10:00 UTC)));
        assert_eq!(s.buckets, Some((None, Some("2026-12-12T10".into()))));
        assert!(s.raw.is_empty());
        let s = split_range(None, None);
        assert_eq!(s.buckets, Some((None, None)));
        assert!(s.raw.is_empty());
        // Empty.
        let s = split_range(
            Some(datetime!(2026-12-12 10:00 UTC)),
            Some(datetime!(2026-12-12 09:00 UTC)),
        );
        assert_eq!(s.buckets, None);
        assert!(s.raw.is_empty());
    }

    #[test]
    fn cell_keys_put_free_text_last() {
        let cell = UsageCell {
            bucket: "2026-12-12T15".into(),
            session: uuid::Uuid::nil().into(),
            model: "m|x".into(),
            billing: Billing::Api,
            task: None,
            agent: uuid::Uuid::nil().into(),
            project: None,
            harness: "co|dex".into(),
        };
        let nil = uuid::Uuid::nil();
        assert_eq!(
            cell.key(),
            format!("2026-12-12T15|{nil}|-|{nil}|-|api|6:co|dex|m|x")
        );
    }
}
