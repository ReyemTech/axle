//! Commit containment through the compare API, against a scripted comparer: which compares
//! are made, what they decide, and what the budget defers.

use std::collections::HashMap;

use axle::delivery::github::api::{Compare, CompareCommit};
use axle::delivery::github::contain::{CompareRead, Comparer, Waiting, contained, contains};
use axle::domain::TaskId;
use time::OffsetDateTime;
use time::macros::datetime;

const PREV_AT: OffsetDateTime = datetime!(2026-11-28 10:00 UTC);

/// Answers `base...head` from a script; counts what it was asked; `budget` compares at most.
struct Scripted {
    answers: HashMap<String, CompareRead>,
    asked: Vec<String>,
    budget: u32,
}

impl Scripted {
    fn new(budget: u32) -> Self {
        Self {
            answers: HashMap::new(),
            asked: Vec::new(),
            budget,
        }
    }

    fn on(mut self, base: &str, head: &str, read: CompareRead) -> Self {
        self.answers.insert(format!("{base}...{head}"), read);
        self
    }
}

impl Comparer for Scripted {
    async fn compare(&mut self, base: &str, head: &str) -> CompareRead {
        if self.budget == 0 {
            return CompareRead::NoRoom;
        }
        self.budget -= 1;
        let key = format!("{base}...{head}");
        self.asked.push(key.clone());
        self.answers
            .get(&key)
            .cloned()
            .unwrap_or(CompareRead::Missing)
    }
}

fn cmp(status: &str, shas: &[&str], total: u32) -> CompareRead {
    CompareRead::Got(Compare {
        status: status.into(),
        total_commits: total,
        commits: shas
            .iter()
            .map(|s| CompareCommit { sha: s.to_string() })
            .collect(),
    })
}

fn waiting(sha: &str, merged_at: OffsetDateTime) -> Waiting {
    Waiting {
        task: TaskId::new(),
        merge_sha: sha.into(),
        merged_at,
        recorded_at: merged_at,
    }
}

fn before() -> OffsetDateTime {
    PREV_AT - time::Duration::hours(1)
}

fn after() -> OffsetDateTime {
    PREV_AT + time::Duration::minutes(5)
}

#[tokio::test]
async fn compare_status_rules() {
    assert!(contains("ahead"));
    assert!(contains("identical"));
    assert!(!contains("behind"));
    assert!(!contains("diverged"));
    let ws: Vec<Waiting> = ["a1", "b2", "c3", "d4"]
        .iter()
        .map(|s| waiting(s, before()))
        .collect();
    let mut c = Scripted::new(10)
        .on("a1", "ff", cmp("ahead", &[], 3))
        .on("b2", "ff", cmp("identical", &[], 0))
        .on("c3", "ff", cmp("behind", &[], 0))
        .on("d4", "ff", cmp("diverged", &[], 2));
    let got = contained(&mut c, &ws, None, "ff", None).await;
    assert_eq!(got.contained, vec![ws[0].task, ws[1].task]);
    assert_eq!(got.not_contained, vec![ws[2].task, ws[3].task]);
    assert!(got.deferred.is_empty());
    assert_eq!(got.requests, 4);
}

#[tokio::test]
async fn list_marks_contained() {
    let ws = vec![
        waiting("a1", after()),
        waiting("B2", after()),
        waiting("c3", after()),
    ];
    let mut c = Scripted::new(10).on("pp", "ff", cmp("ahead", &["a1", "b2", "ff"], 3));
    let got = contained(&mut c, &ws, Some(("pp", PREV_AT)), "ff", None).await;
    assert_eq!(got.contained, vec![ws[0].task, ws[1].task]);
    assert_eq!(got.not_contained, vec![ws[2].task]);
    assert_eq!(got.requests, 1);
    assert_eq!(c.asked, ["pp...ff"]);
}

#[tokio::test]
async fn absent_task_merged_before_previous_gets_its_own_compare() {
    let ws = vec![waiting("a1", after()), waiting("old", before())];
    let mut c = Scripted::new(10)
        .on("pp", "ff", cmp("ahead", &["a1"], 1))
        .on("old", "ff", cmp("ahead", &[], 9));
    let got = contained(&mut c, &ws, Some(("pp", PREV_AT)), "ff", None).await;
    assert_eq!(got.contained, vec![ws[0].task, ws[1].task]);
    assert_eq!(c.asked, ["pp...ff", "old...ff"]);
}

#[tokio::test]
async fn truncated_list_falls_back() {
    let ws = vec![waiting("a1", after()), waiting("b2", after())];
    let listed: Vec<String> = (0..250).map(|i| format!("{i:040x}")).collect();
    let refs: Vec<&str> = listed.iter().map(String::as_str).collect();
    let mut c = Scripted::new(10)
        .on("pp", "ff", cmp("ahead", &refs, 400))
        .on("a1", "ff", cmp("ahead", &[], 0))
        .on("b2", "ff", cmp("behind", &[], 0));
    let got = contained(&mut c, &ws, Some(("pp", PREV_AT)), "ff", None).await;
    assert_eq!(got.contained, vec![ws[0].task]);
    assert_eq!(got.not_contained, vec![ws[1].task]);
    assert_eq!(c.asked, ["pp...ff", "a1...ff", "b2...ff"]);
    // A list from a previous release the new one does not descend from is not trusted
    // either.
    let mut c = Scripted::new(10)
        .on("pp", "ff", cmp("diverged", &["a1"], 1))
        .on("a1", "ff", cmp("ahead", &[], 0))
        .on("b2", "ff", cmp("ahead", &[], 0));
    let got = contained(&mut c, &ws, Some(("pp", PREV_AT)), "ff", None).await;
    assert_eq!(got.contained, vec![ws[0].task, ws[1].task]);
    assert_eq!(got.requests, 3);
}

#[tokio::test]
async fn no_previous_compares_each() {
    let ws = vec![waiting("a1", before()), waiting("b2", before())];
    let mut c =
        Scripted::new(10)
            .on("a1", "ff", cmp("ahead", &[], 0))
            .on("b2", "ff", cmp("ahead", &[], 0));
    let got = contained(&mut c, &ws, None, "ff", None).await;
    assert_eq!(got.contained.len(), 2);
    assert_eq!(c.asked, ["a1...ff", "b2...ff"]);
}

#[tokio::test]
async fn merged_after_target_needs_no_compare() {
    let ws = vec![waiting("a1", after())];
    let mut c = Scripted::new(10);
    let got = contained(&mut c, &ws, None, "ff", Some(PREV_AT)).await;
    assert_eq!(got.not_contained, vec![ws[0].task]);
    assert_eq!(got.requests, 0);
    assert!(c.asked.is_empty());
}

#[tokio::test]
async fn unknown_commit_is_not_contained_and_a_failure_defers() {
    let ws = vec![waiting("a1", before()), waiting("b2", before())];
    let mut c = Scripted::new(10).on("b2", "ff", CompareRead::Failed);
    let got = contained(&mut c, &ws, None, "ff", None).await;
    assert_eq!(got.not_contained, vec![ws[0].task]);
    assert_eq!(got.deferred, vec![ws[1].task]);
    assert_eq!(got.requests, 2);
}

#[tokio::test]
async fn budget_defers() {
    let ws: Vec<Waiting> = ["a1", "b2", "c3", "d4"]
        .iter()
        .map(|s| waiting(s, before()))
        .collect();
    let mut c =
        Scripted::new(2)
            .on("a1", "ff", cmp("ahead", &[], 0))
            .on("b2", "ff", cmp("behind", &[], 0));
    let got = contained(&mut c, &ws, None, "ff", None).await;
    assert_eq!(got.contained, vec![ws[0].task]);
    assert_eq!(got.not_contained, vec![ws[1].task]);
    assert_eq!(got.deferred, vec![ws[2].task, ws[3].task]);
    assert_eq!(got.requests, 2);
    // No room even for the list compare: everything waits.
    let mut c = Scripted::new(0);
    let got = contained(&mut c, &ws, Some(("pp", PREV_AT)), "ff", None).await;
    assert_eq!(got.deferred.len(), 4);
    assert_eq!(got.requests, 0);
}

#[tokio::test]
async fn range_read_says_whether_the_range_compare_was_answered() {
    let ws = vec![waiting("a1", before())];
    // Answered but unusable (cut off): read, and the task still needs its own compare.
    let listed: Vec<String> = (0..250).map(|i| format!("{i:040x}")).collect();
    let refs: Vec<&str> = listed.iter().map(String::as_str).collect();
    let mut c = Scripted::new(1).on("pp", "ff", cmp("ahead", &refs, 400));
    let got = contained(&mut c, &ws, Some(("pp", PREV_AT)), "ff", None).await;
    assert!(got.range_read);
    assert_eq!(got.deferred, vec![ws[0].task]);
    // GitHub knows no such previous commit: read too.
    let mut c = Scripted::new(1);
    assert!(
        contained(&mut c, &ws, Some(("pp", PREV_AT)), "ff", None)
            .await
            .range_read
    );
    // Failed, no room, or no previous: not read.
    let mut c = Scripted::new(1).on("pp", "ff", CompareRead::Failed);
    assert!(
        !contained(&mut c, &ws, Some(("pp", PREV_AT)), "ff", None)
            .await
            .range_read
    );
    let mut c = Scripted::new(0);
    assert!(
        !contained(&mut c, &ws, Some(("pp", PREV_AT)), "ff", None)
            .await
            .range_read
    );
    let mut c = Scripted::new(1).on("a1", "ff", cmp("ahead", &[], 0));
    assert!(!contained(&mut c, &ws, None, "ff", None).await.range_read);
}
