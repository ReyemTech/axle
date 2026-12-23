//! Outbound event webhooks (`docs/extensions.md`, "Event sinks"; spec section 10): each
//! approved `event-sink` receives a signed `POST` of every public event (`axle.event/1`,
//! `crate::events_public`) of the project that approved it, of the types its entry lists.
//!
//! One cursor per sink over the scope's outbox (`event_sinks`): at least once, in order per
//! sink. A failed event blocks the ones after it and is retried first with shared effects-queue
//! backoff. After
//! [`MAX_FAILURES`] failures in a row the approval is set to `stopped` and *Needs you* says
//! so; "Approve again" resumes from the cursor. A new sink starts at its approval, and an
//! event older than [`MAX_AGE`] is skipped, so a resume never floods a sink. Every call
//! goes through `Remote::post`: the egress guard, the registry's secret, the rate limit.

use std::sync::Arc;

use uuid::Uuid;

use crate::clock::Clock;
use crate::domain::ProjectId;
use crate::events_public::{event_id, public_event};
use crate::service::effects::EffectsService;
use crate::service::registry::remote::{Approved, Remote, RemoteError, approved_event_sinks};
use crate::store::{EventSinkClaim, EventSinkSettle, ExtensionAuditWrite, Store, StoreError};

/// How often a worker runs a pass per scope.
pub const EVERY: std::time::Duration = std::time::Duration::from_secs(10);
/// Consecutive failures of one event that switch the sink off (about 45 minutes).
pub const MAX_FAILURES: i32 = 10;
/// Events read per sink and pass.
pub const BATCH: u32 = 200;
/// An event older than this is skipped, not sent.
pub const MAX_AGE: time::Duration = time::Duration::hours(24);
/// How long one pass holds a sink.
const LEASE: time::Duration = time::Duration::minutes(2);
/// A pass starts no call later than this before its lease ends.
const SAFETY: time::Duration = time::Duration::seconds(30);

/// The audit action of a sink's state change; `outcome` names which.
pub const AUDIT_FAILING: &str = "extension.sink_failing";
pub const AUDIT_STOPPED: &str = "extension.stopped";
/// The `extension.stopped` outcome of a sink switched off by failures.
pub const SINK_FAILED: &str = "sink_failed";

pub struct EventSinkService {
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    remote: Arc<Remote>,
    /// The scope's id, for event ids that differ by scope.
    scope: String,
}

impl EventSinkService {
    /// `remote` is kept across passes by the caller, so its rate limit holds.
    pub fn new(
        store: Arc<dyn Store>,
        clock: Arc<dyn Clock>,
        remote: Arc<Remote>,
        scope: String,
    ) -> Self {
        Self {
            store,
            clock,
            remote,
            scope,
        }
    }

    /// One pass over the scope's approved sinks; how many events were delivered.
    pub async fn tick(&self) -> Result<usize, StoreError> {
        let mut projects: Vec<Uuid> = self
            .store
            .all_extension_approvals()
            .await?
            .into_iter()
            .filter(|a| a.state == "enabled")
            .map(|a| a.project_id)
            .collect();
        projects.sort_unstable();
        projects.dedup();
        let mut delivered = 0;
        for project in projects {
            let project = ProjectId::from(project);
            let sinks = approved_event_sinks(&*self.store, project).await?;
            if sinks.is_empty() {
                continue;
            }
            let Some(key) = self.store.get_project(project).await?.map(|p| p.key) else {
                continue;
            };
            for (sink, events, approved_at) in sinks {
                delivered += self
                    .deliver(project, &key, &sink, &events, approved_at)
                    .await?;
            }
        }
        Ok(delivered)
    }

    /// Whether `sink` is still enabled for `project` at the same version and checksum, and
    /// its registry still active: read before each call.
    async fn still_approved(
        &self,
        project: ProjectId,
        sink: &Approved,
    ) -> Result<bool, StoreError> {
        let enabled = self
            .store
            .extension_approvals(project.as_uuid())
            .await?
            .iter()
            .any(|a| {
                a.registry_id == sink.registry_id
                    && a.name == sink.name
                    && a.version == sink.version
                    && a.checksum == sink.checksum
                    && a.state == "enabled"
            });
        Ok(enabled
            && self
                .store
                .list_extension_registries()
                .await?
                .iter()
                .any(|r| r.id == sink.registry_id && r.state == "active"))
    }

    async fn deliver(
        &self,
        project: ProjectId,
        key: &str,
        sink: &Approved,
        events: &[String],
        approved_at: time::OffsetDateTime,
    ) -> Result<usize, StoreError> {
        let now = self.clock.now();
        let holder = Uuid::now_v7().to_string();
        let Some(row) = self
            .store
            .claim_event_sink(&EventSinkClaim {
                project_id: project.as_uuid(),
                registry_id: sink.registry_id,
                name: sink.name.clone(),
                // A new sink starts at its approval: no history, nothing since missed.
                start_after: approved_at,
                holder: holder.clone(),
                until: now + LEASE,
                now,
            })
            .await?
        else {
            return Ok(0);
        };
        let lease_token = row.lease_token.ok_or_else(|| {
            StoreError::Corrupt("claimed event sink has no effects-queue lease token".into())
        })?;
        let (mut cursor, mut failures) = (row.cursor_seq, row.failures);
        let (mut last_error, mut next) = (row.last_error.clone(), None);
        let mut sent = 0;
        let mut failed_store = None;
        for event in self.store.relay_outbox_since(cursor, BATCH).await? {
            // Stop well before the lease ends, so another worker never delivers this sink at
            // the same time.
            let deadline = now + LEASE - SAFETY;
            if self.clock.now() >= deadline {
                break;
            }
            let id = event_id(&self.scope, event.seq);
            // Not before the first approval, even when a late insert or clock skew put an
            // older event after the cursor.
            let fresh = now - event.created_at <= MAX_AGE
                && row
                    .start_after
                    .is_none_or(|cutoff| event.created_at >= cutoff);
            let body = fresh
                .then(|| {
                    public_event(
                        &event.kind,
                        event.payload,
                        project,
                        key,
                        &id,
                        event.created_at,
                    )
                })
                .flatten()
                .filter(|b| {
                    b["type"]
                        .as_str()
                        .is_some_and(|t| events.iter().any(|e| e == t))
                });
            let Some(body) = body else {
                cursor = event.seq;
                continue;
            };
            // A switch-off, a new approval or a disabled registry stops the pass at once.
            if !self.still_approved(project, sink).await? {
                break;
            }
            // The whole call, connection setup and DNS included, ends inside the lease.
            let call = self.remote.post(sink, &body, &id, None);
            let left =
                std::time::Duration::try_from(deadline - self.clock.now()).unwrap_or_default();
            match tokio::time::timeout(left, call)
                .await
                .unwrap_or(Err(RemoteError::Timeout))
            {
                Ok(_) => {
                    cursor = event.seq;
                    sent += 1;
                    failures = 0;
                    last_error = None;
                }
                // Not the sink's fault: the next pass goes on from here.
                Err(RemoteError::RateLimited | RemoteError::NoSecret) => break,
                Err(RemoteError::Store(e)) => {
                    failed_store = Some(e);
                    break;
                }
                Err(e) => {
                    failures += 1;
                    last_error = Some(e.class().to_string());
                    next = Some(now + EffectsService::backoff(i64::from(failures)));
                    break;
                }
            }
        }
        let audit = |action: &str, outcome: &str| ExtensionAuditWrite {
            id: Uuid::now_v7(),
            project_id: Some(project.as_uuid()),
            registry_id: Some(sink.registry_id),
            extension_name: Some(sink.name.clone()),
            action: action.into(),
            outcome: Some(outcome.into()),
            actor: Some("engine".into()),
            created_at: now,
        };
        let (stop, audit) = if failures >= MAX_FAILURES {
            // Switched off; "Approve again" starts a fresh streak at the same event.
            failures = 0;
            next = None;
            (
                Some((sink.version.clone(), sink.checksum.clone())),
                Some(audit(AUDIT_STOPPED, SINK_FAILED)),
            )
        } else if failures == 1 && row.failures == 0 {
            (
                None,
                Some(audit(
                    AUDIT_FAILING,
                    last_error.as_deref().unwrap_or("error"),
                )),
            )
        } else {
            (None, None)
        };
        self.store
            .settle_event_sink(&EventSinkSettle {
                project_id: project.as_uuid(),
                registry_id: sink.registry_id,
                name: sink.name.clone(),
                holder,
                lease_token,
                cursor_seq: cursor,
                failures,
                next_attempt_at: next,
                last_error,
                delivered_at: (sent > 0).then_some(now),
                stop,
                audit,
                now: self.clock.now(),
            })
            .await?;
        match failed_store {
            Some(e) => Err(e),
            None => Ok(sent),
        }
    }
}
