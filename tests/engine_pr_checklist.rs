//! The PR verification checklist: the `pr_checklist` rule's render from facts at the head,
//! and its handler's body rewrite against a stub GitHub.

use crate::common;

use axle::clock::TestClock;
use axle::delivery::engine::checklist::{PrChecklistHandler, PrChecklistItemHandler};
use axle::delivery::engine::decide::pr_checklist::{
    ChecklistFacts, END, ExtraItem, PrChecklist, START, facts,
};
use axle::delivery::engine::decide::{
    Action, Decision, DeliveryContext, RuleContext, TaskLink, auto_merge, stack_order,
};
use axle::delivery::engine::model::PrSnapshot;
use axle::delivery::engine::registry::{ActionHandler, ActionTarget, HandlerOutcome, Rule};
use axle::delivery::engine::review::Codex;
use axle::delivery::github::client::GithubClient;
use axle::delivery::github::credentials::{SecretToken, StaticToken};
use axle::domain::{Actor, TaskEvent, TaskEventKind, TaskId};
use axle::store::{EngineMark, PrKey};
use common::github_stub::{GithubStub, StubResponse};
use serde_json::json;
use std::sync::Arc;
use time::macros::datetime;
use uuid::Uuid;

const HEAD_A: &str = "aaaaaaa1111111111111111111111111111111111";
const HEAD_B: &str = "bbbbbbb2222222222222222222222222222222222";

fn snapshot(head: &str, rollup: &str) -> PrSnapshot {
    serde_json::from_value(json!({
        "repo": {"forge":"github", "host":"github.com", "path":"acme/web"},
        "change": {
            "number":4, "state":"open", "draft":false, "title":"feat: endpoint",
            "author":{"login":"octo","bot":false}, "source_branch":"feature",
            "target_branch":"main", "default_branch":"main", "head_sha":head,
            "base_sha":"base", "mergeable":true, "merge_state":"clean",
            "commits":[], "commits_complete":true, "files":[], "files_complete":true,
            "patch_hash":null, "merge_commit_sha":null, "merged_at":null,
            "merge_method":null
        },
        "checks":{"rollup":rollup,"complete":true,"items":[]},
        "reviews":{"items":[],"complete":true},
        "threads":{"items":[],"complete":true},
        "conversation":{"comments":[],"complete":true},
        "taken_at":"2026-12-15T10:00:00Z", "observed_with":"test"
    }))
    .unwrap()
}

fn decide(s: &PrSnapshot, marks: &[EngineMark], checklist: ChecklistFacts) -> Decision {
    let delivery = DeliveryContext {
        checklist,
        ..DeliveryContext::default()
    };
    let context = RuleContext {
        task: Some(TaskLink {
            task_id: Uuid::nil(),
            status: axle::domain::TaskStatus::Review,
            stage: None,
            completed_at: None,
            live_children: 0,
            expected_prs: None,
            specs_pending: None,
        }),
        review_max_rounds: 0,
        review_timeout: time::Duration::minutes(30),
        first_round_wait: time::Duration::minutes(15),
        review_blocking_severity: axle::domain::Severity::P2,
        can_write: true,
        reviewer: &Codex,
        auto_complete: false,
        retarget_stacked: false,
        register_stacks: false,
        stack: &[],
        parents: &[],
        unlinked_parents: &[],
        unread_bases: &[],
        siblings: &[],
        unlinked_siblings: &[],
        stack_members: &[],
        delivery: &delivery,
        extensions: &Default::default(),
        auto_merge: auto_merge::off(),
        stack_order: stack_order::none(),
    };
    PrChecklist.decide(s, marks, &context, datetime!(2026-12-15 10:05 UTC))
}

fn ticked() -> ChecklistFacts {
    ChecklistFacts {
        enabled: true,
        specs: Some((3, 3)),
        guardrails: Some(true),
        local_review: Some(("codex".into(), "clean".into())),
        ..ChecklistFacts::default()
    }
}

fn acted(d: Decision) -> Action {
    match d {
        Decision::Act(a) => a,
        other => panic!("expected an action, got {other:?}"),
    }
}

fn section(a: &Action) -> String {
    a.kind.detail()["section"].as_str().unwrap().to_string()
}

/// The mark the handler would write after performing `a` at `head`.
fn mark_of(a: &Action, head: &str) -> EngineMark {
    mark_at(a, head, datetime!(2026-12-15 10:00 UTC))
}

fn mark_at(a: &Action, head: &str, at: time::OffsetDateTime) -> EngineMark {
    let d = a.kind.detail();
    EngineMark {
        key: snapshot(head, "none").key(),
        head_sha: head.into(),
        rule: "pr_checklist".into(),
        detail: json!({
            "digest": d["digest"], "ci_green_head": d["ci_green_head"],
            "action_key": a.idempotency_key, "inserted": true, "removed": false,
            "seq": d["seq"],
        }),
        created_at: at,
    }
}

fn event(task: TaskId, kind: TaskEventKind, payload: serde_json::Value) -> TaskEvent {
    TaskEvent {
        id: Uuid::now_v7(),
        task_id: task,
        at: datetime!(2026-12-15 10:00 UTC),
        actor: Actor::Human,
        kind,
        note: None,
        payload: Some(payload),
    }
}

#[test]
fn renders_items_from_facts_at_the_head() {
    let task = TaskId::new();
    let spec = |n: &str| json!({"name": n, "given": "g", "when": "w", "then": "t", "run": format!("run {n}")});
    let reported = |n: &str, passed: bool| json!({"name": n, "run": format!("run {n}"), "expect": "pass", "passed": passed});
    let events = vec![
        event(
            task,
            TaskEventKind::PlanSubmitted,
            json!({"plan": Uuid::nil(), "specs": [spec("a"), spec("b"), spec("c")]}),
        ),
        event(task, TaskEventKind::PlanApproved, json!({})),
        event(
            task,
            TaskEventKind::Checked,
            json!({"head": HEAD_A, "dirty": false, "passed": true,
                   "specs": [reported("a", true), reported("b", true), reported("c", false)]}),
        ),
    ];
    let f = facts(true, &events, task, HEAD_A, &[], None);
    assert_eq!(f.specs, Some((2, 3)));
    let text = section(&acted(decide(&snapshot(HEAD_A, "passing"), &[], f)));
    assert!(text.starts_with(START) && text.ends_with(END), "{text}");
    assert!(
        text.contains("- [ ] Specs: 2 of 3 pass at `aaaaaaa`"),
        "{text}"
    );
    assert!(
        text.contains("- [x] Guardrails: `axl check` passed at `aaaaaaa`"),
        "{text}"
    );
    assert!(
        text.contains("- [ ] Local review: none recorded at `aaaaaaa`"),
        "{text}"
    );
    assert!(text.contains("- [x] CI: green at `aaaaaaa`"), "{text}");
    assert!(
        text.contains("- [x] Review threads: all resolved"),
        "{text}"
    );

    // Step 2's recorded review on the checked event is read when present.
    let mut with_review = events.clone();
    with_review[2].payload.as_mut().unwrap()["review"] =
        json!({"reviewer": "codex", "outcome": "clean"});
    let f = facts(true, &with_review, task, HEAD_A, &[], None);
    assert_eq!(f.local_review, Some(("codex".into(), "clean".into())));

    let no_specs = facts(true, &events[2..], task, HEAD_A, &[], None);
    assert_eq!(no_specs.specs, None);
    let text = section(&acted(decide(&snapshot(HEAD_A, "passing"), &[], no_specs)));
    assert!(!text.contains("Specs:"), "{text}");
}

/// A parent with approved specs a, b and c, and its step's events at `HEAD_A`: a check
/// reporting `reports`.
fn step_with_parent(
    reports: serde_json::Value,
) -> (TaskId, Vec<TaskEvent>, TaskId, Vec<TaskEvent>) {
    let spec = |n: &str| json!({"name": n, "given": "g", "when": "w", "then": "t", "run": format!("run {n}")});
    let (parent, step) = (TaskId::new(), TaskId::new());
    let parent_events = vec![
        event(
            parent,
            TaskEventKind::PlanSubmitted,
            json!({"plan": Uuid::nil(), "specs": [spec("a"), spec("b"), spec("c")]}),
        ),
        event(parent, TaskEventKind::PlanApproved, json!({})),
    ];
    let step_events = vec![event(
        step,
        TaskEventKind::Checked,
        json!({"head": HEAD_A, "dirty": false, "passed": true, "specs": reports}),
    )];
    (parent, parent_events, step, step_events)
}

#[test]
fn a_step_pr_shows_its_parents_specs() {
    let (parent, parent_events, step, mut events) = step_with_parent(json!([]));
    let file = axle::domain::short_id(parent);
    let reported = |n: &str, passed: bool| json!({"name": n, "run": format!("run {n}"), "expect": "pass", "passed": passed, "file": file});
    events[0].payload.as_mut().unwrap()["specs"] = json!([
        reported("a", true),
        reported("b", true),
        reported("c", false)
    ]);
    let f = facts(
        true,
        &events,
        step,
        HEAD_A,
        &[],
        Some((parent, &parent_events)),
    );
    assert_eq!(f.specs, Some((2, 3)));
    assert_eq!(f.specs_of.as_deref(), Some(file.as_str()));
    let text = section(&acted(decide(&snapshot(HEAD_A, "passing"), &[], f)));
    let line = format!("- [ ] Specs ({file}): 2 of 3 pass at `aaaaaaa`");
    assert!(text.contains(&line), "{line}\n{text}");

    // All three reported: ticked.
    events[0].payload.as_mut().unwrap()["specs"] = json!([
        reported("a", true),
        reported("b", true),
        reported("c", true)
    ]);
    let f = facts(
        true,
        &events,
        step,
        HEAD_A,
        &[],
        Some((parent, &parent_events)),
    );
    let text = section(&acted(decide(&snapshot(HEAD_A, "passing"), &[], f)));
    let line = format!("- [x] Specs ({file}): 3 of 3 pass at `aaaaaaa`");
    assert!(text.contains(&line), "{line}\n{text}");
}

#[test]
fn a_step_pr_without_a_parent_file_report_is_unticked() {
    // File-less reports belong to the step itself, never to its parent.
    let fileless =
        |n: &str| json!({"name": n, "run": format!("run {n}"), "expect": "pass", "passed": true});
    let (parent, parent_events, step, events) =
        step_with_parent(json!([fileless("a"), fileless("b"), fileless("c")]));
    let file = axle::domain::short_id(parent);
    let f = facts(
        true,
        &events,
        step,
        HEAD_A,
        &[],
        Some((parent, &parent_events)),
    );
    assert_eq!(f.specs, Some((0, 3)));
    let text = section(&acted(decide(&snapshot(HEAD_A, "passing"), &[], f)));
    let line = format!("- [ ] Specs ({file}): 0 of 3 pass at `aaaaaaa`");
    assert!(text.contains(&line), "{line}\n{text}");

    // A task with approved specs of its own renders them, whatever its parent has.
    let spec = |n: &str| json!({"name": n, "given": "g", "when": "w", "then": "t", "run": format!("run {n}")});
    let own = vec![
        event(
            step,
            TaskEventKind::PlanSubmitted,
            json!({"plan": Uuid::nil(), "specs": [spec("x")]}),
        ),
        event(step, TaskEventKind::PlanApproved, json!({})),
        event(
            step,
            TaskEventKind::Checked,
            json!({"head": HEAD_A, "dirty": false, "passed": true, "specs": [fileless("x")]}),
        ),
    ];
    let f = facts(
        true,
        &own,
        step,
        HEAD_A,
        &[],
        Some((parent, &parent_events)),
    );
    assert_eq!((f.specs, f.specs_of.as_deref()), (Some((1, 1)), None));
    let text = section(&acted(decide(&snapshot(HEAD_A, "passing"), &[], f)));
    assert!(
        text.contains("- [x] Specs: 1 of 1 pass at `aaaaaaa`"),
        "{text}"
    );
}

#[test]
fn a_new_head_unticks_head_items() {
    let a = acted(decide(&snapshot(HEAD_A, "passing"), &[], ticked()));
    assert!(!section(&a).contains("- [ ]"), "{}", section(&a));
    let mark = mark_of(&a, HEAD_A);
    let at_b = ChecklistFacts {
        enabled: true,
        specs: Some((0, 3)),
        guardrails: None,
        local_review: None,
        ..ChecklistFacts::default()
    };
    let text = section(&acted(decide(&snapshot(HEAD_B, "pending"), &[mark], at_b)));
    for line in [
        "- [ ] Specs: 0 of 3 pass at `bbbbbbb`",
        "- [ ] Guardrails: no `axl check` at `bbbbbbb`",
        "- [ ] Local review: none recorded at `bbbbbbb`",
        "- [ ] CI: pending at `bbbbbbb`",
    ] {
        assert!(text.contains(line), "{line}\n{text}");
    }
}

#[test]
fn unchanged_render_and_setting_off_send_nothing() {
    let s = snapshot(HEAD_A, "passing");
    let mark = mark_of(&acted(decide(&s, &[], ticked())), HEAD_A);
    assert!(
        matches!(
            decide(&s, std::slice::from_ref(&mark), ticked()),
            Decision::Satisfied { .. }
        ),
        "the same render at the same head is satisfied"
    );
    let off = ChecklistFacts {
        enabled: false,
        ..ticked()
    };
    match decide(&s, &[mark], off) {
        Decision::Skip { reason, .. } => assert!(reason.contains("delivery.pr_checklist")),
        other => panic!("expected a skip, got {other:?}"),
    }
}

#[test]
fn ci_tick_holds_while_pending_at_the_same_head() {
    let green = acted(decide(&snapshot(HEAD_A, "passing"), &[], ticked()));
    let mark = mark_of(&green, HEAD_A);
    assert_eq!(mark.detail["ci_green_head"], json!(HEAD_A));
    assert!(matches!(
        decide(
            &snapshot(HEAD_A, "pending"),
            std::slice::from_ref(&mark),
            ticked()
        ),
        Decision::Satisfied { .. }
    ));
    let failing = acted(decide(&snapshot(HEAD_A, "failing"), &[mark], ticked()));
    assert!(section(&failing).contains("- [ ] CI: failing at `aaaaaaa`"));
}

struct Fixture {
    stub: GithubStub,
    store: Arc<dyn axle::store::Store>,
    handler: PrChecklistHandler,
    key: PrKey,
    _db: common::TempDb,
}

async fn fixture() -> Fixture {
    let (store, db) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    let clock = Arc::new(TestClock::new(datetime!(2026-12-15 10:00 UTC)));
    let client = Arc::new(GithubClient::new(
        stub.url.clone(),
        Arc::new(StaticToken(Some(SecretToken::new("merge-token".into())))),
        store.clone(),
        clock.clone(),
    ));
    Fixture {
        handler: PrChecklistHandler::new(client, store.clone(), clock),
        stub,
        store,
        key: snapshot(HEAD_A, "none").key(),
        _db: db,
    }
}

impl Fixture {
    async fn run(&self, a: &Action) -> HandlerOutcome {
        self.run_at(a, HEAD_A).await
    }

    async fn run_at(&self, a: &Action, head: &str) -> HandlerOutcome {
        self.handler
            .execute(
                a,
                &ActionTarget {
                    key: &self.key,
                    head_sha: head,
                    task_id: None,
                },
            )
            .await
    }

    fn patches(&self) -> Vec<String> {
        self.stub
            .requests()
            .into_iter()
            .filter(|r| r.method == "PATCH")
            .map(|r| {
                serde_json::from_str::<serde_json::Value>(&r.body).unwrap()["body"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect()
    }
}

#[tokio::test]
async fn rewrites_only_the_marked_section() {
    let f = fixture().await;
    let before = "Intro *text*\r\nline two\r\n\r\n";
    let after = "\r\n\r\n## Notes\r\ntrailing  ";
    let body = format!("{before}{START}\r\n- [x] stale\r\n{END}{after}");
    f.stub.get(
        "/repos/acme/web/pulls/4",
        vec![StubResponse::ok(json!({"body": body}))],
    );
    f.stub.on(
        "PATCH",
        "/repos/acme/web/pulls/4",
        vec![StubResponse::ok(json!({}))],
    );
    let a = acted(decide(&snapshot(HEAD_A, "passing"), &[], ticked()));
    assert_eq!(f.run(&a).await, HandlerOutcome::Done);
    let patches = f.patches();
    assert_eq!(patches.len(), 1);
    let lf = |s: &str| s.replace("\r\n", "\n");
    assert_eq!(
        patches[0],
        format!("{}{}{}", lf(before), section(&a), lf(after))
    );
    let marks = f.store.engine_marks(&f.key).await.unwrap();
    let mark = marks.iter().find(|m| m.rule == "pr_checklist").unwrap();
    assert_eq!(mark.detail["digest"], a.kind.detail()["digest"]);

    // The same body again sends no PATCH.
    f.stub.get(
        "/repos/acme/web/pulls/4",
        vec![StubResponse::ok(json!({"body": patches[0]}))],
    );
    assert!(matches!(f.run(&a).await, HandlerOutcome::Skipped { .. }));
    assert_eq!(f.patches().len(), 1);
}

#[tokio::test]
async fn inserts_once_and_never_again() {
    let f = fixture().await;
    f.stub.get(
        "/repos/acme/web/pulls/4",
        vec![StubResponse::ok(json!({"body": "Summary of the change."}))],
    );
    f.stub.on(
        "PATCH",
        "/repos/acme/web/pulls/4",
        vec![StubResponse::ok(json!({}))],
    );
    let first = acted(decide(&snapshot(HEAD_A, "pending"), &[], ticked()));
    assert_eq!(f.run(&first).await, HandlerOutcome::Done);
    assert_eq!(
        f.patches(),
        [format!("Summary of the change.\n\n{}\n", section(&first))]
    );

    // Someone removed the section (the GET still answers the body without it); CI went
    // green, so the rule acts again.
    let marks = f.store.engine_marks(&f.key).await.unwrap();
    let second = acted(decide(&snapshot(HEAD_A, "passing"), &marks, ticked()));
    assert_eq!(second.kind.detail()["inserted"], json!(true));
    assert!(matches!(
        f.run(&second).await,
        HandlerOutcome::Skipped { .. }
    ));
    assert_eq!(f.patches().len(), 1, "no second PATCH");
    let marks = f.store.engine_marks(&f.key).await.unwrap();
    let mark = marks.iter().find(|m| m.rule == "pr_checklist").unwrap();
    assert_eq!(mark.detail["removed"], json!(true));
    assert!(matches!(
        decide(&snapshot(HEAD_A, "failing"), &marks, ticked()),
        Decision::Skip { .. }
    ));
}

#[test]
fn a_return_to_an_earlier_head_renders_again() {
    let at_a = acted(decide(&snapshot(HEAD_A, "passing"), &[], ticked()));
    let mark_a = mark_of(&at_a, HEAD_A);
    let at_b = acted(decide(
        &snapshot(HEAD_B, "passing"),
        std::slice::from_ref(&mark_a),
        ticked(),
    ));
    // B's mark is written later, but A's mark keeps its own (earlier) created_at.
    let mark_b = mark_at(&at_b, HEAD_B, datetime!(2026-12-15 09:00 UTC));
    let back = acted(decide(
        &snapshot(HEAD_A, "passing"),
        &[mark_a, mark_b.clone()],
        ticked(),
    ));
    assert_eq!(section(&back), section(&at_a), "A's checklist again");
    assert_ne!(
        back.idempotency_key, at_a.idempotency_key,
        "a fresh send key"
    );
    let mark_back = mark_of(&back, HEAD_A);
    assert!(matches!(
        decide(&snapshot(HEAD_A, "passing"), &[mark_back, mark_b], ticked()),
        Decision::Satisfied { .. }
    ));
}

#[test]
fn an_incomplete_thread_listing_is_not_all_resolved() {
    let mut s = snapshot(HEAD_A, "passing");
    s.threads.complete = false;
    let text = section(&acted(decide(&s, &[], ticked())));
    assert!(
        text.contains("- [ ] Review threads: not fully read"),
        "{text}"
    );
}

#[tokio::test]
async fn an_oversized_body_is_not_written_and_not_marked() {
    let f = fixture().await;
    f.stub.get(
        "/repos/acme/web/pulls/4",
        vec![StubResponse::ok(json!({"body": "x".repeat(65_536)}))],
    );
    let a = acted(decide(&snapshot(HEAD_A, "passing"), &[], ticked()));
    assert!(matches!(f.run(&a).await, HandlerOutcome::Failed { .. }));
    assert!(f.patches().is_empty());
    let marks = f.store.engine_marks(&f.key).await.unwrap();
    assert!(
        marks.iter().all(|m| m.rule != "pr_checklist"),
        "no mark: it retries"
    );
}

fn with_items(items: &[(&str, &str, bool)]) -> ChecklistFacts {
    ChecklistFacts {
        items: items
            .iter()
            .map(|(id, text, reset)| ExtraItem {
                id: id.to_string(),
                text: text.to_string(),
                reset_on_push: *reset,
                check: None,
            })
            .collect(),
        ..ticked()
    }
}

#[tokio::test]
async fn extra_item_ticks_survive_rerender() {
    let f = fixture().await;
    let qa = with_items(&[("qa", "QA signed off", false)]);
    let line = |x: &str| format!("- [{x}] QA signed off <!-- axl:item:qa -->");
    let body_of = |section: &str| format!("Summary\n\n{section}\n");
    f.stub.on(
        "PATCH",
        "/repos/acme/web/pulls/4",
        vec![StubResponse::ok(json!({}))],
    );

    // Axle's section, with qa unticked; then a human ticks it on GitHub.
    let first = acted(decide(&snapshot(HEAD_A, "pending"), &[], qa.clone()));
    assert!(section(&first).contains(&line(" ")), "{}", section(&first));
    let ticked_body = body_of(&section(&first)).replace(&line(" "), &line("x"));
    f.stub.get(
        "/repos/acme/web/pulls/4",
        vec![StubResponse::ok(json!({"body": body_of(&section(&first))}))],
    );
    assert_eq!(
        f.run(&first).await,
        HandlerOutcome::Skipped {
            reason: "the verification section is already current".into()
        }
    );
    f.stub.get(
        "/repos/acme/web/pulls/4",
        vec![StubResponse::ok(json!({"body": ticked_body}))],
    );

    // CI turns green: the re-render keeps the human's tick.
    let marks = f.store.engine_marks(&f.key).await.unwrap();
    let green = acted(decide(&snapshot(HEAD_A, "passing"), &marks, qa.clone()));
    assert_eq!(f.run(&green).await, HandlerOutcome::Done);
    let patched = f.patches().pop().unwrap();
    assert!(patched.contains(&line("x")), "{patched}");
    assert!(patched.contains("- [x] CI: green"), "{patched}");
    f.stub.get(
        "/repos/acme/web/pulls/4",
        vec![StubResponse::ok(json!({"body": patched}))],
    );
    let marks = f.store.engine_marks(&f.key).await.unwrap();
    assert!(
        matches!(
            decide(&snapshot(HEAD_A, "passing"), &marks, qa.clone()),
            Decision::Satisfied { .. }
        ),
        "the kept tick is part of the render: nothing to rewrite"
    );

    // A push keeps it (no reset_on_push).
    let at_b = acted(decide(&snapshot(HEAD_B, "passing"), &marks, qa.clone()));
    assert!(section(&at_b).contains(&line("x")), "{}", section(&at_b));

    // With reset_on_push, a new head unticks it, in the render and on GitHub.
    let reset = with_items(&[("qa", "QA signed off", true)]);
    let at_b = acted(decide(&snapshot(HEAD_B, "passing"), &marks, reset));
    assert!(section(&at_b).contains(&line(" ")), "{}", section(&at_b));
    assert_eq!(f.run_at(&at_b, HEAD_B).await, HandlerOutcome::Done);
    assert!(f.patches().pop().unwrap().contains(&line(" ")));

    // Removed from the setting: its line is gone.
    let gone = acted(decide(&snapshot(HEAD_A, "passing"), &marks, ticked()));
    assert_eq!(f.run(&gone).await, HandlerOutcome::Done);
    assert!(!f.patches().pop().unwrap().contains("axl:item:qa"));
}

#[tokio::test]
async fn a_reset_item_ticked_after_the_last_render_resets_on_push() {
    let f = fixture().await;
    let reset = with_items(&[("qa", "QA signed off", true)]);
    let line = |x: &str| format!("- [{x}] QA signed off <!-- axl:item:qa -->");
    f.stub.on(
        "PATCH",
        "/repos/acme/web/pulls/4",
        vec![StubResponse::ok(json!({}))],
    );
    // Rendered at A (the body already holds it), then ticked with no render in between.
    let at_a = acted(decide(&snapshot(HEAD_A, "passing"), &[], reset.clone()));
    let body = format!("Summary\n\n{}\n", section(&at_a));
    f.stub.get(
        "/repos/acme/web/pulls/4",
        vec![StubResponse::ok(json!({"body": body}))],
    );
    assert!(matches!(f.run(&at_a).await, HandlerOutcome::Skipped { .. }));
    f.stub.get(
        "/repos/acme/web/pulls/4",
        vec![StubResponse::ok(
            json!({"body": body.replace(&line(" "), &line("x"))}),
        )],
    );
    // A push to B: the tick is reset, not carried over.
    let marks = f.store.engine_marks(&f.key).await.unwrap();
    let at_b = acted(decide(&snapshot(HEAD_B, "passing"), &marks, reset));
    assert_eq!(f.run_at(&at_b, HEAD_B).await, HandlerOutcome::Done);
    let patched = f.patches().pop().unwrap();
    assert!(patched.contains(&line(" ")), "{patched}");
}

/// `qa` ticked only by the `acme.qa` extension, and `notes` a person ticks.
fn with_extension_item() -> ChecklistFacts {
    let mut facts = with_items(&[("qa", "QA passed", false), ("notes", "Notes read", false)]);
    facts.items[0].check = Some("extension:acme.qa".into());
    facts
}

fn item_mark(head: &str, extension: &str, ticked: bool) -> EngineMark {
    EngineMark {
        key: snapshot(head, "none").key(),
        head_sha: head.into(),
        rule: "pr_checklist_item:qa".into(),
        detail: json!({"extension": extension, "ticked": ticked}),
        created_at: datetime!(2026-12-15 10:00 UTC),
    }
}

#[test]
fn an_extension_item_ticks_only_from_its_mark() {
    let qa = |x: &str| format!("- [{x}] QA passed <!-- axl:item:qa -->");
    let render = |marks: &[EngineMark]| {
        section(&acted(decide(
            &snapshot(HEAD_B, "passing"),
            marks,
            with_extension_item(),
        )))
    };
    let wrong_rule = EngineMark {
        rule: "pr_checklist_item:notes".into(),
        ..item_mark(HEAD_B, "acme.qa", true)
    };
    for (why, marks) in [
        ("no mark", vec![]),
        ("another head", vec![item_mark(HEAD_A, "acme.qa", true)]),
        (
            "another extension",
            vec![item_mark(HEAD_B, "acme.ci", true)],
        ),
        ("unticked", vec![item_mark(HEAD_B, "acme.qa", false)]),
        ("another item's mark", vec![wrong_rule]),
    ] {
        let text = render(&marks);
        assert!(text.contains(&qa(" ")), "{why}\n{text}");
    }
    let text = render(&[item_mark(HEAD_B, "acme.qa", true)]);
    assert!(text.contains(&qa("x")), "{text}");
    assert!(
        text.contains("- [ ] Notes read <!-- axl:item:notes -->"),
        "{text}"
    );
}

#[tokio::test]
async fn a_human_tick_on_an_extension_item_is_not_kept() {
    let f = fixture().await;
    let qa = |x: &str| format!("- [{x}] QA passed <!-- axl:item:qa -->");
    let notes = |x: &str| format!("- [{x}] Notes read <!-- axl:item:notes -->");
    let first = acted(decide(
        &snapshot(HEAD_A, "passing"),
        &[],
        with_extension_item(),
    ));
    let ticked = section(&first)
        .replace(&qa(" "), &qa("x"))
        .replace(&notes(" "), &notes("x"));
    f.stub.get(
        "/repos/acme/web/pulls/4",
        vec![StubResponse::ok(
            json!({"body": format!("Summary\n\n{ticked}\n")}),
        )],
    );
    f.stub.on(
        "PATCH",
        "/repos/acme/web/pulls/4",
        vec![StubResponse::ok(json!({}))],
    );
    assert_eq!(f.run(&first).await, HandlerOutcome::Done);
    let patched = f.patches().pop().unwrap();
    assert!(patched.contains(&qa(" ")), "{patched}");
    assert!(patched.contains(&notes("x")), "{patched}");
    let marks = f.store.engine_marks(&f.key).await.unwrap();
    let mark = marks.iter().find(|m| m.rule == "pr_checklist").unwrap();
    assert_eq!(mark.detail["ticks"], json!({"notes": HEAD_A}));
}

store_matrix!(extension_tick_writes_the_item_mark, |store: Arc<
    dyn axle::store::Store,
>| async move {
    let clock = Arc::new(TestClock::new(datetime!(2026-12-15 10:00 UTC)));
    let bus = axle::events::EventBus::new(store.clone(), clock.clone());
    let mut events = bus.subscribe();
    let handler = PrChecklistItemHandler::new(store.clone(), clock, bus);
    let key = snapshot(HEAD_A, "none").key();
    let run = |params: serde_json::Value| {
        let (handler, key) = (&handler, &key);
        async move {
            let action = Action {
                rule: axle::delivery::engine::decide::RuleId("manual"),
                kind: axle::delivery::engine::decide::ActionKind::Custom {
                    kind: "axle.pr_checklist_item".into(),
                    payload: params,
                },
                idempotency_key: "manual:k".into(),
                reason: "test".into(),
            };
            let target = ActionTarget {
                key,
                head_sha: HEAD_A,
                task_id: None,
            };
            handler.execute(&action, &target).await
        }
    };
    // An id no configured item has, one another extension checks, a plain item, and any
    // tick before the PR's project configures items are refused alike.
    assert!(matches!(
        run(json!({"item": "qa", "extension": "acme.qa"})).await,
        HandlerOutcome::Failed { ref class, .. } if class == "invalid_params"
    ));
    common::checklist_pr(
        &store,
        key.number,
        json!([
            {"id": "qa", "text": "QA signed off", "check": "extension:acme.qa"},
            {"id": "notes", "text": "Release notes"},
        ]),
    )
    .await;
    for bad in [
        json!({"item": "Q A", "extension": "acme.qa"}),
        json!({"item": "qa", "extension": "Acme"}),
        json!({"item": "qa"}),
        json!({"item": "qa", "extension": "acme.qa", "ticked": "yes"}),
        json!({"item": "unknown", "extension": "acme.qa"}),
        json!({"item": "qa", "extension": "acme.other"}),
        json!({"item": "notes", "extension": "acme.qa"}),
    ] {
        assert!(
            matches!(run(bad.clone()).await, HandlerOutcome::Failed { ref class, .. } if class == "invalid_params"),
            "{bad}"
        );
    }
    assert!(store.engine_marks(&key).await.unwrap().is_empty());
    assert!(store.engine_work(&key).await.unwrap().is_none());

    assert_eq!(
        run(json!({"item": "qa", "extension": "acme.qa"})).await,
        HandlerOutcome::Done
    );
    let marks = store.engine_marks(&key).await.unwrap();
    assert_eq!(marks.len(), 1);
    assert_eq!(marks[0].rule, "pr_checklist_item:qa");
    assert_eq!(marks[0].head_sha, HEAD_A);
    assert_eq!(
        marks[0].detail,
        json!({"extension": "acme.qa", "ticked": true})
    );
    assert!(
        store.engine_work(&key).await.unwrap().is_some(),
        "the PR is queued"
    );
    // The tick wakes a sleeping engine instead of waiting for the next reconcile.
    let nudge = loop {
        if let axle::events::Event::EngineNudge { repo } =
            events.try_recv().expect("an EngineNudge after the tick")
        {
            break repo;
        }
    };
    assert_eq!(nudge, key.repo_path);

    // An untick replaces the same mark.
    let untick = json!({"item": "qa", "extension": "acme.qa", "ticked": false});
    assert_eq!(run(untick).await, HandlerOutcome::Done);
    let marks = store.engine_marks(&key).await.unwrap();
    assert_eq!(marks.len(), 1);
    assert_eq!(marks[0].detail["ticked"], json!(false));
});
