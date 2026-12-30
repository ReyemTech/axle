use crate::common;

use axle::service::process_metrics::{ProcessMetricsError, ProcessMetricsQuery, report};
use time::{Duration, macros::datetime};

#[tokio::test]
async fn process_metrics_service_validates_filters_and_empty_results() {
    let (store, _db) = common::sqlite_store().await;
    let now = datetime!(2026-12-09 10:00 UTC);
    let defaults = report(&*store, &ProcessMetricsQuery::default(), now)
        .await
        .unwrap();
    assert_eq!(defaults.days, 30);
    assert_eq!(defaults.window_start, "2026-11-09T10:00:00Z");
    assert_eq!(defaults.snapshot_at, "2026-12-09T10:00:00Z");
    assert!(defaults.project.is_none() && defaults.stalled_tasks.is_empty());
    assert!(defaults.flake_rate.is_none());
    assert!(
        defaults
            .stages
            .iter()
            .all(|s| s.completed.mean_seconds.is_none())
    );

    for days in ["7", "30", "90"] {
        let query = ProcessMetricsQuery {
            project: Some("all".into()),
            days: Some(days.into()),
        };
        let data = report(&*store, &query, now).await.unwrap();
        assert_eq!(data.days, days.parse::<u8>().unwrap());
        let since = now - Duration::days(i64::from(data.days));
        assert_eq!(
            data.window_start,
            since
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap()
        );
    }
    let bad = ProcessMetricsQuery {
        project: None,
        days: Some("8".into()),
    };
    assert!(matches!(
        report(&*store, &bad, now).await,
        Err(ProcessMetricsError::Days)
    ));
    let missing = ProcessMetricsQuery {
        project: Some("github.com/acme/missing".into()),
        days: None,
    };
    assert!(matches!(
        report(&*store, &missing, now).await,
        Err(ProcessMetricsError::Project)
    ));
}

fn merge(
    number: i64,
    merged_at: time::OffsetDateTime,
    lead: Option<Duration>,
) -> axle::store::VelocityMerge {
    axle::store::VelocityMerge {
        project_id: None,
        repo: "acme/web".into(),
        number,
        title: "feat: thing".into(),
        merged_at,
        opened_at: lead.map(|l| merged_at - l),
        additions: Some(number),
        deletions: Some(0),
    }
}

#[test]
fn pr_lead_time_percentiles_per_week() {
    use axle::service::velocity::velocity_weeks;
    let until = datetime!(2026-12-09 10:00 UTC);
    let at = until - Duration::days(2);
    let merges = [
        merge(1, at, Some(Duration::hours(1))),
        merge(2, at, Some(Duration::hours(2))),
        merge(3, at, Some(Duration::hours(10))),
        // Not recorded: left out of the lead time, counted as a merge.
        merge(4, at, None),
    ];
    let weeks = velocity_weeks(&merges, until, 2);
    assert_eq!(weeks.len(), 2);
    let last = &weeks[1];
    assert_eq!(last.weeks_before, 0);
    assert_eq!(last.lead_seconds.samples, 3);
    assert_eq!(last.lead_seconds.p50, Some(2 * 3600));
    assert_eq!(last.lead_seconds.p90, Some(10 * 3600));
    assert_eq!(last.not_recorded, 1);
    assert_eq!(last.by_type, vec![("feat", 4)]);
    assert_eq!(weeks[0].lead_seconds.samples, 0);
    assert_eq!(weeks[0].lead_seconds.p50, None);
}

fn span(
    task: axle::domain::TaskId,
    lane: axle::store::SpanLane,
    kind: &str,
    from: i64,
    to: Option<i64>,
) -> axle::store::TaskSpan {
    let t0 = datetime!(2026-12-01 00:00 UTC);
    axle::store::TaskSpan {
        id: uuid::Uuid::now_v7(),
        task_id: task,
        lane,
        kind: kind.into(),
        started_at: t0 + Duration::hours(from),
        ended_at: to.map(|h| t0 + Duration::hours(h)),
        source_ref: None,
        label: String::new(),
    }
}

#[test]
fn feature_time_buckets_union_their_intervals() {
    use axle::service::velocity::feature_time;
    use axle::store::SpanLane::{Agent, Owner};
    let (a, b) = (
        axle::domain::TaskId::from(uuid::Uuid::now_v7()),
        axle::domain::TaskId::from(uuid::Uuid::now_v7()),
    );
    let t0 = datetime!(2026-12-01 00:00 UTC);
    let spans = [
        // Work on two children overlapping 2..4: 0..6 together.
        span(a, Agent, "work", 0, Some(4)),
        span(b, Agent, "work", 2, Some(6)),
        // The owner blocks both children 5..8 and 7..9: 5..9.
        span(a, Owner, "blocked_on_you", 5, Some(8)),
        span(b, Owner, "blocked_on_you", 7, Some(9)),
        // Plan approvals, one open (runs to the end) and one inside it.
        span(a, Owner, "plan_approval", 8, None),
        span(b, Owner, "plan_approval", 9, Some(10)),
        // Points and other lanes are not counted.
        span(a, Agent, "block", 1, Some(1)),
        span(a, Agent, "blocked", 3, Some(4)),
    ];
    let time = feature_time(&spans, t0, t0 + Duration::hours(12));
    assert_eq!(time.work, 6 * 3600);
    assert_eq!(time.blocked_on_you, 4 * 3600);
    assert_eq!(time.plan_approval, 4 * 3600);
    assert_eq!(time.blocked_on_others, 3600);
    assert_eq!(time.ready_to_merge, 0);
    // Clipped to the feature: work before its start is not its time.
    let late = feature_time(&spans, t0 + Duration::hours(3), t0 + Duration::hours(12));
    assert_eq!(late.work, 3 * 3600);
}

/// Child A delivers 4..12 and merges at 6; child B merges at 8 and is released at 11.
fn merged_to_released_spans(released: bool) -> Vec<axle::store::TaskSpan> {
    use axle::store::SpanLane::{Agent, Delivery};
    let (a, b) = (
        axle::domain::TaskId::from(uuid::Uuid::now_v7()),
        axle::domain::TaskId::from(uuid::Uuid::now_v7()),
    );
    let mut spans = vec![
        span(a, Agent, "delivering", 4, Some(12)),
        span(a, Delivery, "merged", 6, Some(6)),
        span(b, Delivery, "merged", 8, Some(8)),
    ];
    if released {
        spans.push(span(b, Delivery, "released", 11, Some(11)));
    }
    spans
}

#[test]
fn feature_time_splits_merged_to_released_out_of_delivering() {
    use axle::service::velocity::feature_time;
    let t0 = datetime!(2026-12-01 00:00 UTC);
    let time = feature_time(
        &merged_to_released_spans(true),
        t0,
        t0 + Duration::hours(12),
    );
    // The last merge (B at 8) to its release (11).
    assert_eq!(time.merged_to_released, 3 * 3600);
    // 4..8 before the merge plus 11..12 after the release.
    assert_eq!(time.delivering, 5 * 3600);
}

#[test]
fn feature_time_without_a_release_has_no_bucket() {
    use axle::service::velocity::feature_time;
    let t0 = datetime!(2026-12-01 00:00 UTC);
    let time = feature_time(
        &merged_to_released_spans(false),
        t0,
        t0 + Duration::hours(12),
    );
    assert_eq!(time.merged_to_released, 0);
    assert_eq!(time.delivering, 8 * 3600);
}

#[test]
fn merge_queue_failure_rate() {
    use axle::service::velocity::merge_queue_health;
    use axle::store::{MergeQueueEvent, MergeQueueEventKind as K};
    let at = datetime!(2026-12-01 00:00 UTC);
    let e = |kind, reason: Option<&str>| MergeQueueEvent {
        project_id: None,
        repo: "acme/web".into(),
        number: 1,
        kind,
        reason: reason.map(Into::into),
        head: None,
        at,
    };
    let h = merge_queue_health(&[
        e(K::Formed, None),
        e(K::Merged, None),
        e(K::Merged, None),
        e(K::Merged, None),
        e(K::Dequeued, Some("FAILED_CHECKS")),
        e(K::Dequeued, Some("MANUAL")),
        e(K::Invalidated, None),
    ]);
    assert_eq!(
        (h.formed, h.merged, h.dequeued, h.invalidated),
        (1, 3, 2, 1)
    );
    assert_eq!(h.failed_checks, 1);
    assert_eq!(h.failure_rate, Some(0.2));
}
