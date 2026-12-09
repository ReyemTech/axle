#[allow(unused_macros)]
mod common;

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
