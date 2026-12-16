//! Webhook patches: a payload that states a change request's fields (`PrFact`) is written
//! onto the stored snapshot without a forge read (see the webhook-first engine design,
//! `docs/superpowers/specs/2026-12-15-webhook-first-engine-design.md`).
//!
//! - `apply` is pure: the ordering guard and the field writes.
//! - `rebase` is what a full read does with the patches it finds stored: those received
//!   before the read started are judged (drift), those received after are applied again.
//! - `apply_facts` is the webhook handler's side: read, `apply`, write back under the
//!   snapshot's `revision` (a compare-and-swap), then project the PR's rows.

use std::collections::BTreeSet;

use time::OffsetDateTime;

use super::merges::MergeRecord;
use super::model::{AppliedPatch, CrState, FieldSet, PrSnapshot, SnapField};
use super::project::Projector;
use super::webhook::{PrFact, QueueMove};
use crate::store::{
    PatchDriftWrite, PrKey, ReadPath, SnapshotWrite, Source, Store, StoreResult, WorkOrigin,
};

/// How many PRs one delivery patches; the rest stay hints (GitHub gives a delivery 10 s).
pub const MAX_PATCHED_PER_DELIVERY: usize = 10;
/// How often a patch reads and writes again after losing the compare-and-swap.
pub const CAS_TRIES: usize = 3;

/// What a new head makes unknown: its commits, files, checks and mergeability.
const AFTER_HEAD: FieldSet = FieldSet::of(&[
    SnapField::Commits,
    SnapField::Files,
    SnapField::Checks,
    SnapField::Mergeability,
]);
/// What a new base makes unknown: the commits and files against it, and mergeability.
const AFTER_BASE: FieldSet = FieldSet::of(&[
    SnapField::Commits,
    SnapField::Files,
    SnapField::Mergeability,
]);
/// The field groups a patch writes.
const PATCHABLE: FieldSet = FieldSet::of(&[
    SnapField::State,
    SnapField::Draft,
    SnapField::Head,
    SnapField::Base,
    SnapField::Queue,
    SnapField::QueueRemoval,
]);

/// What `apply` did to a snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatchOutcome {
    /// The snapshot changed: `written` took the payload's values, `staled` are now stale
    /// (a rule that needs one waits for a read).
    Applied { written: FieldSet, staled: FieldSet },
    /// Nothing changed, and why.
    Ignored(&'static str),
}

/// The field groups whose values `fact` states differently from `s`.
fn differs(s: &PrSnapshot, fact: &PrFact) -> FieldSet {
    let c = &s.change;
    let mut d = FieldSet::EMPTY;
    if c.state != fact.state
        || (fact.state == CrState::Merged
            && (c.merged_at != fact.merged_at || c.merge_commit_sha != fact.merge_commit_sha))
    {
        d.insert(SnapField::State);
    }
    if c.draft != fact.draft {
        d.insert(SnapField::Draft);
    }
    if !c.head_sha.eq_ignore_ascii_case(&fact.head_sha) || c.source_branch != fact.source_branch {
        d.insert(SnapField::Head);
    }
    // The base moved (same branch, new tip): the commits, files and mergeability against
    // it are no longer known, for a PR that just merged too (its merge record waits for the
    // files a read lists again).
    if c.target_branch != fact.target_branch || !c.base_sha.eq_ignore_ascii_case(&fact.base_sha) {
        d.insert(SnapField::Base);
    }
    d
}

/// The queue fields `fact`'s move writes and the ones it leaves unknown, on `s`.
fn queue_fields(s: &PrSnapshot, mv: QueueMove) -> (FieldSet, FieldSet) {
    let Some(q) = &s.merge_queue else {
        // The queue was never read for this PR: nothing to patch onto.
        return (
            FieldSet::EMPTY,
            FieldSet::of(&[SnapField::Queue, SnapField::QueueRemoval]),
        );
    };
    match mv {
        // An addition clears the last removal; the new entry's place is not in the payload.
        QueueMove::Entered => (
            if q.removed.is_some() {
                FieldSet::of(&[SnapField::QueueRemoval])
            } else {
                FieldSet::EMPTY
            },
            FieldSet::of(&[SnapField::Queue]),
        ),
        // It left; the removal's id and reason are not in the payload, never made up.
        QueueMove::Left => (
            if q.entry.is_some() {
                FieldSet::of(&[SnapField::Queue])
            } else {
                FieldSet::EMPTY
            },
            FieldSet::of(&[SnapField::QueueRemoval]),
        ),
    }
}

/// Applies `fact` (from webhook `event`, delivery `delivery`, received at `received_at`)
/// to `s`, the stored snapshot of the same change request:
/// - a merged snapshot is never patched (merged is terminal);
/// - a payload older than the snapshot's `updated_at` is ignored;
/// - one at the same `updated_at` that states other values marks those fields stale (the
///   forge changed twice within its timestamp's resolution); so does one against a
///   snapshot without `updated_at`, which cannot be ordered;
/// - a newer one writes the fields that differ, and marks what they make unknown stale (a
///   new head: commits, files, checks and mergeability; a new base branch, or a new tip of
///   the base: commits, files and mergeability).
///
/// Written fields are fresh as of `received_at`; the patch is recorded on the snapshot.
pub fn apply(
    s: &mut PrSnapshot,
    fact: &PrFact,
    event: &str,
    delivery: Option<&str>,
    received_at: OffsetDateTime,
) -> PatchOutcome {
    if s.change.number != fact.number {
        return PatchOutcome::Ignored("another change request");
    }
    if s.change.state == CrState::Merged {
        return PatchOutcome::Ignored("merged is terminal");
    }
    let diff = differs(s, fact);
    let (queue_written, queue_unknown) = fact
        .queue
        .map_or((FieldSet::EMPTY, FieldSet::EMPTY), |mv| queue_fields(s, mv));
    let ordered = s.change.updated_at.map(|at| fact.updated_at.cmp(&at));
    let (written, mut staled) = match ordered {
        Some(std::cmp::Ordering::Less) => return PatchOutcome::Ignored("older than the snapshot"),
        Some(std::cmp::Ordering::Greater) => (diff.union(queue_written), queue_unknown),
        // A tie, or no order to check against: what differs is unknown, not written, and so
        // is what a head or base that may have moved decides.
        _ => {
            let mut unknown = diff.union(queue_written).union(queue_unknown);
            if diff.contains(SnapField::Head) {
                unknown = unknown.union(AFTER_HEAD);
            }
            if diff.contains(SnapField::Base) {
                unknown = unknown.union(AFTER_BASE);
            }
            (FieldSet::EMPTY, unknown)
        }
    };
    if written.is_empty() && staled.is_empty() {
        // Newer, and the same values: only the order moves on, so an older delivery that
        // arrives later cannot pass the guard.
        // It is kept in the history (without counting as a patch for auto-merge) so a full
        // read that started before it keeps the order too (`rebase`).
        if ordered == Some(std::cmp::Ordering::Greater) {
            s.change.updated_at = Some(fact.updated_at);
            s.patches.push(AppliedPatch {
                event: event.to_string(),
                delivery: delivery.map(str::to_string),
                received_at,
                updated_at: Some(fact.updated_at),
                fields: FieldSet::EMPTY,
                staled: FieldSet::EMPTY,
            });
            super::model::trim_patches(&mut s.patches);
            return PatchOutcome::Applied { written, staled };
        }
        return PatchOutcome::Ignored("already in the snapshot");
    }
    let c = &mut s.change;
    if written.contains(SnapField::State) {
        c.state = fact.state;
        c.merged_at = fact.merged_at;
        c.merge_commit_sha = fact.merge_commit_sha.clone();
    }
    if written.contains(SnapField::Draft) {
        c.draft = fact.draft;
        if !fact.draft {
            c.ready_at = Some(fact.updated_at);
        }
    }
    if written.contains(SnapField::Head) {
        c.head_sha = fact.head_sha.clone();
        c.source_branch = fact.source_branch.clone();
        c.patch_hash = None;
        c.patch_failed_at = None;
        c.files_listed = false;
        staled = staled.union(AFTER_HEAD);
    }
    if written.contains(SnapField::Base) {
        c.target_branch = fact.target_branch.clone();
        c.base_sha = fact.base_sha.clone();
        // The cached diff was against the old base: dropped, so the next read lists the
        // files and computes the patch again instead of reusing it for the new target.
        c.patch_hash = None;
        c.patch_failed_at = None;
        c.files_listed = false;
        staled = staled.union(AFTER_BASE);
    }
    if written.contains(SnapField::Queue)
        && let Some(q) = &mut s.merge_queue
    {
        q.entry = None;
    }
    if written.contains(SnapField::QueueRemoval)
        && let Some(q) = &mut s.merge_queue
    {
        q.removed = None;
    }
    if ordered == Some(std::cmp::Ordering::Greater) {
        s.change.updated_at = Some(fact.updated_at);
    }
    for f in written.iter() {
        s.fresh.insert(f, received_at);
    }
    s.stale = s.stale.difference(written).union(staled);
    s.record_patch(AppliedPatch {
        event: event.to_string(),
        delivery: delivery.map(str::to_string),
        received_at,
        updated_at: Some(fact.updated_at),
        fields: written,
        staled,
    });
    PatchOutcome::Applied { written, staled }
}

/// Copies field group `f` from `from` to `to` (only the groups a patch writes).
fn copy(from: &PrSnapshot, to: &mut PrSnapshot, f: SnapField) {
    let (a, b) = (&from.change, &mut to.change);
    match f {
        SnapField::State => {
            b.state = a.state;
            b.merged_at = a.merged_at;
            b.merge_commit_sha = a.merge_commit_sha.clone();
        }
        SnapField::Draft => {
            b.draft = a.draft;
            b.ready_at = a.ready_at;
        }
        SnapField::Head => {
            b.head_sha = a.head_sha.clone();
            b.source_branch = a.source_branch.clone();
            b.patch_hash = a.patch_hash.clone();
            b.patch_failed_at = a.patch_failed_at;
            b.files_listed = a.files_listed;
        }
        SnapField::Base => {
            b.target_branch = a.target_branch.clone();
            b.base_sha = a.base_sha.clone();
            // The diff cache belongs to the base it was computed against.
            b.patch_hash = a.patch_hash.clone();
            b.patch_failed_at = a.patch_failed_at;
            b.files_listed = a.files_listed;
        }
        SnapField::Queue => {
            if let (Some(t), Some(s)) = (&mut to.merge_queue, &from.merge_queue) {
                t.entry = s.entry.clone();
            }
        }
        SnapField::QueueRemoval => {
            if let (Some(t), Some(s)) = (&mut to.merge_queue, &from.merge_queue) {
                t.removed = s.removed.clone();
            }
        }
        _ => {}
    }
}

/// Whether `a` and `b` hold the same values in field group `f` (a patchable one).
fn same(a: &PrSnapshot, b: &PrSnapshot, f: SnapField) -> bool {
    let (x, y) = (&a.change, &b.change);
    match f {
        SnapField::State => {
            (x.state, x.merged_at, &x.merge_commit_sha)
                == (y.state, y.merged_at, &y.merge_commit_sha)
        }
        SnapField::Draft => x.draft == y.draft,
        SnapField::Head => {
            x.head_sha.eq_ignore_ascii_case(&y.head_sha) && x.source_branch == y.source_branch
        }
        SnapField::Base => {
            x.target_branch == y.target_branch && x.base_sha.eq_ignore_ascii_case(&y.base_sha)
        }
        SnapField::Queue => {
            a.merge_queue.as_ref().map(|q| q.entry.is_some())
                == b.merge_queue.as_ref().map(|q| q.entry.is_some())
        }
        SnapField::QueueRemoval => {
            a.merge_queue.as_ref().and_then(|q| q.removed.as_ref())
                == b.merge_queue.as_ref().and_then(|q| q.removed.as_ref())
        }
        _ => true,
    }
}

/// One drift judgement: a full read found field `field` that a `event` patch wrote the
/// same (`confirmed`) or different.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Judged {
    pub field: SnapField,
    pub event: String,
    pub confirmed: bool,
}

/// Rebases full read `read` on `stored`, the snapshot it replaces:
/// - each patch received before the read started is judged against it: the read confirms
///   or corrects every field it wrote (unless a later patch wrote the field again);
/// - the patches received at or after the read started are kept and applied again, field
///   by field under the ordering guard: a patch newer than the read wins, a tie with other
///   values marks the field stale, an older one loses. Fields stored as stale stay stale
///   while such a patch is kept (it may be what made them so).
///
/// Returns the judgements, for the drift counters.
pub fn rebase(read: &mut PrSnapshot, stored: &PrSnapshot) -> Vec<Judged> {
    let from = read.read_from();
    let (before, after): (Vec<&AppliedPatch>, Vec<&AppliedPatch>) =
        stored.patches.iter().partition(|p| p.received_at < from);
    let later = after.iter().fold(FieldSet::EMPTY, |s, p| s.union(p.fields));
    let mut judged = Vec::new();
    for p in &before {
        for f in p.fields.difference(later).iter() {
            judged.push(Judged {
                field: f,
                event: p.event.clone(),
                confirmed: same(read, stored, f),
            });
        }
    }
    if after.is_empty() {
        return judged;
    }
    let merged = read.change.state == CrState::Merged;
    for f in later.intersection(PATCHABLE).iter() {
        if merged && f == SnapField::State {
            continue;
        }
        let at = after
            .iter()
            .filter(|p| p.fields.contains(f))
            .filter_map(|p| p.updated_at)
            .max();
        let newer = match (at, read.change.updated_at) {
            (Some(p), Some(r)) => p.cmp(&r),
            (Some(_), None) => std::cmp::Ordering::Greater,
            (None, _) => std::cmp::Ordering::Equal,
        };
        match newer {
            std::cmp::Ordering::Greater => {
                copy(stored, read, f);
                read.fresh.insert(f, stored.fresh_at(f));
                if f == SnapField::Head {
                    read.stale = read.stale.union(AFTER_HEAD);
                }
                if f == SnapField::Base {
                    read.stale = read.stale.union(AFTER_BASE);
                }
            }
            std::cmp::Ordering::Equal if !same(read, stored, f) => read.stale.insert(f),
            _ => {}
        }
    }
    // What those patches left unknown stays unknown; what the read refreshed does not.
    read.stale = after.iter().fold(read.stale, |s, p| s.union(p.staled));
    if let Some(at) = after.iter().filter_map(|p| p.updated_at).max()
        && read.change.updated_at.is_none_or(|r| at > r)
    {
        read.change.updated_at = Some(at);
    }
    for p in after {
        read.record_patch(p.clone());
    }
    judged
}

/// The store row of `snap` with JSON `value` (its `source` added by the caller).
pub(crate) fn snapshot_write<'a>(
    snap: &'a PrSnapshot,
    key: &'a PrKey,
    value: &'a serde_json::Value,
) -> SnapshotWrite<'a> {
    SnapshotWrite {
        key,
        head_sha: &snap.change.head_sha,
        base_sha: &snap.change.base_sha,
        state: snap.change.state.as_str(),
        draft: snap.change.draft,
        ci: snap.checks.rollup.as_str(),
        merge_state: snap.change.merge_state.as_str(),
        patch_hash: snap.change.patch_hash.as_deref(),
        snapshot: value,
        credential: &snap.observed_with,
        taken_at: snap.taken_at,
    }
}

/// What `store_read` did with a full read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadStored {
    /// Written (inserted, or rebased onto the stored row under its revision).
    Stored,
    /// The stored row was taken later: nothing written.
    Older,
    /// Every attempt lost to a concurrent write (`CAS_TRIES`): nothing written, so no patch
    /// was written over; the caller retries later.
    Contended,
}

/// Stores `snap`, a full read whose data came from `source`: inserted while no row exists,
/// else rebased onto the stored row (`rebase`) and written under its revision, so a webhook
/// patch received during the read is kept. Its merge is recorded in the write's own
/// transaction (`Store::write_pr_snapshot_merge`): only a winning write records, and a
/// failure stores neither, so the retry records it. The patches it judged are counted at
/// `now`.
pub async fn store_read(
    store: &dyn Store,
    snap: &PrSnapshot,
    source: Option<&Source>,
    now: OffsetDateTime,
) -> StoreResult<ReadStored> {
    let key = snap.key();
    let value_of = |s: &PrSnapshot| {
        let mut v = s.to_json();
        if let (Some(src), Some(o)) = (source, v.as_object_mut()) {
            o.insert("source".into(), src.to_json());
        }
        v
    };
    for _ in 0..CAS_TRIES {
        let Some(row) = store.pr_snapshot(&key).await? else {
            let value = value_of(snap);
            let merge = MergeRecord::of(snap);
            if store
                .write_pr_snapshot_merge(
                    &snapshot_write(snap, &key, &value),
                    None,
                    merge.as_ref().map(|m| m.write(snap)).as_ref(),
                )
                .await?
            {
                return Ok(ReadStored::Stored);
            }
            continue;
        };
        if row.taken_at > snap.taken_at {
            return Ok(ReadStored::Older);
        }
        let mut out = snap.clone();
        let judged = match PrSnapshot::from_stored(&row) {
            Ok(old) => rebase(&mut out, &old),
            Err(_) => Vec::new(),
        };
        let value = value_of(&out);
        let merge = MergeRecord::of(&out);
        if store
            .write_pr_snapshot_merge(
                &snapshot_write(&out, &key, &value),
                Some(row.revision),
                merge.as_ref().map(|m| m.write(&out)).as_ref(),
            )
            .await?
        {
            record_judged(store, &judged, now).await;
            return Ok(ReadStored::Stored);
        }
    }
    Ok(ReadStored::Contended)
}

/// Records `judged` (from a read at `now`) in the drift counters; a failure is logged.
pub async fn record_judged(store: &dyn Store, judged: &[Judged], now: OffsetDateTime) {
    let day = crate::store::webhook_day(now);
    let rows: Vec<PatchDriftWrite<'_>> = judged
        .iter()
        .map(|j| PatchDriftWrite {
            day,
            field: j.field.as_str(),
            event: &j.event,
            patched: 0,
            confirmed: i64::from(j.confirmed),
            corrected: i64::from(!j.confirmed),
        })
        .collect();
    if let Err(e) = store.record_patch_drift(&rows).await {
        eprintln!("axl: engine: patch drift: {e}");
    }
}

/// One webhook delivery's patches (`apply_facts`).
pub struct WebhookPatch<'a> {
    pub repo: &'a super::model::ForgeRepo,
    /// The forge's event name.
    pub event: &'a str,
    /// The delivery id, when the forge sent one.
    pub delivery: Option<&'a str>,
    pub received_at: OffsetDateTime,
}

/// What `apply_facts` did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PatchReport {
    /// Change requests whose fact needs no read: patched in full, or already known.
    pub settled: BTreeSet<i64>,
    /// Snapshots written.
    pub patched: usize,
}

/// Applies `facts` (at most `MAX_PATCHED_PER_DELIVERY`) to the stored snapshots of
/// `p.repo`: each is read, patched (`apply`) and written back with
/// `Store::replace_pr_snapshot` under the revision it was read at, up to `CAS_TRIES` times;
/// a written one is projected into its PR rows with `projector`. A PR is `settled` (its
/// hint need not read it) when the patch left no field stale, or the snapshot already said
/// as much (an older or repeated delivery, a merged PR). A PR without a stored snapshot, one
/// whose patch left a field stale, or one that lost every swap is not: its hint reads it.
pub async fn apply_facts(
    store: &dyn Store,
    projector: Option<&Projector>,
    p: &WebhookPatch<'_>,
    facts: &[PrFact],
) -> StoreResult<PatchReport> {
    let mut report = PatchReport::default();
    let detail = match p.delivery {
        Some(id) => format!("{} delivery {id}", p.event),
        None => p.event.to_string(),
    };
    let source = Source {
        origin: WorkOrigin::Webhook,
        detail: Some(detail),
        reads: vec![ReadPath::Patch],
    };
    for fact in facts.iter().take(MAX_PATCHED_PER_DELIVERY) {
        let key = p.repo.key(fact.number);
        for _ in 0..CAS_TRIES {
            let Some(row) = store.pr_snapshot(&key).await? else {
                break;
            };
            let Ok(previous) = PrSnapshot::from_stored(&row) else {
                break;
            };
            let mut snap = previous.clone();
            let written = match apply(&mut snap, fact, p.event, p.delivery, p.received_at) {
                PatchOutcome::Ignored(_) => {
                    // Nothing new; a read is still owed while a field is stale, or when this
                    // delivery was applied before (a redelivery after a failure: its merge
                    // record or projection may not have happened).
                    let seen = p.delivery.is_some_and(|id| {
                        snap.patches
                            .iter()
                            .any(|a| a.delivery.as_deref() == Some(id))
                    });
                    if snap.stale.is_empty() && !seen {
                        report.settled.insert(fact.number);
                    }
                    break;
                }
                PatchOutcome::Applied { written, .. } => written,
            };
            let mut value = snap.to_json();
            if let Some(o) = value.as_object_mut() {
                // Only a patch that wrote something is the snapshot's source; else it keeps
                // the one it had.
                if !written.is_empty() {
                    o.insert("source".into(), source.to_json());
                } else if let Some(src) = row.snapshot.get("source") {
                    o.insert("source".into(), src.clone());
                }
            }
            // With the write, in one transaction: a failure stores neither, so the
            // redelivery records it, and a losing write records nothing.
            let merge = MergeRecord::of(&snap);
            if !store
                .write_pr_snapshot_merge(
                    &snapshot_write(&snap, &key, &value),
                    Some(row.revision),
                    merge.as_ref().map(|m| m.write(&snap)).as_ref(),
                )
                .await?
            {
                continue;
            }
            report.patched += 1;
            let mut settled = snap.stale.is_empty();
            let day = crate::store::webhook_day(p.received_at);
            let rows: Vec<PatchDriftWrite<'_>> = written
                .iter()
                .map(|f| PatchDriftWrite {
                    day,
                    field: f.as_str(),
                    event: p.event,
                    patched: 1,
                    confirmed: 0,
                    corrected: 0,
                })
                .collect();
            if let Err(e) = store.record_patch_drift(&rows).await {
                eprintln!("axl: engine: patch drift: {e}");
            }
            let moved = !written.is_empty() || snap.stale != previous.stale;
            // The newest stored snapshot, not this one: two deliveries patching the same PR
            // at once then both project the newest.
            let latest = match store.pr_snapshot(&key).await {
                Ok(Some(r)) => PrSnapshot::from_stored(&r).unwrap_or_else(|_| snap.clone()),
                _ => snap.clone(),
            };
            if let Some(projector) = projector
                && moved
                && let Err(e) = projector.project(&latest, Some(&previous)).await
            {
                // The read the hint queues projects it again.
                settled = false;
                eprintln!(
                    "axl: engine: project patched {}#{}: {e}",
                    p.repo.path, fact.number
                );
            }
            if settled {
                report.settled.insert(fact.number);
            }
            break;
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use time::macros::datetime;

    use super::*;
    use crate::delivery::engine::merge_queue::{MergeQueueView, QueueEntry, QueueState};
    use crate::delivery::engine::review::tests::snapshot;

    const T: OffsetDateTime = datetime!(2026-12-09 12:00 UTC);

    fn snap() -> PrSnapshot {
        let mut s = snapshot("aaa");
        s.change.updated_at = Some(T);
        s.mark_full_read(T);
        s
    }

    fn fact(at: OffsetDateTime) -> PrFact {
        PrFact {
            number: 7,
            updated_at: at,
            state: CrState::Open,
            merged_at: None,
            merge_commit_sha: None,
            draft: false,
            head_sha: "aaa".into(),
            source_branch: "feat/thing".into(),
            target_branch: "main".into(),
            base_sha: "base".into(),
            queue: None,
        }
    }

    fn merged(at: OffsetDateTime) -> PrFact {
        PrFact {
            state: CrState::Merged,
            merged_at: Some(at),
            merge_commit_sha: Some("m1".into()),
            ..fact(at)
        }
    }

    fn go(s: &mut PrSnapshot, f: &PrFact) -> PatchOutcome {
        apply(
            s,
            f,
            "pull_request",
            Some("d1"),
            T + time::Duration::minutes(5),
        )
    }

    #[test]
    fn a_newer_merge_writes_state() {
        let mut s = snap();
        let at = T + time::Duration::minutes(1);
        assert_eq!(
            go(&mut s, &merged(at)),
            PatchOutcome::Applied {
                written: FieldSet::of(&[SnapField::State]),
                staled: FieldSet::EMPTY
            }
        );
        assert_eq!(s.change.state, CrState::Merged);
        assert_eq!(s.change.merge_commit_sha.as_deref(), Some("m1"));
        assert!(s.stale.is_empty(), "the same base: the files stand");
        assert_eq!(s.change.updated_at, Some(at));
        assert_eq!(s.patches.len(), 1);
        assert_eq!(s.fresh_at(SnapField::State), T + time::Duration::minutes(5));
        // Merged is terminal: a later reopen is ignored, whatever its time.
        let mut open = fact(at + time::Duration::minutes(1));
        open.state = CrState::Open;
        assert_eq!(
            go(&mut s, &open),
            PatchOutcome::Ignored("merged is terminal")
        );
    }

    #[test]
    fn older_duplicate_and_tie() {
        let mut s = snap();
        let mut closed = fact(T - time::Duration::seconds(1));
        closed.state = CrState::Closed;
        assert_eq!(
            go(&mut s, &closed),
            PatchOutcome::Ignored("older than the snapshot")
        );
        // Newer with the same values: only the order moves on, so the older close below
        // cannot pass the guard any more.
        assert_eq!(
            go(&mut s, &fact(T + time::Duration::minutes(1))),
            PatchOutcome::Applied {
                written: FieldSet::EMPTY,
                staled: FieldSet::EMPTY
            }
        );
        assert_eq!(s.change.updated_at, Some(T + time::Duration::minutes(1)));
        assert_eq!(s.patches.len(), 1, "kept for a read that started before it");
        assert_eq!(s.patched_at, None, "not a patch auto-merge waits on");
        assert_eq!(
            go(&mut s, &fact(T + time::Duration::minutes(1))),
            PatchOutcome::Ignored("already in the snapshot")
        );
        s.change.updated_at = Some(T);
        // Same second, other values: stale, not guessed.
        closed.updated_at = T;
        assert_eq!(
            go(&mut s, &closed),
            PatchOutcome::Applied {
                written: FieldSet::EMPTY,
                staled: FieldSet::of(&[SnapField::State])
            }
        );
        assert_eq!(s.change.state, CrState::Open);
        assert!(s.stale.contains(SnapField::State));
        // A snapshot that cannot be ordered: the same.
        let mut s = snap();
        s.change.updated_at = None;
        closed.updated_at = T + time::Duration::minutes(1);
        assert!(
            matches!(go(&mut s, &closed), PatchOutcome::Applied { written, .. } if written.is_empty())
        );
    }

    #[test]
    fn another_head_marks_what_it_makes_unknown() {
        let mut s = snap();
        let mut f = fact(T + time::Duration::minutes(1));
        f.head_sha = "bbb".into();
        f.draft = true;
        let PatchOutcome::Applied { written, staled } = go(&mut s, &f) else {
            panic!()
        };
        assert_eq!(written, FieldSet::of(&[SnapField::Draft, SnapField::Head]));
        assert_eq!(staled, AFTER_HEAD);
        assert_eq!(s.change.head_sha, "bbb");
        assert_eq!(s.change.patch_hash, None);
        assert!(s.stale.contains(SnapField::Checks));
        let mut other = fact(T + time::Duration::minutes(2));
        other.number = 8;
        assert_eq!(
            go(&mut s, &other),
            PatchOutcome::Ignored("another change request")
        );
    }

    #[test]
    fn a_merge_at_a_moved_base_waits_for_the_files() {
        let mut s = snap();
        let mut f = merged(T + time::Duration::minutes(1));
        f.base_sha = "base2".into();
        let PatchOutcome::Applied { written, staled } = go(&mut s, &f) else {
            panic!()
        };
        assert_eq!(written, FieldSet::of(&[SnapField::State, SnapField::Base]));
        assert!(staled.contains(SnapField::Files));
        assert_eq!(s.change.state, CrState::Merged);
    }

    #[test]
    fn a_tied_other_head_makes_what_it_decides_unknown() {
        let mut s = snap();
        let mut f = fact(T);
        f.head_sha = "bbb".into();
        f.target_branch = "release".into();
        let PatchOutcome::Applied { written, staled } = go(&mut s, &f) else {
            panic!()
        };
        assert!(written.is_empty());
        for f in [
            SnapField::Head,
            SnapField::Base,
            SnapField::Commits,
            SnapField::Files,
            SnapField::Checks,
            SnapField::Mergeability,
        ] {
            assert!(staled.contains(f) && s.stale.contains(f), "{f:?}");
        }
        assert_eq!(s.change.head_sha, "aaa", "a tie writes nothing");
    }

    #[test]
    fn repeats_never_push_out_a_field_change() {
        let mut s = snap();
        let mut f = fact(T + time::Duration::minutes(1));
        f.draft = true;
        go(&mut s, &f);
        for i in 2..40 {
            let mut r = fact(T + time::Duration::minutes(i));
            r.draft = true;
            go(&mut s, &r);
        }
        assert_eq!(s.patches.len(), super::super::model::PATCH_HISTORY_MAX);
        assert_eq!(s.patches[0].fields, FieldSet::of(&[SnapField::Draft]));
        // More field changes than the history holds: the oldest folds into the next.
        let mut h = snap();
        let mut f = fact(T + time::Duration::minutes(1));
        f.target_branch = "release".into();
        go(&mut h, &f);
        for i in 2..30 {
            let mut d = fact(T + time::Duration::minutes(i));
            d.target_branch = "release".into();
            d.draft = i % 2 == 0;
            go(&mut h, &d);
        }
        assert_eq!(h.patches.len(), super::super::model::PATCH_HISTORY_MAX);
        assert!(
            h.patches[0].fields.contains(SnapField::Base),
            "kept for a read"
        );
    }

    #[test]
    fn a_repeat_after_a_full_history_keeps_the_newest_watermark() {
        let mut s = snap();
        // 20 field changes fill the history.
        for i in 1..=super::super::model::PATCH_HISTORY_MAX as i64 {
            let mut d = fact(T + time::Duration::minutes(i));
            d.draft = i % 2 == 1;
            go(&mut s, &d);
        }
        assert!(s.patches.iter().all(|p| !p.fields.is_empty()));
        // A newer repeat: kept as the newest entry with its watermark.
        let at = T + time::Duration::minutes(50);
        let mut r = fact(at);
        r.draft = s.change.draft;
        go(&mut s, &r);
        assert_eq!(s.patches.len(), super::super::model::PATCH_HISTORY_MAX);
        let newest = s.patches.last().unwrap();
        assert_eq!(newest.updated_at, Some(at));
        assert!(newest.fields.is_empty());
        // The oldest field change folded into the next, not lost.
        assert!(s.patches[0].fields.contains(SnapField::Draft));
        // A read that started before all of them keeps the newest order.
        let mut read = snapshot("aaa");
        read.change.updated_at = Some(T);
        read.read_started_at = Some(T);
        read.taken_at = T + time::Duration::hours(1);
        read.mark_full_read(T);
        rebase(&mut read, &s);
        assert_eq!(read.change.updated_at, Some(at));
    }

    #[test]
    fn a_retarget_drops_the_cached_diff() {
        let mut s = snap();
        s.change.files_listed = true;
        s.change.patch_failed_at = Some(T);
        let mut f = fact(T + time::Duration::minutes(1));
        f.target_branch = "release".into();
        f.base_sha = "base2".into();
        let PatchOutcome::Applied { written, staled } = go(&mut s, &f) else {
            panic!()
        };
        assert_eq!(written, FieldSet::of(&[SnapField::Base]));
        assert_eq!(staled, AFTER_BASE);
        assert_eq!(s.change.head_sha, "aaa", "the head is unchanged");
        assert_eq!(s.change.target_branch, "release");
        assert_eq!(s.change.patch_hash, None);
        assert_eq!(s.change.patch_failed_at, None);
        assert!(!s.change.files_listed);
        for f in [
            SnapField::Files,
            SnapField::Commits,
            SnapField::Mergeability,
        ] {
            assert!(s.stale.contains(f), "{f:?}");
        }
        // A read that started before the retarget keeps it, and the dropped cache with it.
        let mut read = snapshot("aaa");
        read.change.updated_at = Some(T);
        read.change.files_listed = true;
        read.read_started_at = Some(T + time::Duration::minutes(2));
        read.taken_at = T + time::Duration::minutes(6);
        read.mark_full_read(T + time::Duration::minutes(2));
        rebase(&mut read, &s);
        assert_eq!(read.change.target_branch, "release");
        assert_eq!(read.change.patch_hash, None);
        assert!(!read.change.files_listed);
        assert!(read.stale.contains(SnapField::Files));
    }

    #[test]
    fn queue_moves_never_make_up_a_removal() {
        let mut s = snap();
        s.merge_queue = Some(MergeQueueView {
            entry: Some(QueueEntry {
                state: QueueState::Queued,
                position: 1,
                enqueued_at: None,
            }),
            removed: None,
        });
        let mut f = fact(T + time::Duration::minutes(1));
        f.queue = Some(QueueMove::Left);
        assert_eq!(
            go(&mut s, &f),
            PatchOutcome::Applied {
                written: FieldSet::of(&[SnapField::Queue]),
                staled: FieldSet::of(&[SnapField::QueueRemoval])
            }
        );
        let q = s.merge_queue.as_ref().unwrap();
        assert!(q.entry.is_none() && q.removed.is_none());
        // Never read: both unknown.
        let mut s = snap();
        f.queue = Some(QueueMove::Entered);
        assert!(
            matches!(go(&mut s, &f), PatchOutcome::Applied { staled, .. }
            if staled == FieldSet::of(&[SnapField::Queue, SnapField::QueueRemoval]))
        );
    }

    #[test]
    fn a_read_started_before_a_patch_keeps_it() {
        let mut stored = snap();
        let at = T + time::Duration::minutes(1);
        go(&mut stored, &merged(at));
        // The read started before the patch arrived and saw the PR open.
        let mut read = snapshot("aaa");
        read.change.updated_at = Some(T);
        read.read_started_at = Some(T + time::Duration::minutes(2));
        read.taken_at = T + time::Duration::minutes(6);
        read.mark_full_read(T + time::Duration::minutes(2));
        assert!(rebase(&mut read, &stored).is_empty());
        assert_eq!(read.change.state, CrState::Merged);
        assert_eq!(read.patches.len(), 1);
        assert_eq!(read.change.updated_at, Some(at));
        // A read that started after it judges it: confirmed, and the patch is dropped.
        let mut later = snapshot("aaa");
        later.change.state = CrState::Merged;
        later.change.merged_at = Some(at);
        later.change.merge_commit_sha = Some("m1".into());
        later.change.updated_at = Some(at);
        later.taken_at = T + time::Duration::minutes(10);
        later.mark_full_read(T + time::Duration::minutes(10));
        assert_eq!(
            rebase(&mut later, &read),
            vec![Judged {
                field: SnapField::State,
                event: "pull_request".into(),
                confirmed: true
            }]
        );
        assert!(later.patches.is_empty());
        // One that found it different corrects it.
        let mut wrong = snapshot("aaa");
        wrong.taken_at = T + time::Duration::minutes(10);
        wrong.mark_full_read(T + time::Duration::minutes(10));
        assert!(!rebase(&mut wrong, &read)[0].confirmed);
    }
}
