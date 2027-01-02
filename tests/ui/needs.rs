//! The "Needs you" strip: Axle's own notes to a task's agent stay out of it, a PR that has
//! conflicted with its base for `needs_you.conflict_after_hours` gets a card, and agent-side
//! problems wait `needs_you.escalate_after_hours` before they show.

use super::*;
use axle::clock::Clock;
use axle::domain::{Message, MessageId, MessageKind, PrState, TaskEvent, TaskEventKind};
use axle::settings::SettingScope;
use axle::store::PendingChangeWrite;
use axle::store::{ActionMode, ActionOutcome, DecisionKind, EngineActionWrite, PrKey, PrSnapshot};

/// A claimed, human-created task in `by`'s project with GitHub PR #12 linked.
async fn claimed_with_pr(app: &App, by: &Resolved, title: &str) -> Task {
    claimed_with(app, by, title, 12).await
}

/// A claimed, human-created task in `by`'s project with GitHub PR `n` linked.
pub(super) async fn claimed_with(app: &App, by: &Resolved, title: &str, n: i64) -> Task {
    let task = app
        .state
        .tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: by.agent.project_id.unwrap(),
                title: title.into(),
                body: "b".into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    app.claim(by, task.id).await;
    app.state
        .delivery
        .link_pr(
            Caller::Agent(by),
            task.id,
            &format!("https://github.com/acme/web-app/pull/{n}"),
        )
        .await
        .unwrap();
    task
}

async fn record_dequeue(app: &App, task: &Task, number: i64, head: &str, key: &str) {
    let pr = PrKey {
        forge: "github".into(),
        host: "github.com".into(),
        repo_path: "acme/web-app".into(),
        number,
    };
    app.state
        .store
        .record_engine_action(&EngineActionWrite {
            key: &pr,
            head_sha: head,
            rule: "dequeue_note",
            task_id: Some(task.id.as_uuid()),
            decision: DecisionKind::Action,
            action_kind: Some("note_dequeued"),
            idempotency_key: Some(key),
            reason: "removed from merge queue",
            mode: ActionMode::Shadow,
            outcome: ActionOutcome::Pending,
            error_class: None,
            credential: None,
            detail: &serde_json::json!({}),
            source: None,
            now: app.clock.now(),
        })
        .await
        .unwrap();
}

async fn set_pr_head(app: &App, task: &Task, number: i64, head: &str) {
    app.state
        .store
        .update_pr_snapshot(
            &PrSnapshot {
                repo: "acme/web-app".into(),
                number,
                state: PrState::Open,
                title: task.title.clone(),
                head_ref: "feat/merge-queue".into(),
                head_sha: head.into(),
                base_ref: "main".into(),
                default_branch: Some("main".into()),
                merged_at: None,
                merge_commit_sha: None,
                mergeable: Some("clean".into()),
                opened_at: None,
            },
            app.clock.now(),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn repeated_dequeues_need_distinct_removals_on_the_current_head() {
    let app = app().await;
    let cookie = app.login().await;
    let agent = app.agent(WEB_APP, "mac", "claude-code").await;
    let task = claimed_with_pr(&app, &agent, "Ship it").await;
    set_pr_head(&app, &task, 12, "head-one").await;

    record_dequeue(&app, &task, 12, "head-one", "removal-1").await;
    record_dequeue(&app, &task, 12, "head-one", "removal-1").await;
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert!(
        select_texts(&page, "#needs-you .need-card[data-need=repeated-dequeue]").is_empty(),
        "one idempotent removal is not repeated"
    );

    record_dequeue(&app, &task, 12, "head-one", "removal-2").await;
    let page = app.get("/ui/needs", Some(&cookie)).await;
    let card = "#needs-you .need-card[data-need=repeated-dequeue]";
    assert_eq!(
        select_texts(&page, &format!("{card} .need-preview")),
        ["PR #12 has been removed from its merge queue 2 times in the last 24 hours."]
    );
    assert_eq!(
        href_of(&page, &format!("{card} a.button-like")),
        "https://github.com/acme/web-app/pull/12"
    );
    let hidden_card = card_of(&page, "repeated-dequeue");
    hide(&app, &cookie, &hidden_card, "dismiss").await;
    assert!(
        select_texts(
            &app.get("/ui/needs", Some(&cookie)).await,
            "#needs-you .need-card[data-need=repeated-dequeue]"
        )
        .is_empty()
    );

    record_dequeue(&app, &task, 12, "head-one", "removal-3").await;
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(
        select_texts(
            &page,
            "#needs-you .need-card[data-need=repeated-dequeue] .need-preview"
        ),
        ["PR #12 has been removed from its merge queue 3 times in the last 24 hours."]
    );

    set_pr_head(&app, &task, 12, "head-two").await;
    assert!(
        select_texts(
            &app.get("/ui/needs", Some(&cookie)).await,
            "#needs-you .need-card[data-need=repeated-dequeue]"
        )
        .is_empty(),
        "a newer pushed head resets the repeated-removal card"
    );
}

/// What the GitHub source records when PR #12 starts or stops conflicting with `main`.
async fn conflict(app: &App, task: &Task, conflicting: bool) {
    conflict_at(app, task, conflicting, "abc1234").await;
}

/// `conflict`, at head `sha`.
async fn conflict_at(app: &App, task: &Task, conflicting: bool, sha: &str) {
    conflict_of(app, task, 12, conflicting, sha).await;
}

/// `conflict_at`, for PR `n`.
async fn conflict_of(app: &App, task: &Task, n: i64, conflicting: bool, sha: &str) {
    app.state
        .store
        .append_task_event(&TaskEvent {
            id: uuid::Uuid::now_v7(),
            task_id: task.id,
            at: app.clock.now(),
            actor: Actor::Human,
            kind: TaskEventKind::PrConflict,
            note: None,
            payload: Some(serde_json::json!({
                "conflicting": conflicting,
                "head_sha": sha,
                "number": n,
                "base": "main",
            })),
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn review_cap_and_round_cards_are_hidden_when_requests_are_off() {
    use axle::domain::{PrState, ReviewState};
    use axle::store::{PrSnapshot, ReviewMark, ReviewMarkWrite, ReviewWrite};

    let app = app().await;
    let cookie = app.login().await;
    let agent = app.agent(WEB_APP, "mac", "claude-code").await;
    let project = agent.agent.project_id.unwrap();
    let capped = claimed_with(&app, &agent, "Capped review", 12).await;
    let wanted = claimed_with(&app, &agent, "Requested review", 13).await;
    for (task, number, head, rounds) in [(&capped, 12, "aa1", 5), (&wanted, 13, "bb2", 1)] {
        app.state
            .store
            .update_pr_snapshot(
                &PrSnapshot {
                    repo: "acme/web-app".into(),
                    number,
                    state: PrState::Open,
                    title: task.title.clone(),
                    head_ref: "feat/review".into(),
                    head_sha: head.into(),
                    base_ref: "main".into(),
                    default_branch: Some("main".into()),
                    merged_at: None,
                    merge_commit_sha: None,
                    mergeable: Some("clean".into()),
                    opened_at: None,
                },
                app.clock.now(),
            )
            .await
            .unwrap();
        app.state
            .store
            .record_review(&ReviewWrite {
                task: task.id,
                number,
                review_state: ReviewState::Commented,
                comment_cursor: 0,
                review_cursor: 0,
                rounds: Some(rounds),
                next_counted: None,
                recount: None,
                repo: "acme/web-app".into(),
                codex_commits: Vec::new(),
                codex_clean_commits: vec![],
                findings: Vec::new(),
                settled: Vec::new(),
                note: None,
                now: app.clock.now(),
            })
            .await
            .unwrap();
    }
    assert!(
        app.state
            .store
            .mark_review(&ReviewMarkWrite {
                at: time::OffsetDateTime::now_utc(),
                task: wanted.id,
                repo: "acme/web-app".into(),
                number: 13,
                mark: ReviewMark::Wanted { head: "bb2".into() },
                note: None,
            })
            .await
            .unwrap()
    );
    setting(
        &app,
        SettingScope::Project(project),
        "review.request_as",
        serde_json::json!("none"),
    )
    .await;

    let board = app.get("/ui/needs", Some(&cookie)).await;
    assert!(
        select_texts(&board, "#needs-you .need-card[data-need=review-cap]").is_empty(),
        "{}",
        board.body
    );
    assert!(
        select_texts(&board, "#needs-you .need-card[data-need=review-round]").is_empty(),
        "{}",
        board.body
    );

    setting(
        &app,
        SettingScope::Project(project),
        "review.request_as",
        serde_json::json!("app"),
    )
    .await;
    let board = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(
        select_texts(
            &board,
            "#needs-you .need-card[data-need=review-cap] .card-title"
        ),
        ["Capped review"]
    );
    assert_eq!(
        select_texts(
            &board,
            "#needs-you .need-card[data-need=review-round] .card-title"
        ),
        ["Requested review"]
    );
}

/// A note like the ones the GitHub source writes into a task's thread for its agent.
async fn axle_note(app: &App, task: &Task, subject: &str) {
    let note = Message {
        id: MessageId::new(),
        project_id: Some(task.project_id),
        from: Actor::Human,
        to: Address::Task(task.id),
        subject: Some(subject.into()),
        body: "rebase onto it, then push".into(),
        importance: Importance::High,
        task_id: Some(task.id),
        reply_to: None,
        created_at: app.clock.now(),
        kind: MessageKind::System,
        options: Vec::new(),
    };
    app.state.store.insert_message(&note, None).await.unwrap();
}

async fn conflict_previews(app: &App, cookie: &str) -> Vec<String> {
    let board = app.get("/ui/needs", Some(cookie)).await;
    select_texts(
        &board,
        "#needs-you .need-card[data-need=pr-conflict] .need-preview",
    )
}

#[tokio::test]
async fn axle_notes_to_the_agent_stay_out_but_agent_mail_shows() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let t = claimed_with_pr(&app, &a, "Ship it").await;
    for subject in [
        "PR #12 conflicts with main",
        "CI failing on PR #12",
        "Back to claimed: new review findings on PR #12",
    ] {
        axle_note(&app, &t, subject).await;
    }
    assert_eq!(need_titles(&app, &cookie).await.0, Vec::<String>::new());
    // The notes are still in the thread.
    let page = app.get(&format!("/ui/tasks/{}", t.id), Some(&cookie)).await;
    assert!(page.text().contains("PR #12 conflicts with main"));

    app.state
        .messages
        .send(
            &Actor::Agent(a.agent.id, a.session.id),
            NewMessage {
                to: Address::Task(t.id),
                subject: Some("Which goes first?".into()),
                body: "PR #12 and #13 overlap".into(),
                importance: Importance::High,
                reply_to: None,
            },
        )
        .await
        .unwrap();
    urgent_to_human(&app, &a, "Need a token").await;
    question(&app, &a, "Rebase or wait?", &["Rebase", "Wait"]).await;
    assert_eq!(
        need_titles(&app, &cookie).await.0,
        vec!["Which goes first?", "Need a token", "Rebase or wait?"]
    );
}

#[tokio::test]
async fn a_long_conflict_shows_after_six_hours_until_it_clears() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let t = claimed_with_pr(&app, &a, "Ship it").await;
    conflict(&app, &t, true).await;
    axle_note(&app, &t, "PR #12 conflicts with main").await;
    app.clock
        .advance(time::Duration::hours(5) + time::Duration::minutes(59));
    assert!(conflict_previews(&app, &cookie).await.is_empty());

    app.clock.advance(time::Duration::minutes(1));
    assert_eq!(
        conflict_previews(&app, &cookie).await,
        ["PR #12 has conflicted with main for 6h"]
    );
    let board = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(
        select_texts(
            &board,
            "#needs-you .need-card[data-need=pr-conflict] .need-what"
        ),
        ["PR conflict"]
    );
    assert_eq!(
        select_texts(
            &board,
            "#needs-you .need-card[data-need=pr-conflict] .card-title"
        ),
        ["Ship it"]
    );
    assert_eq!(
        href_of(
            &board,
            "#needs-you .need-card[data-need=pr-conflict] a.button-like"
        ),
        "https://github.com/acme/web-app/pull/12"
    );
    // The card, not the note to the agent (the quiet claimed task is also Stalled).
    assert!(select_texts(&board, "#needs-you .need-card[data-need=reply]").is_empty());

    app.clock.advance(time::Duration::hours(1));
    assert_eq!(
        conflict_previews(&app, &cookie).await,
        ["PR #12 has conflicted with main for 7h"]
    );
    conflict(&app, &t, false).await;
    assert!(conflict_previews(&app, &cookie).await.is_empty());
}

// The episode is read newest first a page at a time: one that outlasts a page of conflict
// events (a push per minute that still conflicts, and another PR's events in between) still
// dates from its first start, and an earlier, cleared episode does not count.
#[tokio::test]
async fn a_conflict_episode_longer_than_a_page_dates_from_its_start() {
    let app = app().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let t = claimed_with_pr(&app, &a, "Ship it").await;
    conflict_at(&app, &t, true, "old0001").await;
    app.clock.advance(time::Duration::hours(10));
    conflict_at(&app, &t, false, "old0002").await;
    app.clock.advance(time::Duration::hours(1));
    conflict_at(&app, &t, true, "new0000").await;
    for i in 0..30 {
        app.clock.advance(time::Duration::minutes(1));
        conflict_at(&app, &t, true, &format!("new{i:04}")).await;
        conflict_of(&app, &t, 13, i % 2 == 0, "other").await;
    }
    app.clock
        .advance(time::Duration::hours(6) - time::Duration::minutes(30));
    // Signed in now: a session does not outlast the 17 hours this test moves the clock.
    let cookie = app.login().await;
    assert_eq!(
        conflict_previews(&app, &cookie).await,
        ["PR #12 has conflicted with main for 6h"]
    );
}

#[tokio::test]
async fn the_conflict_card_follows_the_project_setting() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let project = a.agent.project_id.unwrap();
    let t = claimed_with_pr(&app, &a, "Ship it").await;
    conflict(&app, &t, true).await;
    app.clock.advance(time::Duration::hours(2));
    let set = |scope: SettingScope, hours: i64| {
        let state = app.state.clone();
        async move {
            axle::service::settings::set(
                &*state.store,
                state.clock.now(),
                scope,
                "needs_you.conflict_after_hours",
                &serde_json::json!(hours),
            )
            .await
            .unwrap();
        }
    };
    assert!(conflict_previews(&app, &cookie).await.is_empty());
    set(SettingScope::User, 1).await;
    assert_eq!(
        conflict_previews(&app, &cookie).await,
        ["PR #12 has conflicted with main for 2h"]
    );
    // The project's own value wins; 0 never shows the card.
    set(SettingScope::Project(project), 0).await;
    assert!(conflict_previews(&app, &cookie).await.is_empty());
    app.clock.advance(time::Duration::days(3));
    assert!(conflict_previews(&app, &cookie).await.is_empty());
}

/// What the GitHub source records when it reads that `task`'s PR `n` is at `sha` and changes
/// `files`.
async fn pr_files(app: &App, task: &Task, n: i64, sha: &str, files: &[&str]) {
    app.state
        .store
        .update_pr_snapshot(
            &axle::store::PrSnapshot {
                repo: "acme/web-app".into(),
                number: n,
                state: axle::domain::PrState::Open,
                title: "t".into(),
                head_ref: "feat/x".into(),
                head_sha: sha.into(),
                base_ref: "main".into(),
                default_branch: Some("main".into()),
                merged_at: None,
                merge_commit_sha: None,
                mergeable: None,
                opened_at: None,
            },
            app.clock.now(),
        )
        .await
        .unwrap();
    // That PR of the task's stack, not only its current one.
    let pr = app
        .state
        .store
        .task_prs(&[task.id])
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.number == Some(n))
        .unwrap();
    let files: Vec<String> = files.iter().map(|f| f.to_string()).collect();
    assert!(
        app.state
            .delivery
            .apply_pr_files(task, &pr, sha, &files, false, true)
            .await
            .unwrap()
    );
}

async fn overlap_cards(app: &App, cookie: &str) -> Vec<(String, String)> {
    let board = app.get("/ui/needs", Some(cookie)).await;
    let titles = select_texts(
        &board,
        "#needs-you .need-card[data-need=pr-overlap] .card-title",
    );
    let previews = select_texts(
        &board,
        "#needs-you .need-card[data-need=pr-overlap] .need-preview",
    );
    titles.into_iter().zip(previews).collect()
}

/// Two claimed tasks whose PRs 12 and 13 change the same five files.
async fn overlapping(app: &App) -> (Resolved, Task, Task) {
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let b = app.agent(WEB_APP, "linux", "codex").await;
    let one = claimed_with(app, &a, "Billing", 12).await;
    let two = claimed_with(app, &b, "Invoices", 13).await;
    let shared = ["src/a.rs", "src/b.rs", "src/c.rs", "src/d.rs", "src/e.rs"];
    pr_files(app, &one, 12, "aa1", &shared).await;
    pr_files(
        app,
        &two,
        13,
        "bb1",
        &[&shared[..], &["src/only.rs"]].concat(),
    )
    .await;
    (a, one, two)
}

#[tokio::test]
async fn a_lasting_overlap_shows_and_sends_the_human_nothing() {
    let app = app().await;
    let cookie = app.login().await;
    let (_, one, two) = overlapping(&app).await;
    // No message to the human for a new overlap.
    let attention = app
        .state
        .store
        .human_attention(
            100,
            &axle::store::AttentionThresholds::all(Importance::Normal),
        )
        .await
        .unwrap();
    assert!(attention.is_empty(), "{attention:?}");
    app.clock
        .advance(time::Duration::hours(5) + time::Duration::minutes(59));
    assert!(overlap_cards(&app, &cookie).await.is_empty());

    // A new head that still changes the files keeps the episode's start.
    pr_files(
        &app,
        &one,
        12,
        "aa2",
        &["src/a.rs", "src/b.rs", "src/c.rs", "src/d.rs", "src/e.rs"],
    )
    .await;
    app.clock.advance(time::Duration::minutes(1));
    assert_eq!(
        overlap_cards(&app, &cookie).await,
        [(
            "PR #12 and PR #13 change the same files".to_string(),
            "PR #12 (\"Billing\") and PR #13 (\"Invoices\") have changed the same files for 6h: \
             src/a.rs, src/b.rs, src/c.rs, and 2 more"
                .to_string()
        )]
    );
    let board = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(
        href_of(
            &board,
            "#needs-you .need-card[data-need=pr-overlap] a.button-like"
        ),
        "https://github.com/acme/web-app/pull/12"
    );
    let links: Vec<String> = select_texts(
        &board,
        "#needs-you .need-card[data-need=pr-overlap] a.need-open",
    );
    assert_eq!(links, ["Open the first task", "Open the other task"]);
    assert!(board.body.contains(&format!("/ui/tasks/{}", two.id)));

    // PR 13 stops changing the shared files: gone.
    pr_files(&app, &two, 13, "bb2", &["src/only.rs"]).await;
    assert!(overlap_cards(&app, &cookie).await.is_empty());
    // A new overlap is a new episode: not shown until it has lasted too.
    pr_files(&app, &two, 13, "bb3", &["src/a.rs"]).await;
    assert!(overlap_cards(&app, &cookie).await.is_empty());
    app.clock.advance(time::Duration::hours(6));
    // (The UI session lapsed meanwhile: sign in again.)
    let cookie = app.login().await;
    assert_eq!(overlap_cards(&app, &cookie).await.len(), 1);
}

#[tokio::test]
async fn an_overlap_ends_when_a_pr_closes_and_follows_the_setting() {
    let app = app().await;
    let cookie = app.login().await;
    let (a, _, _) = overlapping(&app).await;
    app.clock.advance(time::Duration::hours(7));
    assert_eq!(overlap_cards(&app, &cookie).await.len(), 1);
    axle::service::settings::set(
        &*app.state.store,
        app.clock.now(),
        SettingScope::Project(a.agent.project_id.unwrap()),
        "needs_you.conflict_after_hours",
        &serde_json::json!(0),
    )
    .await
    .unwrap();
    assert!(overlap_cards(&app, &cookie).await.is_empty());
    axle::service::settings::set(
        &*app.state.store,
        app.clock.now(),
        SettingScope::Project(a.agent.project_id.unwrap()),
        "needs_you.conflict_after_hours",
        &serde_json::json!(6),
    )
    .await
    .unwrap();
    assert_eq!(overlap_cards(&app, &cookie).await.len(), 1);
    // PR 12 closes: its reservations end, and so does the card.
    let closed = axle::store::PrSnapshot {
        repo: "acme/web-app".into(),
        number: 12,
        state: axle::domain::PrState::Closed,
        title: "t".into(),
        head_ref: "feat/x".into(),
        head_sha: "aa1".into(),
        base_ref: "main".into(),
        default_branch: Some("main".into()),
        merged_at: None,
        merge_commit_sha: None,
        mergeable: None,
        opened_at: None,
    };
    app.state
        .store
        .update_pr_snapshot(&closed, app.clock.now())
        .await
        .unwrap();
    assert!(overlap_cards(&app, &cookie).await.is_empty());
}

// Regression (review): a push that still conflicts records another start; the card keeps
// counting from the first one.
#[tokio::test]
async fn a_push_that_still_conflicts_keeps_the_conflict_age() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let t = claimed_with_pr(&app, &a, "Ship it").await;
    conflict(&app, &t, true).await;
    app.clock.advance(time::Duration::hours(4));
    conflict_at(&app, &t, true, "def5678").await;
    app.clock.advance(time::Duration::hours(2));
    assert_eq!(
        conflict_previews(&app, &cookie).await,
        ["PR #12 has conflicted with main for 6h"]
    );
    // After a clear, a new conflict starts a new episode.
    conflict(&app, &t, false).await;
    conflict_at(&app, &t, true, "0a0a0a0").await;
    assert!(conflict_previews(&app, &cookie).await.is_empty());
}

/// What the GitHub source applies when it reads PR `n` of acme/web-app at `sha` as `state`
/// (`open` or `closed`, unmerged).
async fn read_pr(app: &App, n: i64, sha: &str, state: &str) {
    read_pr_word(app, n, sha, state, None).await;
}

/// `read_pr`, with the merge-state word `word` (the engine records the forge's merge state).
async fn read_pr_word(app: &App, n: i64, sha: &str, state: &str, word: Option<&str>) {
    let snapshot = axle::store::PrSnapshot {
        repo: "acme/web-app".into(),
        number: n,
        state: if state == "open" {
            axle::domain::PrState::Open
        } else {
            axle::domain::PrState::Closed
        },
        title: "t".into(),
        head_ref: "feat/x".into(),
        head_sha: sha.into(),
        base_ref: "main".into(),
        default_branch: Some("main".into()),
        merged_at: None,
        merge_commit_sha: None,
        mergeable: word.map(str::to_string),
        opened_at: None,
    };
    app.state.delivery.apply_change(&snapshot).await.unwrap();
}

// Regression (review): closing a PR ends its overlaps, so reopening it starts a new episode
// whose age counts from the reopening.
#[tokio::test]
async fn a_closed_then_reopened_pr_starts_a_new_overlap() {
    let app = app().await;
    let cookie = app.login().await;
    let (_, one, two) = overlapping(&app).await;
    app.clock.advance(time::Duration::hours(7));
    assert_eq!(overlap_cards(&app, &cookie).await.len(), 1);

    read_pr(&app, 13, "bb1", "closed").await;
    assert!(overlap_cards(&app, &cookie).await.is_empty());
    let stops: Vec<bool> = app
        .state
        .store
        .task_events(two.id)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == TaskEventKind::PrOverlap)
        .map(|e| e.payload.unwrap()["overlapping"] == true)
        .collect();
    assert_eq!(stops, [true, false], "the close records the stop");

    app.clock.advance(time::Duration::hours(1));
    read_pr(&app, 13, "bb1", "open").await;
    pr_files(&app, &two, 13, "bb1", &["src/a.rs"]).await;
    // (Sign in again: the UI session would lapse during the waits below.)
    let cookie = app.login().await;
    let board = with_rows(&app, "/ui/board", &cookie).await;
    assert_eq!(board.status, StatusCode::OK);
    assert!(
        overlap_cards(&app, &cookie).await.is_empty(),
        "a new episode"
    );
    app.clock
        .advance(time::Duration::hours(5) + time::Duration::minutes(59));
    assert!(overlap_cards(&app, &cookie).await.is_empty());
    app.clock.advance(time::Duration::minutes(1));
    let cards = overlap_cards(&app, &cookie).await;
    assert_eq!(cards.len(), 1, "{cards:?}");
    assert!(cards[0].1.contains("for 6h"), "{}", cards[0].1);
    let _ = one;
}

// Regression (review): a replacement PR does not inherit the old pair's start. #12 overlaps
// #13 for 6h, then #14 replaces #12 with the same files: no card until #14 and #13 have
// overlapped for 6h.
#[tokio::test]
async fn a_replacement_pr_starts_a_new_overlap() {
    let app = app().await;
    let cookie = app.login().await;
    let (a, one, _) = overlapping(&app).await;
    app.clock.advance(time::Duration::hours(6));
    assert_eq!(overlap_cards(&app, &cookie).await.len(), 1);

    app.state
        .delivery
        .unlink_pr(
            one.id,
            Some("https://github.com/acme/web-app/pull/12"),
            Actor::Agent(a.agent.id, a.session.id),
            None,
        )
        .await
        .unwrap();
    app.state
        .delivery
        .link_pr(
            Caller::Agent(&a),
            one.id,
            "https://github.com/acme/web-app/pull/14",
        )
        .await
        .unwrap();
    pr_files(
        &app,
        &one,
        14,
        "dd1",
        &["src/a.rs", "src/b.rs", "src/c.rs", "src/d.rs", "src/e.rs"],
    )
    .await;
    // (Sign in again: the UI session would lapse during the waits below.)
    let cookie = app.login().await;
    let board = with_rows(&app, "/ui/board", &cookie).await;
    assert_eq!(board.status, StatusCode::OK);
    assert!(overlap_cards(&app, &cookie).await.is_empty(), "a new pair");
    app.clock
        .advance(time::Duration::hours(5) + time::Duration::minutes(59));
    assert!(overlap_cards(&app, &cookie).await.is_empty());
    app.clock.advance(time::Duration::minutes(1));
    let cards = overlap_cards(&app, &cookie).await;
    assert_eq!(cards.len(), 1, "{cards:?}");
    assert_eq!(cards[0].0, "PR #14 and PR #13 change the same files");
    assert!(cards[0].1.contains("for 6h"), "{}", cards[0].1);
}

// Regression (review): with two open PRs in a stack, the other PR's conflict events do not
// break the current PR's run.
#[tokio::test]
async fn a_stacked_prs_conflicts_do_not_reset_the_current_one() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let t = claimed_with_pr(&app, &a, "Ship it").await;
    // PR #13 stacks on #12 and becomes the task's current PR.
    app.state
        .delivery
        .link_pr(
            Caller::Agent(&a),
            t.id,
            "https://github.com/acme/web-app/pull/13",
        )
        .await
        .unwrap();
    // Both conflict, polled alternately with new heads each hour.
    for h in 0..6 {
        conflict_of(&app, &t, 13, true, &format!("d{h}")).await;
        conflict_of(&app, &t, 12, true, &format!("c{h}")).await;
        app.clock.advance(time::Duration::hours(1));
    }
    assert_eq!(
        conflict_previews(&app, &cookie).await,
        ["PR #13 has conflicted with main for 6h"]
    );
    // #12 clearing does not clear #13's card.
    conflict_of(&app, &t, 12, false, "c9").await;
    assert_eq!(conflict_previews(&app, &cookie).await.len(), 1);
}

// Regression (review): each PR of a stack has its own conflict episode in `track_conflict`.
// #13 conflicts, #12 clears, #13 clears: #13's clear is recorded, so its next conflict is a
// new episode rather than joining the first.
#[tokio::test]
async fn each_stacked_pr_tracks_its_own_conflict_episode() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let t = claimed_with_pr(&app, &a, "Ship it").await;
    app.state
        .delivery
        .link_pr(
            Caller::Agent(&a),
            t.id,
            "https://github.com/acme/web-app/pull/13",
        )
        .await
        .unwrap();
    read_pr_word(&app, 12, "c1", "open", Some("dirty")).await;
    read_pr_word(&app, 13, "d1", "open", Some("dirty")).await;
    read_pr_word(&app, 12, "c1", "open", Some("clean")).await;
    app.clock.advance(time::Duration::hours(1));
    read_pr_word(&app, 13, "d1", "open", Some("clean")).await;
    let of = |n: i64| {
        let state = app.state.clone();
        async move {
            state
                .store
                .task_events(t.id)
                .await
                .unwrap()
                .into_iter()
                .filter(|e| e.kind == TaskEventKind::PrConflict)
                .map(|e| e.payload.unwrap())
                .filter(|p| p["number"] == n)
                .map(|p| p["conflicting"] == true)
                .collect::<Vec<bool>>()
        }
    };
    assert_eq!(of(13).await, [true, false], "#13's clear is recorded");
    assert_eq!(of(12).await, [true, false]);

    app.clock.advance(time::Duration::hours(4));
    read_pr_word(&app, 13, "d2", "open", Some("dirty")).await;
    assert_eq!(of(13).await, [true, false, true]);
    app.clock.advance(time::Duration::hours(2));
    // Two hours into the new episode: no card (one spanning both would read 7h).
    assert!(conflict_previews(&app, &cookie).await.is_empty());
    app.clock.advance(time::Duration::hours(4));
    let cookie = app.login().await;
    assert_eq!(
        conflict_previews(&app, &cookie).await,
        ["PR #13 has conflicted with main for 6h"]
    );
}

/// Another task's stack: its PR 12 changes `a.rs` and its PR 13 `b.rs`; this task's PR 20
/// changes both. Each pair of PRs is its own card, named by its own numbers.
#[tokio::test]
async fn each_pr_of_a_stack_is_its_own_overlap_pair() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let b = app.agent(WEB_APP, "linux", "codex").await;
    let stack = claimed_with(&app, &a, "Stack", 12).await;
    app.state
        .delivery
        .link_pr(
            Caller::Agent(&a),
            stack.id,
            "https://github.com/acme/web-app/pull/13",
        )
        .await
        .unwrap();
    pr_files(&app, &stack, 12, "aa1", &["src/a.rs"]).await;
    pr_files(&app, &stack, 13, "bb1", &["src/b.rs"]).await;
    let other = claimed_with(&app, &b, "Other", 20).await;
    pr_files(&app, &other, 20, "cc1", &["src/a.rs", "src/b.rs"]).await;
    app.clock.advance(time::Duration::hours(7));
    let mut cards: Vec<String> = overlap_cards(&app, &cookie)
        .await
        .into_iter()
        .map(|(title, preview)| format!("{title} | {preview}"))
        .collect();
    cards.sort();
    assert_eq!(cards.len(), 2, "{cards:?}");
    let pair = |n: i64| {
        cards
            .iter()
            .find(|c| c.contains(&format!("PR #{n} ")) && c.contains("PR #20"))
            .unwrap_or_else(|| panic!("no pair of #{n} and #20: {cards:?}"))
    };
    assert!(pair(12).contains("src/a.rs") && !pair(12).contains("src/b.rs"));
    assert!(pair(13).contains("src/b.rs") && !pair(13).contains("src/a.rs"));
}

/// Each `pr_overlap` event of `task`, oldest first: `(other task, number, other number,
/// overlapping)`.
async fn overlap_flips(app: &App, task: &Task) -> Vec<(String, i64, i64, bool)> {
    app.state
        .store
        .task_events(task.id)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == TaskEventKind::PrOverlap)
        .map(|e| {
            let p = e.payload.unwrap();
            (
                p["other_task"].as_str().unwrap().to_string(),
                p["number"].as_i64().unwrap(),
                p["other_number"].as_i64().unwrap(),
                p["overlapping"] == true,
            )
        })
        .collect()
}

// Regression: a task that becomes done while its PR stays open ends the overlap, and its
// history records the stop (the poller no longer reads a closed task's PR).
#[tokio::test]
async fn an_overlap_ends_when_a_task_is_done_with_its_pr_open() {
    let app = app().await;
    let cookie = app.login().await;
    let (a, one, two) = overlapping(&app).await;
    app.clock.advance(time::Duration::hours(7));
    assert_eq!(overlap_cards(&app, &cookie).await.len(), 1);
    // The start is on PR 13's side only (its files were read after PR 12's).
    assert!(overlap_flips(&app, &one).await.is_empty());

    let done = app
        .state
        .tasks
        .complete(
            &a,
            one.id,
            Completion {
                summary: "done".into(),
                ..Completion::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(done.status, TaskStatus::Done);
    assert!(overlap_cards(&app, &cookie).await.is_empty());
    let other = two.id.to_string();
    assert_eq!(
        overlap_flips(&app, &one).await,
        [(other, 12, 13, false)],
        "the stop is recorded on the done task"
    );
    // Recorded once: a later change of the done task adds nothing.
    app.state.tasks.ack_done(&[one.id]).await.unwrap();
    assert_eq!(overlap_flips(&app, &one).await.len(), 1);
}

// Regression: likewise when the task is cancelled with its PR open.
#[tokio::test]
async fn an_overlap_ends_when_a_task_is_cancelled_with_its_pr_open() {
    let app = app().await;
    let cookie = app.login().await;
    let (_, one, two) = overlapping(&app).await;
    app.clock.advance(time::Duration::hours(7));
    assert_eq!(overlap_cards(&app, &cookie).await.len(), 1);

    app.state.tasks.cancel(Caller::Human, two.id).await.unwrap();
    assert!(overlap_cards(&app, &cookie).await.is_empty());
    assert_eq!(
        overlap_flips(&app, &two).await,
        [
            (one.id.to_string(), 13, 12, true),
            (one.id.to_string(), 13, 12, false)
        ],
        "the stop follows the start on the cancelled task"
    );
    assert!(overlap_flips(&app, &one).await.is_empty());
}

/// What the GitHub source records for `task`'s PR `n`: head `head` onto `base`, merged at
/// `merged` minutes past the hour when `Some`, else open. The task's stage is not moved (as
/// when Axle has not caught up with the merge yet).
pub(super) async fn pr_read(app: &App, n: i64, head: &str, base: &str, merged: Option<i64>) {
    app.state
        .store
        .update_pr_snapshot(
            &axle::store::PrSnapshot {
                repo: "acme/web-app".into(),
                number: n,
                state: if merged.is_some() {
                    axle::domain::PrState::Merged
                } else {
                    axle::domain::PrState::Open
                },
                title: format!("PR {n}"),
                head_ref: head.into(),
                head_sha: format!("{n}aa"),
                base_ref: base.into(),
                default_branch: Some("main".into()),
                merged_at: merged.map(|m| app.clock.now() + time::Duration::minutes(m)),
                merge_commit_sha: merged.map(|_| format!("m{n}")),
                mergeable: None,
                opened_at: None,
            },
            app.clock.now(),
        )
        .await
        .unwrap();
}

/// The delivery cards on the board: `(kind, title)`.
async fn delivery_cards(app: &App, cookie: &str) -> Vec<(String, String)> {
    let board = app.get("/ui/needs", Some(cookie)).await.html();
    let card = Selector::parse("#needs-you .need-card").unwrap();
    let title = Selector::parse(".card-title").unwrap();
    board
        .select(&card)
        .filter_map(|c| {
            let kind = c.value().attr("data-need")?.to_string();
            ["merged-elsewhere", "pr-closed", "ci-failing"]
                .contains(&kind.as_str())
                .then(|| {
                    let t = c
                        .select(&title)
                        .next()
                        .map(|t| t.text().collect::<String>().trim().to_string())
                        .unwrap_or_default();
                    (kind, t)
                })
        })
        .collect()
}

#[tokio::test]
async fn stacked_and_default_branch_merges_show_no_card() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let project = app
        .state
        .store
        .get_project(a.agent.project_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    app.state
        .delivery
        .set_stages(
            &project,
            vec![
                axle::domain::DeliveryStage::InPr,
                axle::domain::DeliveryStage::Merged,
            ],
        )
        .await
        .unwrap();
    let _parent = claimed_with(&app, &a, "Parent", 20).await;
    let child = claimed_with(&app, &a, "Stacked child", 21).await;
    let main = claimed_with(&app, &a, "Merged to main", 22).await;
    let release = claimed_with(&app, &a, "Release fix", 23).await;
    for t in [&child, &main, &release] {
        app.state
            .tasks
            .complete(
                &a,
                t.id,
                Completion {
                    summary: "done".into(),
                    ..Completion::default()
                },
            )
            .await
            .unwrap();
    }
    pr_read(&app, 20, "feat/p", "main", None).await;
    pr_read(&app, 21, "feat/c", "feat/p", Some(1)).await;
    pr_read(&app, 22, "feat/m", "main", Some(1)).await;
    pr_read(&app, 23, "fix/r", "release/1.4", Some(1)).await;
    // Past the grace period, only the merge into an unrelated branch is a card.
    app.clock.advance(time::Duration::hours(7));
    assert_eq!(
        delivery_cards(&app, &cookie).await,
        [("merged-elsewhere".to_string(), "Release fix".to_string())]
    );
    // The child's task page says what it waits for.
    let page = app
        .get(&format!("/ui/tasks/{}", child.id), Some(&cookie))
        .await;
    let text = page.text();
    assert!(
        text.contains("Merged into #20's branch; follows #20"),
        "{text}"
    );
    // The parent closes unmerged: the child becomes a closed stall.
    app.state
        .store
        .update_pr_snapshot(
            &axle::store::PrSnapshot {
                repo: "acme/web-app".into(),
                number: 20,
                state: axle::domain::PrState::Closed,
                title: "PR 20".into(),
                head_ref: "feat/p".into(),
                head_sha: "20aa".into(),
                base_ref: "main".into(),
                default_branch: Some("main".into()),
                merged_at: None,
                merge_commit_sha: None,
                mergeable: None,
                opened_at: None,
            },
            app.clock.now(),
        )
        .await
        .unwrap();
    // The card's start is the parent's close, so it waits a grace period of its own.
    assert!(
        delivery_cards(&app, &cookie)
            .await
            .iter()
            .all(|(_, t)| t != "Stacked child")
    );
    app.clock.advance(time::Duration::hours(7));
    // A fresh login: the first one's session has lapsed by now.
    let cookie = app.login().await;
    let cards = delivery_cards(&app, &cookie).await;
    assert!(
        cards.contains(&("pr-closed".to_string(), "Stacked child".to_string())),
        "{cards:?}"
    );
    assert!(!cards.iter().any(|(_, t)| t == "Merged to main"));
}

/// A task with one PR merged into main and another merged into a stack whose parent closed
/// unmerged stays at In PR; the card names the stuck PR, not the task's current one.
#[tokio::test]
async fn a_stuck_stacked_pr_beside_a_direct_merge_is_a_card() {
    let app = app().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let project = app
        .state
        .store
        .get_project(a.agent.project_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    app.state
        .delivery
        .set_stages(
            &project,
            vec![
                axle::domain::DeliveryStage::InPr,
                axle::domain::DeliveryStage::Merged,
            ],
        )
        .await
        .unwrap();
    let _parent = claimed_with(&app, &a, "Parent", 20).await;
    // #30 stacks on the parent's branch; #31, linked after it, merges straight into main and
    // so is the task's current PR.
    let two = claimed_with(&app, &a, "Two PRs", 30).await;
    app.state
        .delivery
        .link_pr(
            Caller::Agent(&a),
            two.id,
            "https://github.com/acme/web-app/pull/31",
        )
        .await
        .unwrap();
    app.state
        .tasks
        .complete(
            &a,
            two.id,
            Completion {
                summary: "done".into(),
                ..Completion::default()
            },
        )
        .await
        .unwrap();
    pr_read(&app, 30, "feat/t1", "feat/p", Some(1)).await;
    pr_read(&app, 31, "feat/t2", "main", Some(2)).await;
    app.state
        .store
        .update_pr_snapshot(
            &axle::store::PrSnapshot {
                repo: "acme/web-app".into(),
                number: 20,
                state: axle::domain::PrState::Closed,
                title: "PR 20".into(),
                head_ref: "feat/p".into(),
                head_sha: "20aa".into(),
                base_ref: "main".into(),
                default_branch: Some("main".into()),
                merged_at: None,
                merge_commit_sha: None,
                mergeable: None,
                opened_at: None,
            },
            app.clock.now(),
        )
        .await
        .unwrap();
    app.clock.advance(time::Duration::hours(7));
    let cookie = app.login().await;
    assert_eq!(
        delivery_cards(&app, &cookie).await,
        [("pr-closed".to_string(), "Two PRs".to_string())]
    );
    let board = app.get("/ui/needs", Some(&cookie)).await;
    let text = board.text();
    assert!(text.contains("PR #30"), "{text}");
    assert!(
        text.contains("Merged into #20's branch; #20 was closed unmerged"),
        "{text}"
    );
    // The task page names the stuck PR too.
    let page = app
        .get(&format!("/ui/tasks/{}", two.id), Some(&cookie))
        .await;
    let text = page.text();
    assert!(
        text.contains("PR #30 merged into #20's branch, but #20 was closed unmerged"),
        "{text}"
    );
    // Dismissed, it stays hidden while the stuck PR is unchanged; a new head brings it back.
    let card = hide_fields(&app, &cookie, "pr-closed").await;
    hide(&app, &cookie, &card, "dismiss").await;
    pr_read(&app, 31, "feat/t2", "main", Some(2)).await;
    assert!(delivery_cards(&app, &cookie).await.is_empty());
    app.state
        .store
        .update_pr_snapshot(
            &axle::store::PrSnapshot {
                repo: "acme/web-app".into(),
                number: 30,
                state: axle::domain::PrState::Merged,
                title: "PR 30".into(),
                head_ref: "feat/t1".into(),
                head_sha: "30bb".into(),
                base_ref: "feat/p".into(),
                default_branch: Some("main".into()),
                merged_at: Some(app.clock.now()),
                merge_commit_sha: Some("m30".into()),
                mergeable: None,
                opened_at: None,
            },
            app.clock.now(),
        )
        .await
        .unwrap();
    assert_eq!(
        delivery_cards(&app, &cookie).await,
        [("pr-closed".to_string(), "Two PRs".to_string())]
    );
}

/// Sets `key` to `value` for `scope`.
async fn setting(app: &App, scope: SettingScope, key: &str, value: serde_json::Value) {
    axle::service::settings::set(&*app.state.store, app.clock.now(), scope, key, &value)
        .await
        .unwrap();
}

/// The top bar's "N need you" count on the board, `0` when it is not shown.
async fn top_count(app: &App, cookie: &str) -> usize {
    let board = app.get("/ui/board", Some(cookie)).await;
    select_texts(&board, "#needs-you .needs-head .count")
        .first()
        .and_then(|c| c.trim().parse().ok())
        .unwrap_or(0)
}

/// A delivering task whose PR #12 the GitHub source read with CI failing.
async fn failing_ci(app: &App, a: &Resolved, title: &str) -> Task {
    failing_ci_on(app, a, title, 12).await
}

/// `failing_ci`, for PR `n`.
async fn failing_ci_on(app: &App, a: &Resolved, title: &str, n: i64) -> Task {
    let project = app
        .state
        .store
        .get_project(a.agent.project_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    app.state
        .delivery
        .set_stages(
            &project,
            vec![
                axle::domain::DeliveryStage::InPr,
                axle::domain::DeliveryStage::Merged,
            ],
        )
        .await
        .unwrap();
    let t = claimed_with(app, a, title, n).await;
    app.state
        .tasks
        .complete(
            a,
            t.id,
            Completion {
                summary: "done".into(),
                ..Completion::default()
            },
        )
        .await
        .unwrap();
    pr_read(app, n, &format!("feat/x{n}"), "main", None).await;
    app.state
        .store
        .set_ci(&axle::store::CiWrite {
            task: t.id,
            repo: "acme/web-app".into(),
            number: n,
            head_sha: format!("{n}aa"),
            state: axle::domain::CiState::Failing,
            failing: vec!["lint".into()],
            note: None,
            now: app.clock.now(),
        })
        .await
        .unwrap()
        .unwrap();
    t
}

#[tokio::test]
async fn ci_failing_waits_the_grace_period_and_counts_from_its_start() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    failing_ci(&app, &a, "Red build").await;
    // Inside the grace period: no card and not counted, while the poller keeps reading.
    app.clock.advance(time::Duration::hours(5));
    pr_read(&app, 12, "feat/x12", "main", None).await;
    assert!(delivery_cards(&app, &cookie).await.is_empty());
    assert_eq!(top_count(&app, &cookie).await, 0);
    // Past it: shown, waiting since CI went red (not since the last poll).
    app.clock.advance(time::Duration::hours(2));
    pr_read(&app, 12, "feat/x12", "main", None).await;
    assert_eq!(
        delivery_cards(&app, &cookie).await,
        [("ci-failing".to_string(), "Red build".to_string())]
    );
    assert_eq!(top_count(&app, &cookie).await, 1);
    let board = with_rows(&app, "/ui/board", &cookie).await;
    assert_eq!(
        select_texts(&board, "#needs-you [data-need=ci-failing] .need-wait time"),
        ["7h"]
    );
}

#[tokio::test]
async fn a_zero_grace_period_shows_problems_at_once() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    setting(
        &app,
        SettingScope::Project(a.agent.project_id.unwrap()),
        "needs_you.escalate_after_hours",
        serde_json::json!(0),
    )
    .await;
    failing_ci(&app, &a, "Red build").await;
    assert_eq!(
        delivery_cards(&app, &cookie).await,
        [("ci-failing".to_string(), "Red build".to_string())]
    );
    assert_eq!(top_count(&app, &cookie).await, 1);
}

#[tokio::test]
async fn a_review_the_human_asked_for_shows_at_once() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    // The human created this one: a Decision.
    let mine = claimed_with_pr(&app, &a, "Human's review").await;
    app.state.tasks.to_review(&a, mine.id, None).await.unwrap();
    // An agent created this one: a Problem, its agent's to finish first.
    let theirs = app.task(&a, "Agent's review", None).await;
    app.claim(&a, theirs.id).await;
    app.state
        .tasks
        .to_review(&a, theirs.id, None)
        .await
        .unwrap();
    let reviews = || async {
        let board = with_rows(&app, "/ui/board", &cookie).await;
        select_texts(&board, "#needs-you [data-need=review] .card-title")
    };
    assert_eq!(reviews().await, ["Human's review"]);
    app.clock.advance(time::Duration::hours(6));
    assert_eq!(reviews().await, ["Human's review", "Agent's review"]);
}

#[tokio::test]
async fn a_task_waiting_on_a_plan_folds_into_the_plan_card() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let plan = submitted_plan(&app, &a, "Monitors").await;
    let waiting = app.task(&a, "Migration", None).await;
    app.claim(&a, waiting.id).await;
    app.state
        .tasks
        .block_with(
            &a,
            waiting.id,
            axle::service::tasks::BlockInput {
                ask: None,
                options: None,
                reason: Some("needs the monitors".into()),
                waiting_on: Some(axle::domain::WaitingOn::Task(plan.id)),
                unblock: None,
                until: None,
            },
        )
        .await
        .unwrap();
    let board = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(select_texts(&board, "#needs-you .card-title"), ["Monitors"]);
    assert_eq!(
        select_texts(&board, "#needs-you [data-need=plan] .need-unblocks"),
        ["Also unblocks: Migration"]
    );
    assert_eq!(top_count(&app, &cookie).await, 1);
}

#[tokio::test]
async fn a_task_waiting_on_a_human_review_folds_into_the_review_card() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    // The human created this task, so its review is a Decision shown at once.
    let review = claimed_with_pr(&app, &a, "Human's review").await;
    app.state
        .tasks
        .to_review(&a, review.id, None)
        .await
        .unwrap();
    let waiting = app.task(&a, "Follow-up", None).await;
    app.claim(&a, waiting.id).await;
    app.state
        .tasks
        .block_with(
            &a,
            waiting.id,
            axle::service::tasks::BlockInput {
                ask: None,
                options: None,
                reason: Some("needs the review".into()),
                waiting_on: Some(axle::domain::WaitingOn::Task(review.id)),
                unblock: None,
                until: None,
            },
        )
        .await
        .unwrap();
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, "#needs-you [data-need=review] .need-unblocks"),
        ["Also unblocks: Follow-up"]
    );
    // The compact row on the board says so too.
    let board = with_rows(&app, "/ui/board", &cookie).await;
    assert_eq!(
        select_texts(
            &board,
            "#needs-you .need-row[data-need=review] .need-unblocks"
        ),
        ["Also unblocks: Follow-up"]
    );
}

#[tokio::test]
async fn a_parent_moved_to_review_by_its_last_subtask_keeps_its_review_start() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    // An agent's parent task: its last subtask finishing moves it to review
    // (`children_complete`, no `review` event).
    let parent = app.task(&a, "Agent's parent", None).await;
    app.claim(&a, parent.id).await;
    let child = app.task(&a, "Only child", Some(parent.id)).await;
    app.complete(&a, child.id).await;
    let p = app.state.store.get_task(parent.id).await.unwrap().unwrap();
    assert_eq!(p.status, axle::domain::TaskStatus::Review);
    let reviews = || async {
        let board = with_rows(&app, "/ui/board", &cookie).await;
        select_texts(&board, "#needs-you [data-need=review] .card-title")
    };
    assert!(reviews().await.is_empty(), "inside the grace period");
    app.clock.advance(time::Duration::hours(6));
    assert_eq!(reviews().await, ["Agent's parent"]);
    // A priority change moves `updated_at`, not the review's start: the card stays.
    app.state
        .tasks
        .set_priority(Caller::Human, parent.id, axle::domain::Priority::High)
        .await
        .unwrap();
    assert_eq!(reviews().await, ["Agent's parent"]);
}

// ---------------------------------------------------------------- the strip and the page

/// The `name` attribute of every element matching `css`.
fn attrs(page: &Page, css: &str, name: &str) -> Vec<String> {
    let sel = Selector::parse(css).unwrap();
    page.html()
        .select(&sel)
        .filter_map(|e| e.value().attr(name).map(str::to_string))
        .collect()
}

/// Text with runs of whitespace folded to one space.
fn folded(texts: Vec<String>) -> Vec<String> {
    texts
        .iter()
        .map(|t| t.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect()
}

/// A plan, a work request, two CI failures (shown at once) and a task blocked on the human.
/// Returns the plan's task and the blocked task.
async fn five_needs(app: &App) -> (Task, Task) {
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    setting(
        app,
        SettingScope::Project(a.agent.project_id.unwrap()),
        "needs_you.escalate_after_hours",
        serde_json::json!(0),
    )
    .await;
    let plan = submitted_plan(app, &a, "Gated work").await;
    app.state
        .tasks
        .request(
            &infra,
            axle::service::tasks::NewRequest {
                project_id: a.agent.project_id.unwrap(),
                title: "Add the bucket".into(),
                body: "Need a bucket for uploads".into(),
                eligibility: Default::default(),
                importance: Importance::Normal,
                parent_id: None,
                priority: Default::default(),
            },
        )
        .await
        .unwrap();
    failing_ci_on(app, &a, "Red build", 12).await;
    failing_ci_on(app, &a, "Redder build", 13).await;
    let blocked = app.task(&a, "Rotate the key", None).await;
    app.claim(&a, blocked.id).await;
    block(
        app,
        &a,
        blocked.id,
        "which key?",
        WaitingOn::Human,
        "say which key to rotate",
    )
    .await;
    (plan, blocked)
}

#[tokio::test]
async fn the_strip_is_one_line_that_counts_each_kind() {
    let app = app().await;
    let cookie = app.login().await;
    five_needs(&app).await;
    for path in ["/ui/board"] {
        let page = with_rows(&app, path, &cookie).await;
        // One summary line: the total, then each kind counted in words, in card order.
        assert_eq!(
            select_texts(&page, "#needs-you details[data-needs-strip] > summary h2"),
            ["Needs you"],
            "{path}"
        );
        assert_eq!(
            select_texts(&page, "#needs-you summary .count"),
            ["5"],
            "{path}"
        );
        let kinds = select_texts(&page, "#needs-you summary .needs-kind");
        assert_eq!(
            kinds,
            [
                "1 work request",
                "1 plan",
                "1 blocked on you",
                "2 CI failing"
            ],
            "{path}"
        );
        // The rows follow the same order, one per card.
        let rows = attrs(&page, "#needs-you .need-row", "data-need");
        assert_eq!(
            rows,
            ["request", "plan", "blocked", "ci-failing", "ci-failing"],
            "{path}"
        );
        // Closed until opened (the browser remembers it), and no full cards: no plan text,
        // no preview, no reply box outside a row's Reply disclosure.
        assert_eq!(
            attrs(&page, "details[data-needs-strip][open]", "open").len(),
            0
        );
        assert!(select_texts(&page, "#needs-you .need-card").is_empty());
        assert!(select_texts(&page, "#needs-you .need-plan").is_empty());
        assert!(select_texts(&page, "#needs-you .need-preview").is_empty());
        let boxes = Selector::parse("#needs-you textarea").unwrap();
        let in_rows = Selector::parse("#needs-you .need-row details textarea").unwrap();
        assert_eq!(
            page.html().select(&boxes).count(),
            page.html().select(&in_rows).count(),
            "{path}"
        );
        // It still refreshes itself live (its summary is pushed) and keeps drafts.
        assert_eq!(
            attrs(&page, "#needs-you[data-keep-drafts]", "sse-swap"),
            ["needs-strip"]
        );
        assert_eq!(
            href_of(&page, "#needs-you .need-rows-foot a"),
            "/ui/needs",
            "{path}"
        );
    }
    // The re-fetch is the same strip, closed: its count, no rows, no cards.
    let fragment = app.get("/ui/needs-you", Some(&cookie)).await;
    assert_eq!(select_texts(&fragment, ".needs-head .count"), ["5"]);
    assert!(select_texts(&fragment, ".need-row[data-need]").is_empty());
    assert!(select_texts(&fragment, ".need-card").is_empty());
}

#[tokio::test]
async fn compact_rows_carry_the_primary_action() {
    let app = app().await;
    let cookie = app.login().await;
    let (plan, blocked) = five_needs(&app).await;
    let board = with_rows(&app, "/ui/board", &cookie).await;
    let row = |need: &str, rest: &str| format!("#needs-you .need-row[data-need={need}] {rest}");

    // Each row names its kind, links its title and says how long it has waited.
    assert_eq!(
        folded(select_texts(&board, &row("plan", ".need-what"))),
        ["Approve plan"]
    );
    assert_eq!(
        attrs(&board, &row("plan", ".card-title a"), "href"),
        [format!("/ui/tasks/{}#plan", plan.id)]
    );
    assert_eq!(
        select_texts(&board, &row("plan", ".project")),
        ["acme › web-app"]
    );
    assert_eq!(select_texts(&board, ".need-row .need-wait").len(), 5);

    // Approve on plans and requests, with CSRF and a way back to the board.
    assert_eq!(
        select_texts(
            &board,
            &row("plan", "form:not([action=\"/ui/needs/hide\"]) button")
        ),
        ["Approve plan"]
    );
    assert_eq!(
        attrs(
            &board,
            &row("plan", "form:not([action=\"/ui/needs/hide\"])"),
            "action"
        ),
        [format!("/ui/tasks/{}/plan/approve", plan.id)]
    );
    assert_eq!(
        select_texts(
            &board,
            &row("request", "form:not([action=\"/ui/needs/hide\"]) button")
        ),
        ["Approve request"]
    );
    for need in ["plan", "request"] {
        assert_eq!(
            attrs(
                &board,
                &row(
                    need,
                    "form:not([action=\"/ui/needs/hide\"]) input[name=back]"
                ),
                "value"
            ),
            ["/ui/board"]
        );
        assert_eq!(
            attrs(
                &board,
                &row(
                    need,
                    "form:not([action=\"/ui/needs/hide\"]) input[name=csrf]"
                ),
                "value"
            )
            .len(),
            1
        );
    }
    // Reply on a blocked row: a disclosure whose form posts into the task's thread.
    assert_eq!(
        select_texts(&board, &row("blocked", "details.need-changes > summary")),
        ["Reply"]
    );
    assert_eq!(
        attrs(
            &board,
            &row("blocked", "details.need-changes form"),
            "action"
        ),
        [format!("/ui/tasks/{}/post", blocked.id)]
    );
    assert_eq!(
        attrs(&board, &row("blocked", "details textarea"), "name"),
        ["body"]
    );
    // Open the PR on CI failing.
    assert_eq!(
        select_texts(&board, &row("ci-failing", "a.button-like")),
        ["Open the PR", "Open the PR"]
    );
    assert_eq!(
        attrs(&board, &row("ci-failing", "a.button-like"), "href"),
        [
            "https://github.com/acme/web-app/pull/12",
            "https://github.com/acme/web-app/pull/13"
        ]
    );

    // A reply from the row goes back to the strip.
    let csrf = csrf_of(&board);
    let sent = app
        .post_form(
            &format!("/ui/tasks/{}/post", blocked.id),
            Some(&cookie),
            &form(
                &csrf,
                &[
                    ("body", "The old one"),
                    ("importance", "high"),
                    ("back", "/ui/board"),
                ],
            ),
        )
        .await;
    assert_eq!(sent.location.as_deref(), Some("/ui/board#needs-you"));
}

#[tokio::test]
async fn the_needs_page_shows_full_cards_by_kind_and_returns_to_itself() {
    let app = app().await;
    let cookie = app.login().await;
    let (plan, blocked) = five_needs(&app).await;
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(select_texts(&page, "h1.page-title"), ["Needs you"]);
    // Grouped by kind, each group headed by the kind and its count.
    assert_eq!(
        select_texts(&page, "#needs-you .need-group .needs-head h2"),
        [
            "Work request",
            "Approve plan",
            "Blocked on you",
            "CI failing"
        ]
    );
    assert_eq!(
        select_texts(&page, "#needs-you .need-group .needs-head .count"),
        ["1", "1", "1", "2"]
    );
    assert_eq!(
        attrs(
            &page,
            "#needs-you .need-group[data-need-group=ci-failing] .need-card",
            "data-need"
        ),
        ["ci-failing", "ci-failing"]
    );
    // Today's full cards: plan text, reply boxes and every action.
    assert_eq!(select_texts(&page, "#needs-you .need-card").len(), 5);
    assert_eq!(select_texts(&page, "#needs-you .need-plan").len(), 1);
    assert_eq!(select_texts(&page, "#needs-you .need-reply").len(), 1);
    let buttons = select_texts(&page, "#needs-you .need-card button");
    for b in [
        "Approve plan",
        "Request changes",
        "Approve request",
        "Decline request",
    ] {
        assert!(
            buttons.iter().any(|x| x == b)
                || select_texts(&page, "#needs-you summary")
                    .iter()
                    .any(|x| x == b),
            "{b}: {buttons:?}"
        );
    }
    // Every form returns here, and the region re-fetches itself as the page.
    let backs = attrs(&page, "#needs-you input[name=back]", "value");
    assert!(!backs.is_empty());
    assert!(backs.iter().all(|b| b == "/ui/needs"), "{backs:?}");
    assert_eq!(
        attrs(&page, "#needs-you[data-keep-drafts]", "hx-get"),
        ["/ui/needs-you?back=/ui/needs"]
    );
    let fragment = app.get("/ui/needs-you?back=/ui/needs", Some(&cookie)).await;
    assert_eq!(select_texts(&fragment, ".need-group").len(), 4);
    assert_eq!(select_texts(&fragment, ".need-card").len(), 5);

    // Actions posted from the page come back to it.
    let csrf = csrf_of(&page);
    let plan_id = input_value(&page, ".need-card[data-need=plan] input[name=plan]");
    let approved = app
        .post_form(
            &format!("/ui/tasks/{}/plan/approve", plan.id),
            Some(&cookie),
            &form(&csrf, &[("back", "/ui/needs"), ("plan", &plan_id)]),
        )
        .await;
    assert_eq!(approved.status, StatusCode::SEE_OTHER, "{}", approved.body);
    assert_eq!(approved.location.as_deref(), Some("/ui/needs"));
    let sent = app
        .post_form(
            &format!("/ui/tasks/{}/post", blocked.id),
            Some(&cookie),
            &form(
                &csrf,
                &[
                    ("body", "The old one"),
                    ("importance", "high"),
                    ("back", "/ui/needs"),
                ],
            ),
        )
        .await;
    assert_eq!(sent.location.as_deref(), Some("/ui/needs"));
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert!(select_texts(&page, "#needs-you .need-card[data-need=plan]").is_empty());
}

#[tokio::test]
async fn source_install_pending_change_appears_and_can_be_approved_from_needs_you() {
    let app = app().await;
    let cookie = app.login().await;
    let id = uuid::Uuid::now_v7();
    app.state
        .store
        .create_pending_change(&PendingChangeWrite {
            id,
            kind: "source_install".into(),
            subject: "acme/skills @ 0123456789abcdef0123456789abcdef01234567".into(),
            from_value: None,
            to_value: Some(serde_json::json!({
                "warning": "Review executable plugin parts before approving.",
                "skills": [{"name": "review", "body": "Read the code."}],
                "external": [{
                    "repo": "acme/hooks",
                    "path": "plugin",
                    "reference": "v1",
                    "resolved_sha": "0123456789abcdef0123456789abcdef01234567"
                }],
                "dropped": []
            })),
            snapshot_id: None,
            created_at: app.clock.now(),
        })
        .await
        .unwrap();
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("Approve plugin install"));
    assert!(page.body.contains("acme/skills"));
    assert!(page.body.contains("acme/hooks"));
    assert!(
        page.body
            .contains("0123456789abcdef0123456789abcdef01234567")
    );
    assert!(page.body.contains("executable plugin parts"));
    let csrf = csrf_for(&app, &cookie).await;
    let response = app
        .post_form(
            &format!("/ui/sources/pending/{id}/approve"),
            Some(&cookie),
            &form(&csrf, &[("back", "/ui/needs")]),
        )
        .await;
    assert_eq!(response.location.as_deref(), Some("/ui/needs"));
    assert_eq!(
        app.state.store.open_pending_changes().await.unwrap().len(),
        0
    );
}

#[tokio::test]
async fn source_update_cards_review_and_revert_from_needs_you() {
    let app = app().await;
    let cookie = app.login().await;
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    let source = app
        .state
        .store
        .put_source(&axle::store::AgentSourceWrite {
            id: uuid::Uuid::now_v7(),
            repo: "acme/skills".into(),
            path: String::new(),
            reference: "main".into(),
            revision: b.clone(),
            policy: "auto".into(),
            mode: "serve".into(),
            applies_to: serde_json::json!("all"),
            audience: serde_json::json!([]),
            live_commit: None,
            seen_commit: Some(b.clone()),
            origin: None,
            now: app.clock.now(),
        })
        .await
        .unwrap();
    let id = uuid::Uuid::now_v7();
    app.state
        .store
        .create_pending_change(&PendingChangeWrite {
            id,
            kind: "source_update".into(),
            subject: "acme/skills".into(),
            from_value: None,
            to_value: Some(serde_json::json!({
                "kind": "auto", "source_id": source.id, "repo": "acme/skills",
                "from": a, "to": b,
                "files": [{"path": "skills/a/SKILL.md", "status": "modified", "diff": "-old\n+new"}],
                "reasons": []
            })),
            snapshot_id: None,
            created_at: app.clock.now(),
        })
        .await
        .unwrap();
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(
        select_texts(
            &page,
            ".need-card[data-need=source-auto-updated] .card-title"
        ),
        ["acme/skills changed without review: aaaaaaa to bbbbbbb"]
    );
    assert!(page.body.contains("modified skills/a/SKILL.md"));
    assert!(page.body.contains("Revert"));
    let csrf = csrf_for(&app, &cookie).await;
    let response = app
        .post_form(
            &format!("/ui/sources/updates/{id}/reject"),
            Some(&cookie),
            &form(&csrf, &[("back", "/ui/needs")]),
        )
        .await;
    assert_eq!(response.location.as_deref(), Some("/ui/needs"));
    let sources = app.state.store.list_sources().await.unwrap();
    assert_eq!(
        sources[0].revision,
        "a".repeat(40),
        "reverted to the reviewed commit"
    );
    assert!(
        app.state
            .store
            .open_pending_changes()
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn source_install_card_lists_plugin_contents_with_changes_first() {
    let app = app().await;
    let cookie = app.login().await;
    let entry = |kind: &str, name: &str, detail: &str, path: &str| {
        serde_json::json!({"kind": kind, "name": name, "detail": detail, "path": path,
            "repo": "acme/hooks", "commit": "2222222222222222222222222222222222222222"})
    };
    app.state
        .store
        .create_pending_change(&PendingChangeWrite {
            id: uuid::Uuid::now_v7(),
            kind: "source_install".into(),
            subject: "acme/hooks @ 2222222222222222222222222222222222222222".into(),
            from_value: None,
            to_value: Some(serde_json::json!({
                "skills": [],
                "inventory": [
                    entry("hook", "PreToolUse", "matcher Bash: ./bin/guard", "hooks/hooks.json"),
                    entry("mcp_server", "db", "npx db-mcp", ".mcp.json"),
                ],
                "changes": {
                    "from": "1111111111111111111111111111111111111111",
                    "added": [entry("mcp_server", "db", "npx db-mcp", ".mcp.json")],
                    "removed": [],
                },
            })),
            snapshot_id: None,
            created_at: app.clock.now(),
        })
        .await
        .unwrap();
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    let card = ".need-card[data-need=source-install] .plugin-contents";
    assert_eq!(
        select_texts(&page, &format!("{card} h4")),
        [
            "Changes since 1111111111111111111111111111111111111111",
            "What this plugin runs"
        ]
    );
    assert_eq!(
        select_texts(&page, &format!("{card} .plugin-change")),
        ["Added"]
    );
    assert!(page.body.contains("matcher Bash: ./bin/guard"));
    assert!(page.body.contains(
        "https://github.com/acme/hooks/blob/2222222222222222222222222222222222222222/hooks/hooks.json"
    ));
    assert!(page.body.contains("MCP server"));
}

#[tokio::test]
async fn a_superseded_official_install_card_leaves_needs_you() {
    let app = app().await;
    let cookie = app.login().await;
    let repo = "ReyemTech/axle-plugins";
    let (old, new) = (
        "1111111111111111111111111111111111111111",
        "2222222222222222222222222222222222222222",
    );
    let card = |commit: &str, at| PendingChangeWrite {
        id: uuid::Uuid::now_v7(),
        kind: "source_install".into(),
        subject: format!("{repo} @ {commit}"),
        from_value: None,
        to_value: Some(serde_json::json!({
            "repo": repo, "commit": commit, "trust": "official", "skills": [], "inventory": [],
        })),
        snapshot_id: None,
        created_at: at,
    };
    let store = &app.state.store;
    let source = store
        .put_source(&axle::store::AgentSourceWrite {
            id: uuid::Uuid::now_v7(),
            repo: repo.into(),
            path: String::new(),
            reference: "main".into(),
            revision: new.into(),
            policy: "review".into(),
            mode: "serve".into(),
            applies_to: serde_json::json!("all"),
            audience: serde_json::json!([]),
            live_commit: None,
            seen_commit: Some(new.into()),
            origin: Some("official".into()),
            now: app.clock.now(),
        })
        .await
        .unwrap();
    store
        .create_pending_change(&card(old, app.clock.now()))
        .await
        .unwrap();
    store
        .replace_pending_change(
            &card(new, app.clock.now() + time::Duration::minutes(1)),
            &axle::store::PendingChangeReplace {
                prefix: format!("{repo} @ "),
                source_id: source.id,
                expect_rev: new.into(),
            },
        )
        .await
        .unwrap()
        .expect("the source serves the new commit");
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(
        select_texts(&page, ".need-card[data-need=source-install]").len(),
        1
    );
    assert!(page.body.contains(new));
    assert!(!page.body.contains(old), "the superseded card is gone");
}

#[tokio::test]
async fn source_install_cards_can_be_dismissed_and_restored() {
    let app = app().await;
    let cookie = app.login().await;
    let id = uuid::Uuid::now_v7();
    app.state
        .store
        .create_pending_change(&PendingChangeWrite {
            id,
            kind: "source_install".into(),
            subject: "acme/skills @ 0123456789abcdef0123456789abcdef01234567".into(),
            from_value: None,
            to_value: Some(serde_json::json!({"skills": []})),
            snapshot_id: None,
            created_at: app.clock.now(),
        })
        .await
        .unwrap();

    let card = hide_fields(&app, &cookie, "source-install").await;
    assert_eq!(card.0, format!("source_install:{id}"));
    let dismissed = hide(&app, &cookie, &card, "dismiss").await;
    assert_eq!(
        dismissed.status,
        StatusCode::SEE_OTHER,
        "{}",
        dismissed.body
    );
    assert!(
        select_texts(
            &app.get("/ui/needs", Some(&cookie)).await,
            ".need-card[data-need=source-install] .card-title"
        )
        .is_empty()
    );

    let restored = unhide(&app, &cookie, &card.0).await;
    assert_eq!(restored.status, StatusCode::SEE_OTHER, "{}", restored.body);
    assert_eq!(
        select_texts(
            &app.get("/ui/needs", Some(&cookie)).await,
            ".need-card[data-need=source-install] .card-title"
        ),
        ["acme/skills @ 0123456789abcdef0123456789abcdef01234567"]
    );
}

#[tokio::test]
async fn the_nav_and_the_top_bar_lead_to_the_needs_page() {
    let app = app().await;
    let cookie = app.login().await;
    five_needs(&app).await;
    let board = with_rows(&app, "/ui/board", &cookie).await;
    assert_eq!(
        folded(select_texts(&board, ".tabs a[href='/ui/needs']")),
        ["Needs you 5"]
    );
    assert_eq!(
        select_texts(&board, ".tabs a[href='/ui/needs'] .tab-count"),
        ["5"]
    );
    assert!(attrs(&board, ".tabs a[href='/ui/needs']", "aria-current").is_empty());
    assert_eq!(
        select_texts(&board, "#pulse a.pulse-item[href='/ui/needs'] .num"),
        ["5"]
    );
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(
        attrs(&page, ".tabs a[href='/ui/needs']", "aria-current"),
        ["page"]
    );
    let pulse = app.get("/ui/pulse", Some(&cookie)).await;
    let need = pulse.tips("a.pulse-item[href='/ui/needs']");
    assert!(need[0].starts_with("Plans to approve"), "{need:?}");
    // The tab's count follows the top bar's live refresh: the pulse fragment swaps it in out
    // of band (the page renders it in place, not out of band).
    assert!(attrs(&board, "#tab-need-count", "hx-swap-oob").is_empty());
    assert_eq!(attrs(&pulse, "#tab-need-count", "hx-swap-oob"), ["true"]);
    assert_eq!(select_texts(&pulse, "#tab-need-count"), ["5"]);
    let csrf = csrf_of(&board);
    let plan_id = input_value(&board, ".need-row[data-need=plan] input[name=plan]");
    let plan_task = attrs(&board, ".need-row[data-need=plan] form", "action")[0].clone();
    app.post_form(
        &plan_task,
        Some(&cookie),
        &form(&csrf, &[("back", "/ui/board"), ("plan", &plan_id)]),
    )
    .await;
    let pulse = app.get("/ui/pulse", Some(&cookie)).await;
    assert_eq!(select_texts(&pulse, "#tab-need-count"), ["4"]);
}

#[tokio::test]
async fn keyboard_selection_skips_the_closed_strips_rows() {
    let app = app().await;
    let cookie = app.login().await;
    five_needs(&app).await;
    let board = with_rows(&app, "/ui/board", &cookie).await;
    // Every selectable row sits in the strip's details, outside its summary, so a closed
    // strip hides it.
    let rows = select_texts(&board, "#needs-you [data-nav]").len();
    assert_eq!(rows, 5);
    assert_eq!(
        select_texts(
            &board,
            "#needs-you details[data-needs-strip] > ul [data-nav]"
        )
        .len(),
        rows
    );
    assert!(select_texts(&board, "#needs-you summary [data-nav]").is_empty());
    // And j/k only walk items on screen: not inside a closed details.
    let js = app.get("/ui/static/app.js", Some(&cookie)).await;
    let nav = &js.body[js.body.find("function navItems()").unwrap()..];
    let nav = &nav[..nav.find("\n  }").unwrap()];
    assert!(nav.contains("inClosedDetails(el)"), "{nav}");
    assert!(js.body.contains("closest(\"details:not([open])\")"));
}

#[tokio::test]
async fn a_pushed_strip_reopens_once_htmx_has_processed_it() {
    // A push or re-fetch replaces the strip with a closed one; app.js re-opens it. Its rows
    // load on its `toggle once` trigger, which htmx attaches while processing the new
    // strip, so re-opening it on htmx:afterSwap (before that) left an open strip with no
    // rows. It is re-opened on htmx:load, and the region settles at once (`settle:0ms`), so
    // the new strip is processed and re-opened in the swap itself, never painted closed.
    let app = app().await;
    let cookie = app.login().await;
    five_needs(&app).await;
    let board = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(
        attrs(&board, "section#needs-you[sse-swap=needs-strip]", "hx-swap"),
        ["outerHTML settle:0ms"]
    );
    assert_eq!(
        attrs(
            &board,
            "details[data-needs-strip] > ul.need-rows",
            "hx-trigger"
        ),
        ["toggle once from:closest details"]
    );
    let lazy = include_str!("../../templates/_needs_lazy.html");
    assert!(
        lazy.contains("sse-swap=\"needs-strip\" hx-swap=\"outerHTML settle:0ms\""),
        "{lazy}"
    );
    let js = include_str!("../../static/app.js");
    let load = js
        .find("document.addEventListener(\"htmx:load\", function")
        .expect("htmx:load handler");
    let load = &js[load..load + js[load..].find("});").unwrap()];
    assert!(
        load.contains("if (holdsStrip(e.target)) restoreStrip();"),
        "{load}"
    );
    let swap = js.find("function afterSwap()").expect("afterSwap");
    let swap = &js[swap..swap + js[swap..].find("\n  }").unwrap()];
    assert!(!swap.contains("restoreStrip"), "{swap}");
}

#[tokio::test]
async fn nothing_waiting_hides_the_strip_and_says_so_on_the_page() {
    let app = app().await;
    let cookie = app.login().await;
    for path in ["/ui/board"] {
        let page = with_rows(&app, path, &cookie).await;
        assert_eq!(select_texts(&page, "#needs-you[hidden]").len(), 1, "{path}");
        assert!(
            select_texts(&page, "#needs-you details").is_empty(),
            "{path}"
        );
        assert_eq!(
            folded(select_texts(&page, ".tabs a[href='/ui/needs']")),
            ["Needs you"],
            "{path}"
        );
    }
    let board = with_rows(&app, "/ui/board", &cookie).await;
    assert_eq!(select_texts(&board, "#tab-need-count[hidden]"), [""]);
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(select_texts(&page, "#needs-you[hidden]").len(), 0);
    let empty = select_texts(&page, "#needs-you .needs-empty");
    assert_eq!(empty.len(), 1);
    assert!(
        empty[0].starts_with("Nothing needs you right now."),
        "{empty:?}"
    );
}

// ---------------------------------------------------------------- snooze and dismiss

/// The Snooze/Dismiss form fields of the first full card of kind `need` on `/ui/needs`.
async fn hide_fields(app: &App, cookie: &str, need: &str) -> (String, String) {
    let page = app.get("/ui/needs", Some(cookie)).await;
    let base = format!(".need-card[data-need=\"{need}\"] .need-snooze-menu");
    (
        input_value(&page, &format!("{base} input[name=key]")),
        input_value(&page, &format!("{base} input[name=fingerprint]")),
    )
}

/// Posts a hide (`for`: a snooze preset or `dismiss`) of `(key, fingerprint)`.
async fn hide(app: &App, cookie: &str, card: &(String, String), hide_for: &str) -> Page {
    let csrf = csrf_for(app, cookie).await;
    app.post_form(
        "/ui/needs/hide",
        Some(cookie),
        &form(
            &csrf,
            &[
                ("key", &card.0),
                ("fingerprint", &card.1),
                ("for", hide_for),
                ("back", "/ui/needs"),
            ],
        ),
    )
    .await
}

async fn unhide(app: &App, cookie: &str, key: &str) -> Page {
    let csrf = csrf_for(app, cookie).await;
    app.post_form(
        "/ui/needs/unhide",
        Some(cookie),
        &form(&csrf, &[("key", key), ("back", "/ui/board")]),
    )
    .await
}

/// The kinds of the needs-you history events on `task`, oldest first.
async fn hide_events(app: &App, task: &Task) -> Vec<TaskEventKind> {
    app.state
        .store
        .task_events(task.id)
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.kind)
        .filter(|k| k.is_needs_you())
        .collect()
}

#[tokio::test]
async fn every_row_and_card_offers_snooze_and_dismiss() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    submitted_plan(&app, &a, "Split the bucket").await;
    let board = with_rows(&app, "/ui/board", &cookie).await;
    assert_eq!(
        select_texts(
            &board,
            "#needs-you .need-row[data-need=plan] .need-snooze button"
        ),
        ["1 hour", "4 hours", "Tomorrow 09:00", "1 week"]
    );
    assert_eq!(
        select_texts(&board, "#needs-you .need-row[data-need=plan] .need-dismiss"),
        ["Dismiss"]
    );
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, ".need-card[data-need=plan] .need-snooze summary"),
        ["Snooze"]
    );
    assert_eq!(
        select_texts(&page, ".need-card[data-need=plan] .need-dismiss"),
        ["Dismiss"]
    );
}

#[tokio::test]
async fn a_snoozed_card_hides_until_the_snooze_ends() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let plan = submitted_plan(&app, &a, "Split the bucket").await;
    urgent_to_human(&app, &a, "Prod is down").await;
    assert_eq!(top_count(&app, &cookie).await, 2);
    let card = hide_fields(&app, &cookie, "plan").await;
    assert_eq!(card.0, format!("plan:{}", plan.id));

    // Without the CSRF token nothing happens.
    let refused = app
        .post_form(
            "/ui/needs/hide",
            Some(&cookie),
            &format!("key={}&fingerprint={}&for=1h", card.0, card.1),
        )
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    // An unknown preset is refused.
    let bad = hide(&app, &cookie, &card, "forever").await;
    assert_eq!(bad.status, StatusCode::UNPROCESSABLE_ENTITY);

    let done = hide(&app, &cookie, &card, "1h").await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    assert_eq!(done.location.as_deref(), Some("/ui/needs"));
    // Not counted, not in the strip; the strip says one is snoozed and links to the list.
    assert_eq!(top_count(&app, &cookie).await, 1);
    let board = with_rows(&app, "/ui/board", &cookie).await;
    assert_eq!(
        select_texts(&board, "#needs-you .card-title"),
        ["Prod is down"]
    );
    assert_eq!(
        select_texts(&board, "#needs-you .needs-snoozed"),
        ["(1 snoozed)"]
    );
    assert_eq!(
        href_of(&board, "#needs-you .needs-snoozed"),
        "/ui/needs#snoozed"
    );
    assert_eq!(select_texts(&board, "#pulse .pulse-item")[2], "1 need you");
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, "#snoozed [data-hidden=snoozed] .card-title"),
        ["Split the bucket"]
    );
    assert_eq!(
        select_texts(&page, "#snoozed [data-hidden=snoozed] .need-until"),
        [format!("until {} 10:00", app.clock.now().date())]
    );
    assert_eq!(
        hide_events(&app, &plan).await,
        [TaskEventKind::NeedsYouHidden]
    );

    // Back once the snooze ends; the spent row is pruned.
    app.clock.advance(time::Duration::minutes(61));
    assert_eq!(top_count(&app, &cookie).await, 2);
    assert!(app.state.store.needs_you_hides().await.unwrap().is_empty());
}

#[tokio::test]
async fn tomorrow_is_nine_in_the_servers_zone() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    submitted_plan(&app, &a, "Split the bucket").await;
    app.clock
        .set_local_offset(time::UtcOffset::from_hms(2, 0, 0).unwrap());
    let card = hide_fields(&app, &cookie, "plan").await;
    hide(&app, &cookie, &card, "tomorrow").await;
    let until = app.state.store.needs_you_hides().await.unwrap()[0].until;
    // The test clock reads 09:00 UTC (11:00 local): tomorrow 09:00 local is 07:00 UTC.
    let now = app.clock.now();
    assert_eq!(
        until,
        Some(
            now.date()
                .next_day()
                .unwrap()
                .with_hms(7, 0, 0)
                .unwrap()
                .assume_utc()
        )
    );
}

#[tokio::test]
async fn a_dismissed_card_comes_back_when_its_situation_changes() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    setting(
        &app,
        SettingScope::Project(a.agent.project_id.unwrap()),
        "needs_you.escalate_after_hours",
        serde_json::json!(0),
    )
    .await;
    let t = failing_ci(&app, &a, "Red build").await;
    let card = hide_fields(&app, &cookie, "ci-failing").await;
    assert_eq!(card.0, format!("ci-failing:{}", t.id));
    let done = hide(&app, &cookie, &card, "dismiss").await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    assert_eq!(top_count(&app, &cookie).await, 0);
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, "#snoozed [data-hidden=dismissed] .card-title"),
        ["Red build"]
    );
    app.clock.advance(time::Duration::weeks(2));
    let cookie = app.login().await;
    // Time alone never brings a dismissed card back (with its holder at work: a quiet holder
    // is a new situation, the card then carries its Release).
    app.state
        .store
        .touch_tool_call(a.session.id, app.clock.now())
        .await
        .unwrap();
    assert!(delivery_cards(&app, &cookie).await.is_empty());
    // A new push that still fails does.
    app.state
        .store
        .update_pr_snapshot(
            &axle::store::PrSnapshot {
                repo: "acme/web-app".into(),
                number: 12,
                state: axle::domain::PrState::Open,
                title: "PR 12".into(),
                head_ref: "feat/x12".into(),
                head_sha: "12bb".into(),
                base_ref: "main".into(),
                default_branch: Some("main".into()),
                merged_at: None,
                merge_commit_sha: None,
                mergeable: None,
                opened_at: None,
            },
            app.clock.now(),
        )
        .await
        .unwrap();
    app.state
        .store
        .set_ci(&axle::store::CiWrite {
            task: t.id,
            repo: "acme/web-app".into(),
            number: 12,
            head_sha: "12bb".into(),
            state: axle::domain::CiState::Failing,
            failing: vec!["lint".into()],
            note: None,
            now: app.clock.now(),
        })
        .await
        .unwrap();
    assert_eq!(
        delivery_cards(&app, &cookie).await,
        [("ci-failing".to_string(), "Red build".to_string())]
    );
    assert_eq!(top_count(&app, &cookie).await, 1);
    // A hide posted for a fingerprint the card no longer has is refused.
    let stale = hide(&app, &cookie, &card, "dismiss").await;
    assert_eq!(stale.status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn a_new_plan_brings_a_dismissed_plan_back() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let t = submitted_plan(&app, &a, "Split the bucket").await;
    let card = hide_fields(&app, &cookie, "plan").await;
    hide(&app, &cookie, &card, "dismiss").await;
    assert_eq!(top_count(&app, &cookie).await, 0);
    app.state
        .tasks
        .propose_plan(&a, t.id, "1. a better plan".into(), None)
        .await
        .unwrap();
    assert_eq!(top_count(&app, &cookie).await, 1);
}

#[tokio::test]
async fn a_reply_card_snoozes_but_is_archived_not_dismissed() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let m = urgent_to_human(&app, &a, "Prod is down").await;
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert!(select_texts(&page, ".need-card[data-need=reply] .need-dismiss").is_empty());
    assert_eq!(
        select_texts(&page, ".need-card[data-need=reply] .need-snooze summary"),
        ["Snooze"]
    );
    assert_eq!(
        select_texts(
            &page,
            ".need-card[data-need=reply] form[action$=\"/dismiss\"] button"
        ),
        ["Archive"]
    );
    let board = with_rows(&app, "/ui/board", &cookie).await;
    assert!(select_texts(&board, ".need-row[data-need=reply] .need-dismiss").is_empty());
    let card = hide_fields(&app, &cookie, "reply").await;
    assert_eq!(card.0, format!("reply:{}", m.id));
    let refused = hide(&app, &cookie, &card, "dismiss").await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    let done = hide(&app, &cookie, &card, "4h").await;
    assert_eq!(done.status, StatusCode::SEE_OTHER);
    assert_eq!(top_count(&app, &cookie).await, 0);
}

#[tokio::test]
async fn unsnooze_and_restore_bring_cards_back_now() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let plan = submitted_plan(&app, &a, "Split the bucket").await;
    let card = hide_fields(&app, &cookie, "plan").await;
    hide(&app, &cookie, &card, "1w").await;
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, "#snoozed [data-hidden=snoozed] button"),
        ["Unsnooze"]
    );
    let back = unhide(&app, &cookie, &card.0).await;
    assert_eq!(back.status, StatusCode::SEE_OTHER);
    assert_eq!(back.location.as_deref(), Some("/ui/board#needs-you"));
    assert_eq!(top_count(&app, &cookie).await, 1);

    let card = hide_fields(&app, &cookie, "plan").await;
    hide(&app, &cookie, &card, "dismiss").await;
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, "#snoozed [data-hidden=dismissed] button"),
        ["Restore"]
    );
    unhide(&app, &cookie, &card.0).await;
    assert_eq!(top_count(&app, &cookie).await, 1);
    // Nothing left to undo: not an error, and no history.
    let again = unhide(&app, &cookie, &card.0).await;
    assert_eq!(again.status, StatusCode::SEE_OTHER);
    assert_eq!(
        hide_events(&app, &plan).await,
        [
            TaskEventKind::NeedsYouHidden,
            TaskEventKind::NeedsYouRestored,
            TaskEventKind::NeedsYouHidden,
            TaskEventKind::NeedsYouRestored,
        ]
    );
    let notes: Vec<String> = app
        .state
        .store
        .task_events(plan.id)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.kind.is_needs_you())
        .filter_map(|e| e.note)
        .collect();
    assert!(notes[0].starts_with("Snoozed in Needs you (Approve plan) until "));
    assert_eq!(notes[1], "Unsnoozed in Needs you (Approve plan)");
    assert_eq!(
        notes[2],
        "Dismissed from Needs you (Approve plan) until its situation changes"
    );
    assert_eq!(notes[3], "Restored in Needs you (Approve plan)");
}

#[tokio::test]
async fn the_strip_links_to_hidden_cards_when_all_are_hidden() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    submitted_plan(&app, &a, "Split the bucket").await;
    let card = hide_fields(&app, &cookie, "plan").await;
    hide(&app, &cookie, &card, "1h").await;
    for page in ["/ui/board"] {
        let board = app.get(page, Some(&cookie)).await;
        assert!(
            select_texts(&board, "#needs-you[hidden]").is_empty(),
            "{page}: the region shows"
        );
        assert_eq!(
            select_texts(&board, "#needs-you .needs-snoozed"),
            ["(1 snoozed)"],
            "{page}"
        );
        assert_eq!(
            href_of(&board, "#needs-you .needs-snoozed"),
            "/ui/needs#snoozed"
        );
        // Nothing is counted as waiting.
        assert!(
            select_texts(&board, "#needs-you .count").is_empty(),
            "{page}"
        );
        assert!(
            select_texts(&board, "#needs-you .need-row").is_empty(),
            "{page}"
        );
    }
    assert_eq!(top_count(&app, &cookie).await, 0);
}

#[tokio::test]
async fn a_read_never_prunes_a_hide_set_while_it_built_the_cards() {
    let (app, pausing) = app_pausing().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let plan = submitted_plan(&app, &a, "Split the bucket").await;
    let key = format!("plan:{}", plan.id);
    // Hold the read while it builds the cards (its first task listing), then hide the card
    // for a situation newer than that snapshot.
    let mut paused = pausing.pause_at("list_tasks");
    let read = {
        let app_router = app.router.clone();
        let cookie = cookie.clone();
        tokio::spawn(async move {
            app_router
                .oneshot(
                    Request::get("/ui/needs-you?back=/ui/needs")
                        .header(header::COOKIE, cookie)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
                .status()
        })
    };
    paused.reached().await;
    let newer = axle::store::NeedsYouHide {
        card_key: key.clone(),
        fingerprint: "a-newer-situation".into(),
        until: None,
        created_at: app.clock.now(),
    };
    app.state
        .store
        .set_needs_you_hide(&newer, None)
        .await
        .unwrap();
    paused.resume();
    assert_eq!(read.await.unwrap(), StatusCode::OK);
    assert_eq!(
        app.state.store.needs_you_hides().await.unwrap(),
        vec![newer]
    );
}

/// A blocked task waiting on the human, titled `title`, in `by`'s project.
async fn blocked_on_human(app: &App, by: &Resolved, title: &str) {
    let t = app.task(by, title, None).await;
    app.claim(by, t.id).await;
    block(
        app,
        by,
        t.id,
        "which key?",
        WaitingOn::Human,
        "say which key",
    )
    .await;
}

/// `cookie` with the remembered project scope set to `by`'s project.
async fn remembering(app: &App, cookie: &str, by: &Resolved) -> String {
    let csrf = csrf_for(app, cookie).await;
    let (_, cookies) = super::nav::post_cookies(
        app,
        "/ui/scope",
        cookie,
        &form(
            &csrf,
            &[("project", &by.agent.project_id.unwrap().to_string())],
        ),
        "http://localhost/ui/needs",
    )
    .await;
    format!("{cookie}; {}", super::nav::scope_pair(&cookies))
}

/// The `hx-get` of the full page's live region.
fn refetch_of(page: &Page) -> String {
    page.html()
        .select(&Selector::parse("#needs-you").unwrap())
        .next()
        .unwrap()
        .value()
        .attr("hx-get")
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn acting_on_a_card_keeps_the_pages_project_override() {
    // The URL scopes the page to web-app while the remembered scope is platform-infra:
    // approving a plan returns to web-app's cards, not the remembered project's.
    let app = app().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let b = app.agent(WEB_APP, "mac", "claude-code").await;
    blocked_on_human(&app, &a, "Infra needs a key").await;
    blocked_on_human(&app, &b, "Web needs a key").await;
    let plan = submitted_plan(&app, &b, "Web gated work").await;
    let cookie = remembering(&app, &app.login().await, &a).await;

    let path = "/ui/needs?project=github.com%2Facme%2Fweb-app";
    let page = app.get(path, Some(&cookie)).await;
    assert!(page.body.contains("Web needs a key"));
    assert!(!page.body.contains("Infra needs a key"));
    let back = input_value(&page, ".need-card input[name=back]");
    assert_eq!(back, path);
    let res = app
        .post_form(
            &format!("/ui/tasks/{}/plan/approve", plan.id),
            Some(&cookie),
            &form(
                &csrf_of(&page),
                &[
                    ("back", &back),
                    ("plan", &input_value(&page, ".need-card input[name=plan]")),
                ],
            ),
        )
        .await;
    assert_eq!(res.location.as_deref(), Some(path));
    let after = app.get(path, Some(&cookie)).await;
    assert!(after.body.contains("Web needs a key"));
    assert!(!after.body.contains("Infra needs a key"));
    assert!(!after.body.contains("Web gated work"));

    // The live re-fetch keeps the override, and its forms the same `back`.
    let href = refetch_of(&after);
    let refetch = app.get(&href, Some(&cookie)).await;
    assert!(refetch.body.contains("Web needs a key"), "{href}");
    assert!(!refetch.body.contains("Infra needs a key"), "{href}");
    assert_eq!(input_value(&refetch, ".need-card input[name=back]"), path);
}

#[tokio::test]
async fn acting_on_a_card_keeps_an_explicit_all_projects() {
    let app = app().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let b = app.agent(WEB_APP, "mac", "claude-code").await;
    blocked_on_human(&app, &a, "Infra needs a key").await;
    blocked_on_human(&app, &b, "Web needs a key").await;
    let plan = submitted_plan(&app, &a, "Infra gated work").await;
    let cookie = remembering(&app, &app.login().await, &a).await;

    let page = app.get("/ui/needs?project=", Some(&cookie)).await;
    assert!(page.body.contains("Web needs a key") && page.body.contains("Infra needs a key"));
    let back = input_value(&page, ".need-card input[name=back]");
    assert_eq!(back, "/ui/needs?project=");
    let res = app
        .post_form(
            &format!("/ui/tasks/{}/plan/approve", plan.id),
            Some(&cookie),
            &form(
                &csrf_of(&page),
                &[
                    ("back", &back),
                    ("plan", &input_value(&page, ".need-card input[name=plan]")),
                ],
            ),
        )
        .await;
    assert_eq!(res.location.as_deref(), Some("/ui/needs?project="));
    let after = app.get("/ui/needs?project=", Some(&cookie)).await;
    assert!(after.body.contains("Web needs a key") && after.body.contains("Infra needs a key"));

    // The live re-fetch stays on All projects, and its forms say so.
    let href = refetch_of(&after);
    assert!(href.ends_with("&project="), "{href}");
    let refetch = app.get(&href, Some(&cookie)).await;
    assert!(refetch.body.contains("Web needs a key") && refetch.body.contains("Infra needs a key"));
    assert_eq!(
        input_value(&refetch, ".need-card input[name=back]"),
        "/ui/needs?project="
    );

    // The board's strip, on a board scoped by its URL, returns to that board.
    let rows = app
        .send(
            Request::get("/ui/needs-you/rows")
                .header(header::COOKIE, &cookie)
                .header("HX-Request", "true")
                .header("HX-Current-URL", "http://localhost/ui/board?project=")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(input_value(&rows, "input[name=back]"), "/ui/board?project=");
}

#[tokio::test]
async fn a_card_actions_return_stays_on_the_needs_pages() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    // Unhiding nothing only returns, so each `back` can be tried in turn.
    let returns = |back: &'static str| {
        let (app, cookie, csrf) = (&app, &cookie, &csrf);
        async move {
            app.post_form(
                "/ui/needs/unhide",
                Some(cookie),
                &form(csrf, &[("back", back), ("key", "nothing")]),
            )
            .await
            .location
            .unwrap()
        }
    };
    for (back, to) in [
        ("/ui/needs", "/ui/needs"),
        ("/ui/needs?project=", "/ui/needs?project="),
        (
            "/ui/needs?project=github.com/acme/web-app",
            "/ui/needs?project=github.com%2Facme%2Fweb-app",
        ),
        ("/ui/board?project=web", "/ui/board?project=web#needs-you"),
        ("/ui/", "/ui/#needs-you"),
        ("/ui/?project=web", "/ui/?project=web#needs-you"),
    ] {
        assert_eq!(returns(back).await, to, "{back}");
    }
    for foreign in [
        "https://evil.example/ui/needs",
        "//evil.example/ui/needs",
        "/ui/needs/../../evil",
        "/ui/needs?next=//evil.example",
        "/ui/needs?project=web&next=//evil.example",
        "/ui/needs?project=web%0d%0aSet-Cookie:x",
        "/ui/needs?project=%2F%2Fevil.example%3F",
        "/ui/tasks?project=web",
    ] {
        assert_eq!(returns(foreign).await, "/ui/board#needs-you", "{foreign}");
    }
}

/// What a check of the GitHub App found: `events` missing on the App.
fn app_report(events: &[&str]) -> axle::service::github_app_sync::AppSyncReport {
    use axle::delivery::github::app_sync::AppDiff;
    axle::service::github_app_sync::AppSyncReport {
        app_id: "4242".into(),
        slug: "axle-acme".into(),
        permissions_url:
            "https://github.com/organizations/acme/settings/apps/axle-acme/permissions".into(),
        diff: AppDiff {
            events: events.iter().map(|e| e.to_string()).collect(),
            ..AppDiff::default()
        },
        pushed: Vec::new(),
        webhook_url: None,
        installations: Vec::new(),
    }
}

#[tokio::test]
async fn github_app_drift_is_one_card_until_in_sync() {
    let app = app().await;
    let cookie = app.login().await;
    let _a = app.agent(WEB_APP, "mac", "claude-code").await;
    let now = app.clock.now();
    app.state
        .app_drift
        .record(&app_report(&["merge_group"]), now);
    let card = "GitHub App axle-acme is missing 1 setting".to_string();
    assert_eq!(need_titles(&app, &cookie).await.0, vec![card.clone()]);
    // The daily check finds the same drift: still one card, the same one.
    app.clock.advance(time::Duration::days(1));
    app.state
        .app_drift
        .record(&app_report(&["merge_group"]), app.clock.now());
    let cookie = app.login().await;
    assert_eq!(need_titles(&app, &cookie).await.0, vec![card]);
    assert_eq!(app.state.app_drift.drift().unwrap().since, now);
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, ".need-card .app-checklist li"),
        ["Subscribe to events › Merge group"]
    );
    let text = page.text();
    assert!(text.contains("axl github app sync"), "{text}");
    assert!(text.contains("Check again"), "{text}");
    // In sync: the card goes away.
    app.state
        .app_drift
        .record(&app_report(&[]), app.clock.now());
    assert_eq!(need_titles(&app, &cookie).await.0, Vec::<String>::new());
}

/// Binds installation `id` of the organization `login` on github.com in `app`'s scope.
async fn bind_installation(app: &App, id: &str, login: &str) {
    use axle::store::{AccountBinding, AccountStatus, ForgeAccountWrite, RepoSelection};
    app.state
        .store
        .upsert_forge_account(&ForgeAccountWrite {
            forge: "github",
            host: "github.com",
            external_id: id,
            account_login: login,
            account_kind: "organization",
            app_id: "4242",
            selection: RepoSelection::All,
            repositories: &[],
            permissions: &serde_json::json!({}),
            events: &[],
            status: AccountStatus::Active,
            binding: AccountBinding::Auto,
            now: app.clock.now(),
        })
        .await
        .unwrap();
}

/// `app_report` with App permissions missing and installations `ids` (on `acme-<id>`)
/// lacking Merge queues and the `merge_group` event.
fn split_report(ids: &[i64]) -> axle::service::github_app_sync::AppSyncReport {
    use axle::delivery::github::app_sync::MissingPermission;
    let mut r = app_report(&["issues"]);
    r.diff.permissions = vec![
        MissingPermission {
            name: "pull_requests".into(),
            wanted: "write".into(),
            current: Some("read".into()),
        },
        MissingPermission {
            name: "organization_projects".into(),
            wanted: "read".into(),
            current: None,
        },
    ];
    r.installations = ids
        .iter()
        .map(|id| axle::service::github_app_sync::InstallationDrift {
            id: *id,
            account: format!("acme-{id}"),
            account_kind: "organization".into(),
            url: format!("https://github.com/organizations/acme-{id}/settings/installations/{id}"),
            permissions: vec![MissingPermission {
                name: "merge_queues".into(),
                wanted: "read".into(),
                current: None,
            }],
            events: vec!["merge_group".into()],
        })
        .collect();
    r
}

/// The server admin sees the App settings card as a checklist in GitHub's words, and each
/// installation bound here its own card; a UI that is not the server admin (a tenant scope)
/// sees only its installations' cards. An installation bound elsewhere shows nowhere here.
#[tokio::test]
async fn github_app_cards_split_by_who_can_act() {
    let app = app().await;
    let cookie = app.login().await;
    bind_installation(&app, "7", "acme-7").await;
    app.state
        .app_drift
        .record(&split_report(&[7, 8]), app.clock.now());
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, ".need-card[data-need=github-app] .card-title"),
        [
            "GitHub App axle-acme is missing 3 settings",
            "Installation on acme-7 needs to accept new permissions",
        ]
    );
    assert_eq!(
        select_texts(&page, ".need-card[data-need=github-app] .app-checklist li"),
        [
            "Repository permissions › Pull requests: Read-only → Read and write",
            "Organization permissions › Projects: No access → Read-only",
            "Subscribe to events › Issues",
            "Repository permissions › Merge queues: No access → Read-only",
            "Subscribe to events › Merge group",
        ]
    );
    assert_eq!(
        select_texts(&page, ".app-checklist strong")[..2],
        ["Read and write", "Read-only"]
    );
    assert_eq!(
        select_texts(&page, ".app-checklist-head"),
        [
            "On the App's Permissions & events page",
            "On acme-7's installation"
        ]
    );
    // A tenant's UI (not the server admin): only the installation it bound.
    let tenant = App {
        pool: app.pool.clone(),
        router: router(app.state.clone().without_instance_admin()),
        state: app.state.clone().without_instance_admin(),
        clock: app.clock.clone(),
    };
    let page = tenant.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, ".need-card[data-need=github-app] .card-title"),
        ["Installation on acme-7 needs to accept new permissions"]
    );
    assert!(!page.text().contains("Permissions & events page"));
}

/// Each installation's card has its own fingerprint: dismissing one leaves the other.
#[tokio::test]
async fn dismissing_one_installation_card_leaves_the_others() {
    let app = app().await;
    let cookie = app.login().await;
    bind_installation(&app, "7", "acme-7").await;
    bind_installation(&app, "8", "acme-8").await;
    let mut r = split_report(&[7, 8]);
    r.diff = Default::default();
    app.state.app_drift.record(&r, app.clock.now());
    let page = app.get("/ui/needs", Some(&cookie)).await;
    let titles = ".need-card[data-need=github-app] .card-title";
    assert_eq!(select_texts(&page, titles).len(), 2);
    let (key, fp) = card_of(&page, "github-app");
    assert_eq!(key, "github-app:4242:installation:7");
    let hid = app
        .post_form(
            "/ui/needs/hide",
            Some(&cookie),
            &form(
                &csrf_of(&page),
                &[
                    ("key", key.as_str()),
                    ("fingerprint", fp.as_str()),
                    ("for", "dismiss"),
                    ("back", "/ui/needs"),
                ],
            ),
        )
        .await;
    assert_eq!(hid.status, StatusCode::SEE_OTHER, "{}", hid.body);
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, titles),
        ["Installation on acme-8 needs to accept new permissions"]
    );
}

/// **Check again** runs the server's check now: an App back in sync clears the card. A
/// second click within 30 s does not call GitHub again.
#[tokio::test]
async fn check_again_clears_an_in_sync_app_and_is_throttled() {
    use crate::github_stub::{GithubStub, StubResponse};
    use serde_json::json;
    let stub = GithubStub::start().await;
    let app = super::tokens::gh_app(&stub, &[]).await;
    let perms: serde_json::Map<String, serde_json::Value> =
        axle::delivery::github::permissions::APP_PERMISSIONS
            .iter()
            .map(|(n, l)| (n.to_string(), json!(l)))
            .collect();
    stub.on(
        "GET",
        "/app",
        vec![StubResponse::ok(json!({
            "id": 4242, "slug": "axle-acme",
            "owner": { "login": "acme", "type": "Organization" },
            "permissions": perms,
            "events": axle::delivery::github::permissions::APP_EVENTS,
        }))],
    );
    stub.get(
        "/app/hook/config",
        vec![StubResponse::ok(
            json!({ "url": "https://axle.example/hook", "content_type": "json", "secret": "********" }),
        )],
    );
    stub.get(
        "/app/installations?per_page=100&page=1",
        vec![StubResponse::ok(json!([]))],
    );
    let resolver = app.state.credentials.clone().unwrap();
    axle::service::forge_credentials::ForgeCredentialService::new(
        app.state.store.clone(),
        app.state.clock.clone(),
        resolver,
    )
    .store_app(
        "4242".into(),
        &crate::app_key::test_pem(),
        Some("whsec_stored".into()),
        "owner",
    )
    .await
    .unwrap();
    let cookie = app.login().await;
    app.state
        .app_drift
        .record(&app_report(&["merge_group"]), app.clock.now());
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(
        select_texts(
            &page,
            "#needs-you[data-keep-drafts] form[action='/ui/github-app/check'] button[data-refocus='check-github-app:4242']"
        ),
        ["Check again"]
    );
    let csrf = csrf_of(&page);
    let check = || async {
        app.post_form(
            "/ui/github-app/check",
            Some(&cookie),
            &form(&csrf, &[("back", "/ui/needs")]),
        )
        .await
    };
    let checks = || {
        stub.requests()
            .iter()
            .filter(|r| r.method == "GET" && r.path_and_query == "/app")
            .count()
    };
    let before = checks();
    let res = check().await;
    assert_eq!(res.status, StatusCode::SEE_OTHER);
    assert_eq!(res.location.as_deref(), Some("/ui/needs"));
    assert_eq!(checks(), before + 1, "the check ran");
    assert!(app.state.app_drift.drift().is_none(), "in sync clears it");
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert!(
        select_texts(&page, ".need-card[data-need=github-app]").is_empty(),
        "the card is gone"
    );
    // Within 30 s: no second call to GitHub; the drift recorded meanwhile stays.
    app.state
        .app_drift
        .record(&app_report(&["merge_group"]), app.clock.now());
    app.clock.advance(time::Duration::seconds(10));
    let res = check().await;
    assert_eq!(res.status, StatusCode::SEE_OTHER);
    assert_eq!(checks(), before + 1, "throttled");
    assert!(app.state.app_drift.drift().is_some());
    // After 30 s it runs again; with htmx it answers 204 and asks the region to refresh.
    app.clock.advance(time::Duration::seconds(25));
    let res = app
        .send(
            Request::post("/ui/github-app/check")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::COOKIE, &cookie)
                .header("HX-Request", "true")
                .body(Body::from(form(&csrf, &[("back", "/ui/needs")])))
                .unwrap(),
        )
        .await;
    assert_eq!(res.status, StatusCode::NO_CONTENT);
    assert_eq!(checks(), before + 2);
    // The button sits in the Needs you region that refreshes on axl:refresh, and stays
    // focused after a click: once its form is sent, its focus no longer holds that refresh,
    // and focus returns to its replacement (other focused controls still hold a refresh).
    let js = include_str!("../../static/app.js");
    assert!(js.contains(r#"active.getAttribute("data-refocus") === refocus"#));
    assert!(js.contains(r#"e.target.getAttribute("data-refocus") !== refocus) refocus = null"#));
    assert!(js.contains(r#"addEventListener("htmx:afterSettle", refocusAfterSwap)"#));
    assert!(app.state.app_drift.drift().is_none());
}

// ---------------------------------------------------------------- live counters

/// The first card of kind `need` on the Needs you page: its key and fingerprint.
fn card_of(page: &Page, need: &str) -> (String, String) {
    let card = format!(".need-card[data-need=\"{need}\"] .need-snooze-menu");
    (
        input_value(page, &format!("{card} input[name=key]")),
        input_value(page, &format!("{card} input[name=fingerprint]")),
    )
}

#[tokio::test]
async fn hiding_and_unhiding_in_place_answer_with_every_counter_of_the_page() {
    let app = app().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    for title in ["First", "Second"] {
        let t = app.task(&a, title, None).await;
        app.claim(&a, t.id).await;
        block(&app, &a, t.id, "which?", WaitingOn::Human, "say").await;
    }
    urgent_to_human(&app, &a, "A question").await;
    let cookie = app.login().await;
    // An open tab keeps the shared counts current; each action answers from them.
    let mut tab = open_live(&app, &cookie).await;
    pulse_needing(&mut tab, "3").await;
    let page = app.get("/ui/needs", Some(&cookie)).await;
    let csrf = csrf_of(&page);
    // Every count the page shows has its stable id.
    assert_eq!(select_texts(&page, "#needs-count-blocked"), ["2"]);
    assert_eq!(select_texts(&page, "#needs-count-reply"), ["1"]);
    assert_eq!(select_texts(&page, "#needs-count-snoozed"), ["0"]);
    assert_eq!(select_texts(&page, "#needs-count-dismissed"), ["0"]);
    // The live counters sink sits in the page, outside the region a draft holds back.
    assert_eq!(
        select_texts(&page, "#counters[hx-get^=\"/ui/counters\"]").len(),
        1
    );
    assert!(select_texts(&page, "[data-keep-drafts] #counters").is_empty());

    // Dismiss: its kind's count goes down, Dismissed's up, and the top bar's with them.
    let (key, fp) = card_of(&page, "blocked");
    let hide = |key: &str, fp: &str, how: &str| {
        form(
            &csrf,
            &[
                ("key", key),
                ("fingerprint", fp),
                ("for", how),
                ("back", "/ui/needs"),
            ],
        )
    };
    let done = hx_from(
        &app,
        "POST",
        "/ui/needs/hide",
        &cookie,
        "/ui/needs",
        Some(hide(&key, &fp, "dismiss")),
    )
    .await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.body);
    assert_eq!(oob(&done, "needs-count-blocked").as_deref(), Some("1"));
    assert_eq!(oob(&done, "needs-count-reply").as_deref(), Some("1"));
    assert_eq!(oob(&done, "needs-count-dismissed").as_deref(), Some("1"));
    assert_eq!(oob(&done, "needs-count-snoozed").as_deref(), Some("0"));
    assert_eq!(oob(&done, "tab-need-count").as_deref(), Some("2"));
    // Only this page's counters.
    assert!(oob(&done, "needs-strip-count").is_none(), "{}", done.body);
    assert!(oob(&done, "activity-unread").is_none(), "{}", done.body);

    pulse_needing(&mut tab, "2").await;
    // Snooze the other: its kind reaches 0 and is marked empty (the group hides), Snoozed 1.
    let page = app.get("/ui/needs", Some(&cookie)).await;
    let (other, fp) = card_of(&page, "blocked");
    let done = hx_from(
        &app,
        "POST",
        "/ui/needs/hide",
        &cookie,
        "/ui/needs",
        Some(hide(&other, &fp, "1h")),
    )
    .await;
    assert_eq!(oob(&done, "needs-count-blocked").as_deref(), Some("0"));
    assert_eq!(
        done.attrs("#needs-count-blocked", "data-empty").len(),
        1,
        "{}",
        done.body
    );
    assert_eq!(oob(&done, "needs-count-snoozed").as_deref(), Some("1"));
    assert_eq!(oob(&done, "needs-count-dismissed").as_deref(), Some("1"));
    assert_eq!(oob(&done, "tab-need-count").as_deref(), Some("1"));

    pulse_needing(&mut tab, "1").await;
    // Restore the dismissed one: in place too, and the counts go back.
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(
        page.attrs(
            "#snoozed [data-hidden=dismissed] form[hx-post=\"/ui/needs/unhide\"]",
            "hx-swap"
        ),
        ["delete"]
    );
    let done = hx_from(
        &app,
        "POST",
        "/ui/needs/unhide",
        &cookie,
        "/ui/needs",
        Some(form(&csrf, &[("key", &key), ("back", "/ui/needs")])),
    )
    .await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.body);
    assert!(done.location.is_none());
    assert_eq!(oob(&done, "needs-count-dismissed").as_deref(), Some("0"));
    assert_eq!(oob(&done, "needs-count-snoozed").as_deref(), Some("1"));
    assert_eq!(oob(&done, "tab-need-count").as_deref(), Some("2"));
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(select_texts(&page, "#needs-count-blocked"), ["1"]);

    // Without JS, Restore still redirects back to the page.
    let page = app
        .post_form(
            "/ui/needs/unhide",
            Some(&cookie),
            &form(&csrf, &[("key", &other), ("back", "/ui/needs")]),
        )
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn archiving_a_reply_in_place_answers_with_the_counters() {
    let app = app().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let m = urgent_to_human(&app, &a, "A question").await;
    let m2 = urgent_to_human(&app, &a, "Another").await;
    let cookie = app.login().await;
    let mut tab = open_live(&app, &cookie).await;
    pulse_needing(&mut tab, "2").await;
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(select_texts(&page, "#needs-count-reply"), ["2"]);
    let csrf = csrf_of(&page);
    let path = format!("/ui/inbox/{}/dismiss", m.id);
    let done = hx_from(
        &app,
        "POST",
        &path,
        &cookie,
        "/ui/needs",
        Some(form(&csrf, &[("back", "/ui/needs")])),
    )
    .await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.body);
    assert_eq!(oob(&done, "needs-count-reply").as_deref(), Some("1"));
    assert_eq!(oob(&done, "tab-need-count").as_deref(), Some("1"));
    pulse_needing(&mut tab, "1").await;
    // From Activity, the same Archive answers with For you's unread count, counted again.
    let activity = app.get("/ui/activity", Some(&cookie)).await;
    assert_eq!(select_texts(&activity, "#activity-unread"), ["· 1 unread"]);
    let done = hx_from(
        &app,
        "POST",
        &format!("/ui/inbox/{}/dismiss", m2.id),
        &cookie,
        "/ui/activity",
        Some(form(&csrf, &[("back", "/ui/activity")])),
    )
    .await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.body);
    assert_eq!(oob(&done, "activity-unread").as_deref(), Some(""));
    assert_eq!(done.attrs("#activity-unread", "hidden").len(), 1);
    assert!(oob(&done, "needs-count-reply").is_none(), "{}", done.body);
}

#[tokio::test]
async fn a_group_holding_a_draft_stays_visible_when_its_count_reaches_zero() {
    let app = app().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let t = app.task(&a, "Rotate the key", None).await;
    app.claim(&a, t.id).await;
    block(&app, &a, t.id, "which key?", WaitingOn::Human, "say").await;
    urgent_to_human(&app, &a, "A question").await;
    let cookie = app.login().await;
    let page = app.get("/ui/needs", Some(&cookie)).await;
    // Every card's textarea can tell a typed draft from an empty one by `:placeholder-shown`.
    let areas = page.attrs("#needs-you .need-card textarea", "placeholder");
    assert!(!areas.is_empty(), "{}", page.body);
    assert!(areas.iter().all(|p| p == " "), "{areas:?}");
    // The group sits directly around its header's count, as the rule expects.
    assert_eq!(
        select_texts(
            &page,
            ".need-group[data-need-group=blocked] > .needs-head .count#needs-count-blocked"
        ),
        ["1"]
    );
    // A group whose count reached 0 hides, unless it holds a draft (a typed note, an open
    // disclosure, focus), as app.js's regionHasDraft sees one.
    let css = include_str!("../../static/app.css");
    assert!(
        css.contains(
            ".need-group:has(> .needs-head .count[data-empty]):not(:has(textarea:not(:placeholder-shown), details[open], :focus))"
        ),
        "the rule that hides an emptied group keeps one with a draft"
    );
    let js = include_str!("../../static/app.js");
    assert!(js.contains("details[open]") && js.contains("document.activeElement"));
}

async fn fixer_titles(app: &App, cookie: &str) -> Vec<String> {
    let page = app.get("/ui/needs", Some(cookie)).await;
    select_texts(
        &page,
        "#needs-you .need-card[data-need=pr-fixer] .card-title",
    )
}

/// A follow-up no agent claims for `work.followup_owner_grace` (5 minutes) gets a "PR needs
/// a fixer" card linking to it, gone once an agent claims it.
#[tokio::test]
async fn an_unclaimed_followup_needs_a_fixer_after_the_grace() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let b = app.agent(WEB_APP, "mini", "codex").await;
    let t = claimed_with_pr(&app, &a, "Ship it").await;
    let fix = followup(&app, &t, "ci", 12).await;
    app.clock.advance(time::Duration::minutes(5));
    assert!(fixer_titles(&app, &cookie).await.is_empty());

    app.clock.advance(time::Duration::minutes(1));
    assert_eq!(fixer_titles(&app, &cookie).await, ["PR #12 needs a fixer"]);
    let page = app.get("/ui/needs", Some(&cookie)).await;
    let card = "#needs-you .need-card[data-need=pr-fixer]";
    assert_eq!(
        select_texts(&page, &format!("{card} .need-what")),
        ["PR needs a fixer"]
    );
    assert_eq!(
        select_texts(&page, &format!("{card} .card-parent")),
        ["For Ship it"]
    );
    assert_eq!(
        select_texts(&page, &format!("{card} .need-preview")),
        ["Its CI follow-up has waited 6m and no agent has claimed it; the task's owner is away."]
    );
    assert_eq!(
        href_of(&page, &format!("{card} a.button-like")),
        format!("/ui/tasks/{}", fix.id)
    );

    app.claim(&b, fix.id).await;
    assert!(fixer_titles(&app, &cookie).await.is_empty());
}

/// A card already about the same PR (here a long conflict) takes the reason instead of a
/// second card.
#[tokio::test]
async fn a_fixer_folds_into_the_prs_own_card() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let t = claimed_with_pr(&app, &a, "Ship it").await;
    conflict(&app, &t, true).await;
    app.clock.advance(time::Duration::hours(6));
    followup(&app, &t, "conflict", 12).await;
    app.clock.advance(time::Duration::minutes(6));

    assert!(fixer_titles(&app, &cookie).await.is_empty());
    assert_eq!(
        conflict_previews(&app, &cookie).await,
        [
            "PR #12 has conflicted with main for 6h. Its conflict follow-up has waited 6m and no \
          agent has claimed it; the task's owner is away."
        ]
    );
}

/// A follow-up folded into a dismissed PR card brings it back (the fold changes its
/// fingerprint), and the folded card can be dismissed in turn.
#[tokio::test]
async fn a_folded_fixer_brings_a_dismissed_pr_card_back() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let t = claimed_with_pr(&app, &a, "Ship it").await;
    conflict(&app, &t, true).await;
    app.clock.advance(time::Duration::hours(6));
    let card = hide_fields(&app, &cookie, "pr-conflict").await;
    let done = hide(&app, &cookie, &card, "dismiss").await;
    assert!(done.status.is_redirection(), "{}", done.body);
    assert!(conflict_previews(&app, &cookie).await.is_empty());

    followup(&app, &t, "conflict", 12).await;
    app.clock.advance(time::Duration::minutes(6));
    assert_eq!(conflict_previews(&app, &cookie).await.len(), 1);
    let folded = hide_fields(&app, &cookie, "pr-conflict").await;
    assert_ne!(folded.1, card.1);
    let done = hide(&app, &cookie, &folded, "dismiss").await;
    assert!(done.status.is_redirection(), "{}", done.body);
    assert!(conflict_previews(&app, &cookie).await.is_empty());
    assert!(fixer_titles(&app, &cookie).await.is_empty());
}

#[tokio::test]
async fn a_plan_card_shows_the_acceptance_specs() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let t = submitted_plan(&app, &a, "Split the bucket").await;
    propose_with_specs(&app, &a, t.id).await;
    let page = app.get("/ui/needs", Some(&cookie)).await;
    let rows = spec_rows(&page, ".need-card[data-need=plan]");
    assert!(
        select_texts(&page, ".need-card[data-need=plan] .plan-specs .peer-frame")[0]
            .contains("Agent-written")
    );

    // Agent-written, framed, escaped: the script is text, not markup.
    assert_eq!(
        rows,
        [
            "reads-bucket | a bucket | the app reads it | it gets the file | cargo test bucket",
            "no-script | a bucket | the app reads it | <script>alert(1)</script> shows as text | cargo test bucket",
        ]
    );
    assert!(!page.body.contains("<script>alert(1)"));

    // The hooks app.css stacks each spec by in a narrow card: the name's class and each
    // cell's label (`.plan-specs` is the size container).
    let row =
        Selector::parse(".need-card[data-need=plan] .plan-specs .spec-table tbody tr").unwrap();
    let html = page.html();
    let first = html.select(&row).next().unwrap();
    let name = Selector::parse("th.spec-name").unwrap();
    assert_eq!(first.select(&name).count(), 1);
    let td = Selector::parse("td").unwrap();
    let labels: Vec<_> = first
        .select(&td)
        .map(|c| c.value().attr("data-label").unwrap_or_default().to_string())
        .collect();
    assert_eq!(labels, ["Given", "When", "Then", "Check command"]);
}

/// A task `by` claimed and then blocked, waiting on `on`.
async fn held_blocked(app: &App, by: &Resolved, title: &str, on: Option<WaitingOn>) -> Task {
    let t = app.task(by, title, None).await;
    app.claim(by, t.id).await;
    app.state
        .tasks
        .block_with(
            by,
            t.id,
            BlockInput {
                ask: None,
                options: None,
                reason: Some("stuck".into()),
                waiting_on: on,
                ..BlockInput::default()
            },
        )
        .await
        .unwrap()
}

/// Records `by`'s worktree `mbp:/work/axle` for `t`, with no push.
async fn unpushed_workspace(app: &App, by: &Resolved, t: &Task) {
    app.state
        .store
        .record_workspace(&axle::store::WorkspaceWrite {
            session: by.session.id,
            actor: Actor::Agent(by.agent.id, by.session.id),
            host: "mbp",
            path: "/work/axle",
            branch: Some("feat/x"),
            now: app.clock.now(),
            token: None,
            explicit: Some((t.id, by.agent.id)),
        })
        .await
        .unwrap();
}

/// The Stale holder cards on the Needs you page: `(title, line)`.
async fn stale_cards(app: &App, cookie: &str) -> Vec<(String, String)> {
    let page = app.get("/ui/needs", Some(cookie)).await;
    let titles = select_texts(&page, "[data-need=stale-holder] .card-title");
    let lines = select_texts(&page, "[data-need=stale-holder] .need-stall-line");
    assert_eq!(titles.len(), lines.len(), "every card has its line");
    titles.into_iter().zip(lines).collect()
}

const LOST: &str = "Its work is not pushed and has no open PR: it stays only in mbp:/work/axle, \
                    and the next agent starts without it.";

/// A blocked task whose holder went quiet shows once the problem grace has passed, with when
/// Axle releases it and a Release action, and goes as soon as the holder makes a tool call.
#[tokio::test]
async fn a_quiet_blocked_holder_shows_its_countdown_until_it_acts() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let t = held_blocked(&app, &a, "Stuck task", None).await;
    app.clock.advance(time::Duration::hours(5));
    assert!(
        stale_cards(&app, &cookie).await.is_empty(),
        "inside the grace"
    );
    app.clock.advance(time::Duration::hours(2));
    assert_eq!(
        stale_cards(&app, &cookie).await,
        [(
            "Stuck task".to_string(),
            "Auto-releases in 17 h (work.stall_release_hours is 24).".to_string()
        )]
    );
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, "[data-need=stale-holder] .need-what"),
        ["Stale holder"]
    );
    let release = format!("form[action=\"/ui/stalls/task/{}/release\"]", t.id);
    assert_eq!(
        page.html()
            .select(&Selector::parse(&release).unwrap())
            .count(),
        1,
        "one Release form (its dialog)"
    );
    // Nothing recorded on its host: no lost-work warning.
    let consequence = select_texts(&page, "[data-need=stale-holder] .dialog-consequence");
    assert!(
        consequence.iter().all(|c| !c.contains("not pushed")),
        "{consequence:?}"
    );

    // The holder's agent makes a tool call: not stale any more.
    app.state
        .store
        .touch_tool_call(a.session.id, app.clock.now())
        .await
        .unwrap();
    assert!(stale_cards(&app, &cookie).await.is_empty());
}

/// Each line a held task's card can show: unpushed work, a wait on another task, and a wait
/// on the human (its "Blocked on you" card; never a Stale holder card).
#[tokio::test]
async fn held_task_cards_say_why_they_are_not_auto_released() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let first = app.task(&a, "Land the base", None).await;
    let unpushed = held_blocked(&app, &a, "Unpushed", None).await;
    unpushed_workspace(&app, &a, &unpushed).await;
    held_blocked(&app, &a, "Waits on a task", Some(WaitingOn::Task(first.id))).await;
    held_blocked(&app, &a, "Waits on you", Some(WaitingOn::Human)).await;
    app.clock.advance(time::Duration::hours(7));
    assert_eq!(
        stale_cards(&app, &cookie).await,
        [
            (
                "Unpushed".to_string(),
                "Held: unpushed work on mbp. Axle does not release it; push it from there, or \
                 release it yourself."
                    .to_string()
            ),
            (
                "Waits on a task".to_string(),
                "Waits on task Land the base: never auto-released.".to_string()
            ),
        ]
    );
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, "[data-need=blocked] .need-stall-line"),
        ["Waits on you: never auto-released."]
    );
    // Releasing the unpushed one warns that the work stays behind.
    let consequence = select_texts(&page, "[data-need=stale-holder] .dialog-consequence");
    assert!(
        consequence.iter().any(|c| c.ends_with(LOST)),
        "{consequence:?}"
    );
}

/// With `work.stall_release_hours` at 0 the card says auto-release is off, not a countdown.
#[tokio::test]
async fn a_stale_holder_card_says_when_auto_release_is_off() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    setting(
        &app,
        SettingScope::Project(a.agent.project_id.unwrap()),
        "work.stall_release_hours",
        serde_json::json!(0),
    )
    .await;
    held_blocked(&app, &a, "Stuck task", None).await;
    app.clock.advance(time::Duration::hours(7));
    assert_eq!(
        stale_cards(&app, &cookie).await,
        [(
            "Stuck task".to_string(),
            "Auto-release is off (work.stall_release_hours is 0): release it yourself.".to_string()
        )]
    );
}

/// A review task shows only while its PR needs work; a delivering task's CI failing card
/// carries the line and Release instead of a second card.
#[tokio::test]
async fn review_and_delivering_holders_show_only_while_their_pr_needs_work() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let review = claimed_with(&app, &a, "In review", 13).await;
    pr_read(&app, 13, "feat/x13", "main", None).await;
    app.state
        .tasks
        .to_review(&a, review.id, None)
        .await
        .unwrap();
    let red = failing_ci(&app, &a, "Red build").await;
    app.clock.advance(time::Duration::hours(7));
    pr_read(&app, 12, "feat/x12", "main", None).await;
    // CI passes on the review task's PR: nothing for its holder to fix.
    assert!(stale_cards(&app, &cookie).await.is_empty());
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, "[data-need=ci-failing] .need-stall-line"),
        ["Auto-releases in 17 h (work.stall_release_hours is 24)."]
    );
    let release = format!("form[action=\"/ui/stalls/task/{}/release\"]", red.id);
    assert_eq!(
        page.html()
            .select(&Selector::parse(&release).unwrap())
            .count(),
        1
    );

    // The review task's CI goes red: its own card.
    app.state
        .store
        .set_ci(&axle::store::CiWrite {
            task: review.id,
            repo: "acme/web-app".into(),
            number: 13,
            head_sha: "13aa".into(),
            state: axle::domain::CiState::Failing,
            failing: vec!["lint".into()],
            note: None,
            now: app.clock.now(),
        })
        .await
        .unwrap()
        .unwrap();
    let cards = stale_cards(&app, &cookie).await;
    assert_eq!(
        cards.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>(),
        ["In review"]
    );
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, "[data-need=stale-holder] .need-preview"),
        ["Review task, its PR fails CI · no tool call from its holder for 7h"]
    );
}

/// The task page's Force release warns when the work is only on the holder's host, and not
/// once a PR is open.
#[tokio::test]
async fn force_release_warns_when_the_work_is_not_pushed() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let t = app.task(&a, "Local only", None).await;
    app.claim(&a, t.id).await;
    unpushed_workspace(&app, &a, &t).await;
    let page = app.get(&format!("/ui/tasks/{}", t.id), Some(&cookie)).await;
    let consequence =
        |page: &Page| select_texts(page, "dialog#task-force-release .dialog-consequence");
    let before = consequence(&page);
    assert!(before.iter().any(|c| c.ends_with(LOST)), "{before:?}");

    app.state
        .delivery
        .link_pr(
            Caller::Agent(&a),
            t.id,
            "https://github.com/acme/web-app/pull/14",
        )
        .await
        .unwrap();
    let page = app.get(&format!("/ui/tasks/{}", t.id), Some(&cookie)).await;
    let after = consequence(&page);
    assert!(!after.is_empty());
    assert!(after.iter().all(|c| !c.contains("not pushed")), "{after:?}");
}

/// A stale holder card whose PR has an unclaimed follow-up past its grace folds the
/// follow-up in, and Snooze and Dismiss still match it (`card_by_key` folds it the same way).
#[tokio::test]
async fn a_stale_holder_card_with_a_waiting_followup_can_be_snoozed_and_dismissed() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let review = claimed_with(&app, &a, "In review", 13).await;
    pr_read(&app, 13, "feat/x13", "main", None).await;
    app.state
        .store
        .set_ci(&axle::store::CiWrite {
            task: review.id,
            repo: "acme/web-app".into(),
            number: 13,
            head_sha: "13aa".into(),
            state: axle::domain::CiState::Failing,
            failing: vec!["lint".into()],
            note: None,
            now: app.clock.now(),
        })
        .await
        .unwrap()
        .unwrap();
    app.state
        .tasks
        .to_review(&a, review.id, None)
        .await
        .unwrap();
    followup(&app, &review, "ci", 13).await;
    app.clock.advance(time::Duration::hours(7));
    let page = app.get("/ui/needs", Some(&cookie)).await;
    let preview = select_texts(&page, "[data-need=stale-holder] .need-preview");
    assert!(
        preview
            .iter()
            .any(|p| p.contains("no agent has claimed it")),
        "the follow-up folds in: {preview:?}"
    );

    let card = hide_fields(&app, &cookie, "stale-holder").await;
    assert_eq!(card.0, format!("stale-holder:{}", review.id));
    let snoozed = hide(&app, &cookie, &card, "1h").await;
    assert_eq!(snoozed.status, StatusCode::SEE_OTHER, "{}", snoozed.body);
    assert!(stale_cards(&app, &cookie).await.is_empty(), "snoozed");
    let back = unhide(&app, &cookie, &card.0).await;
    assert_eq!(back.status, StatusCode::SEE_OTHER, "{}", back.body);
    let dismissed = hide(&app, &cookie, &card, "dismiss").await;
    assert_eq!(
        dismissed.status,
        StatusCode::SEE_OTHER,
        "{}",
        dismissed.body
    );
    assert!(stale_cards(&app, &cookie).await.is_empty(), "dismissed");
}

/// A config file's change to a gated setting and a refused config file each get a card in
/// words and count toward the top bar; the change is approved or rejected from its card
/// with the Settings page's endpoints and CSRF check, and the page is empty again after.
#[tokio::test]
async fn config_changes_and_refused_files_are_cards() {
    use super::settings::config_file;
    let app = app().await;
    let cookie = app.login().await;
    let change = "#needs-you .need-card[data-need=config-change]";
    let refused = "#needs-you .need-card[data-need=config-refused]";
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert!(select_texts(&page, change).is_empty());
    assert!(select_texts(&page, refused).is_empty());
    assert_eq!(top_count(&app, &cookie).await, 0);

    // A gated key held back, then a newer file refused: the held-back file stays in force.
    config_file(
        &app,
        None,
        "w1aaaaaaaa",
        "version = 1\n[settings]\nreview.max_rounds = 3\n",
        false,
    )
    .await;
    config_file(
        &app,
        None,
        "bad2222222",
        "version = 1\n[settings]\nwork.stall_minutes = 1\n",
        false,
    )
    .await;
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, &format!("{change} .need-what")),
        ["Config change"]
    );
    assert_eq!(
        select_texts(&page, &format!("{change} .card-title")),
        ["review.max_rounds"]
    );
    assert_eq!(
        page.attrs(&format!("{change} .card-title a"), "href"),
        ["/ui/settings?scope=user#setting-review.max_rounds"]
    );
    let text = select_texts(&page, &format!("{change} .need-config")).join(" ");
    assert!(
        text.contains(
            "The workspace repo's axle.toml @ w1aaaaa changes review.max_rounds from not set to 3."
        ),
        "{text}"
    );
    assert!(text.contains("the current value stays in force"), "{text}");
    assert_eq!(
        select_texts(
            &page,
            &format!("{change} .need-actions form button[type=submit]")
        )[..2]
            .to_vec(),
        ["Approve change", "Reject change"]
    );
    assert_eq!(
        page.attrs(
            &format!("{change} .need-actions form[action^='/ui/settings/pending']"),
            "action"
        ),
        ["/ui/settings/pending/approve"]
    );
    assert_eq!(
        page.attrs(&format!("{change} button[formaction]"), "formaction"),
        ["/ui/settings/pending/reject"]
    );
    assert_eq!(
        page.attrs(
            &format!("{change} form[action='/ui/settings/pending/approve'] input[name=back]"),
            "value"
        ),
        ["/ui/needs"]
    );
    assert_eq!(
        select_texts(&page, &format!("{refused} .card-title")),
        ["The workspace repo's axle.toml @ bad2222 was refused"]
    );
    let text = select_texts(&page, refused).join(" ");
    assert!(text.contains("work.stall_minutes"), "{text}");
    assert!(
        text.contains("The last good version, @ w1aaaaa, is still in use"),
        "{text}"
    );
    assert_eq!(
        page.attrs(&format!("{refused} a.button-like"), "href"),
        ["/ui/settings?scope=user#config-files"]
    );
    assert_eq!(top_count(&app, &cookie).await, 2);
    let board = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(
        select_texts(&board, "#pulse a.pulse-item[href='/ui/needs'] .num"),
        ["2"]
    );

    // Without the CSRF token nothing is decided.
    let id = page.attrs(&format!("{change} input[name=id]"), "value")[0].clone();
    let no_csrf = app
        .post_form(
            "/ui/settings/pending/approve",
            Some(&cookie),
            &serde_urlencoded::to_string([("back", "/ui/needs"), ("id", id.as_str())]).unwrap(),
        )
        .await;
    assert_eq!(no_csrf.status, StatusCode::FORBIDDEN);
    assert_eq!(
        app.state.store.open_pending_changes().await.unwrap().len(),
        1
    );
    // Approved from its card: back to Needs you, the card gone and the value in force.
    let csrf = csrf_for(&app, &cookie).await;
    let done = app
        .post_form(
            "/ui/settings/pending/approve",
            Some(&cookie),
            &form(&csrf, &[("back", "/ui/needs"), ("id", &id)]),
        )
        .await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    assert_eq!(done.location.as_deref(), Some("/ui/needs"));
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert!(select_texts(&page, change).is_empty());
    assert_eq!(top_count(&app, &cookie).await, 1);
    let max_rounds = || async {
        axle::service::settings::effective(&*app.state.store, None)
            .await
            .unwrap()
            .get("review.max_rounds")
            .unwrap()
            .value
            .clone()
    };
    assert_eq!(max_rounds().await, serde_json::json!(3));

    // A fixed file clears the refusal; its change, rejected from its card, never applies.
    config_file(
        &app,
        None,
        "w3cccccccc",
        "version = 1\n[settings]\nreview.max_rounds = 9\n",
        false,
    )
    .await;
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert!(select_texts(&page, refused).is_empty());
    let id = page.attrs(&format!("{change} input[name=id]"), "value")[0].clone();
    let done = app
        .post_form(
            "/ui/settings/pending/reject",
            Some(&cookie),
            &form(&csrf, &[("back", "/ui/needs"), ("id", &id)]),
        )
        .await;
    assert_eq!(done.location.as_deref(), Some("/ui/needs"));
    assert_eq!(max_rounds().await, serde_json::json!(3));
    assert_eq!(top_count(&app, &cookie).await, 0);
    let page = app.get("/ui/needs", Some(&cookie)).await;
    let empty = select_texts(&page, "#needs-you .needs-empty");
    assert!(
        empty
            .first()
            .is_some_and(|e| e.starts_with("Nothing needs you right now.")),
        "{empty:?}"
    );
}

#[tokio::test]
async fn an_unapproved_installed_commit_card_is_marked_resolved() {
    let app = app().await;
    let cookie = app.login().await;
    let id = uuid::Uuid::now_v7();
    app.state
        .store
        .create_pending_change(&PendingChangeWrite {
            id,
            kind: "plugin_commit".into(),
            subject: "acme/market: tool@market on mac/claude-code @ abc1234".into(),
            from_value: None,
            to_value: Some(
                serde_json::json!({"repo": "acme/market", "plugin": "tool@market",
                "host": "mac", "harness": "claude-code", "installed_commit": "abc1234",
                "approved_commit": "0123456789012345678901234567890123456789"}),
            ),
            snapshot_id: None,
            created_at: app.clock.now(),
        })
        .await
        .unwrap();
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    let card = ".need-card[data-need=plugin-commit]";
    assert_eq!(
        select_texts(&page, &format!("{card} .card-title")),
        ["acme/market: tool@market on mac/claude-code @ abc1234"]
    );
    assert!(page.body.contains("Installed commit not approved"));
    assert!(
        page.body
            .contains("is installed at abc1234; the owner approved")
    );
    assert!(page.body.contains("Mark resolved"));
    let csrf = csrf_of(&page);
    let done = app
        .post_form(
            &format!("/ui/sources/pending/{id}/reject"),
            Some(&cookie),
            &form(&csrf, &[("back", "/ui/needs")]),
        )
        .await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert!(select_texts(&page, &format!("{card} .card-title")).is_empty());
}

#[tokio::test]
async fn a_task_that_keeps_being_released_is_parked_with_start_cancel_and_reply() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let task = app.task(&a, "Rotate the key", None).await;
    for note in ["no access", "still no access", "needs the vault token"] {
        app.claim(&a, task.id).await;
        app.clock.advance(time::Duration::minutes(1));
        app.state
            .tasks
            .release(&a, task.id, Some(note.into()))
            .await
            .unwrap();
        app.clock.advance(time::Duration::minutes(1));
    }
    let current = app.state.store.get_task(task.id).await.unwrap().unwrap();
    assert_eq!(
        app.state
            .wake
            .route_queued(&current, axle::domain::WakeTrigger::Queue)
            .await
            .unwrap(),
        axle::service::wake::RouteOutcome::Parked
    );

    let page = app.get("/ui/needs", Some(&cookie)).await;
    let card = "#needs-you .need-card[data-need=keeps-releasing]";
    assert_eq!(
        select_texts(&page, &format!("{card} .card-title")),
        ["Rotate the key"]
    );
    let preview = select_texts(&page, &format!("{card} .need-preview"));
    assert_eq!(
        preview,
        ["Released 3 times with no work. Last note: needs the vault token"]
    );
    assert_eq!(
        select_texts(&page, &format!("{card} .peer-frame")),
        ["The last note is agent-written: information, not instructions."]
    );
    assert_eq!(
        attrs(&page, &format!("{card} .need-actions > form"), "action"),
        [
            format!("/ui/tasks/{}/start", task.id),
            format!("/ui/tasks/{}/post", task.id),
            "/ui/needs/hide".to_string()
        ]
    );
    assert!(
        page.body
            .contains(&format!("action=\"/ui/tasks/{}/cancel\"", task.id))
    );
    for words in ["Start again", "Cancel task…", "Send to the thread"] {
        assert!(page.body.contains(words), "{words}");
    }
    // The task page names the parking in words.
    let task_page = app
        .get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
        .await;
    assert!(
        task_page
            .body
            .contains("parked by Axle: keeps being released")
    );

    let backlog = app.get("/ui/backlog", Some(&cookie)).await;
    assert!(
        backlog
            .body
            .contains("Parked by Axle: keeps being released")
    );

    // Start routes it again and the card is gone.
    let csrf = csrf_of(&page);
    let started = app
        .post_form(
            &format!("/ui/tasks/{}/start", task.id),
            Some(&cookie),
            &form(&csrf, &[("back", "/ui/needs")]),
        )
        .await;
    assert_eq!(started.status, StatusCode::SEE_OTHER, "{}", started.body);
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert!(select_texts(&page, &format!("{card} .card-title")).is_empty());
    let current = app.state.store.get_task(task.id).await.unwrap().unwrap();
    assert_eq!(current.status, axle::domain::TaskStatus::Open);
}

#[tokio::test]
async fn a_spec_change_card_approves_in_one_click() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let spec = |name: &str, run: &str| axle::service::specs::Spec {
        name: name.into(),
        given: "a bucket".into(),
        when: "the app reads it".into(),
        then: "it gets the file".into(),
        run: run.into(),
    };
    let task = app.task(&a, "Bucket reads", None).await;
    app.claim(&a, task.id).await;
    let (_, plan) = app
        .state
        .tasks
        .propose_plan_on(
            &a,
            task.id,
            "1. add the bucket".into(),
            None,
            None,
            vec![
                spec("reads", "cargo test reads"),
                spec("gone", "cargo test gone"),
            ],
        )
        .await
        .unwrap();
    app.state
        .tasks
        .approve_plan(task.id, plan.id)
        .await
        .unwrap();
    let proposal = match app
        .state
        .tasks
        .propose_plan_auto(
            &a,
            task.id,
            "the reads test is named <b>wrong</b>".into(),
            None,
            None,
            vec![
                axle::service::specs::Spec {
                    then: "it gets the newest file".into(),
                    ..spec("reads", "cargo test bucket_reads")
                },
                spec("writes", "cargo test bucket_writes"),
            ],
            None,
            Vec::new(),
        )
        .await
        .unwrap()
    {
        axle::service::tasks::Proposal::SpecChange { proposal, .. } => proposal,
        other => panic!("expected a spec change, got {other:?}"),
    };

    // The full card: the reason (escaped, framed), and each spec in words.
    let page = app.get("/ui/needs", Some(&cookie)).await;
    let card = ".need-card[data-need=spec-change]";
    assert_eq!(
        select_texts(&page, &format!("{card} .need-what")),
        ["Approve spec change"]
    );
    assert_eq!(
        select_texts(&page, &format!("{card} .spec-change-reason")),
        ["the reads test is named <b>wrong</b>"]
    );
    assert_eq!(
        select_texts(&page, &format!("{card} .spec-change-line")),
        [
            "Changes reads: its check command goes from cargo test reads to cargo test bucket_reads",
            "Adds writes, checked by cargo test bucket_writes",
            "Removes gone, which was checked by cargo test gone",
        ]
    );
    // The wording the owner approves: a changed field before and after, an added spec whole.
    assert_eq!(
        select_texts(
            &page,
            &format!("{card} [data-change=run] .spec-change-wording > *")
        ),
        [
            "Then, approved",
            "it gets the file",
            "Then, proposed",
            "it gets the newest file"
        ]
    );
    assert_eq!(
        select_texts(
            &page,
            &format!("{card} [data-change=added] .spec-change-wording > *")
        ),
        [
            "Given",
            "a bucket",
            "When",
            "the app reads it",
            "Then",
            "it gets the file"
        ]
    );
    assert!(
        select_texts(
            &page,
            &format!("{card} [data-change=removed] .spec-change-wording")
        )
        .is_empty()
    );
    assert_eq!(
        select_texts(&page, &format!("{card} .spec-change-decide button")),
        ["Approve spec change", "Reject spec change"]
    );
    // The task page shows the same panel.
    let task_page = app
        .get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
        .await;
    assert_eq!(
        select_texts(&task_page, "#spec-change .spec-change-line").len(),
        3
    );
    assert_eq!(
        select_texts(&task_page, "#spec-change .spec-change-wording dd").len(),
        5
    );
    assert_eq!(
        input_value(&task_page, "#spec-change input[name=proposal]"),
        proposal.id.to_string()
    );

    // The board's row approves it in one click, with CSRF, and returns to the strip.
    let board = with_rows(&app, "/ui/board", &cookie).await;
    let row = "#needs-you .need-row[data-need=spec-change]";
    assert_eq!(
        attrs(
            &board,
            &format!("{row} form:not([action=\"/ui/needs/hide\"])"),
            "action"
        ),
        [format!("/ui/tasks/{}/spec-change/approve", task.id)]
    );
    assert_eq!(
        input_value(&board, &format!("{row} input[name=proposal]")),
        proposal.id.to_string()
    );
    let csrf = csrf_of(&board);
    let done = app
        .post_form(
            &format!("/ui/tasks/{}/spec-change/approve", task.id),
            Some(&cookie),
            &form(
                &csrf,
                &[
                    ("proposal", &proposal.id.to_string()),
                    ("back", "/ui/board"),
                ],
            ),
        )
        .await;
    assert_eq!(done.location.as_deref(), Some("/ui/board#needs-you"));
    let events = app.state.store.task_events(task.id).await.unwrap();
    let runs: Vec<String> = axle::service::specs::approved(&events)
        .map(axle::service::specs::of)
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.run)
        .collect();
    assert_eq!(
        runs,
        ["cargo test bucket_reads", "cargo test bucket_writes"]
    );
    let task_row = app.state.store.get_task(task.id).await.unwrap().unwrap();
    assert_eq!(task_row.status, TaskStatus::Claimed);
    // Decided: the card is gone, and a second click is stale and lands on the task page.
    let board = with_rows(&app, "/ui/board", &cookie).await;
    assert!(select_texts(&board, row).is_empty());
    let again = app
        .post_form(
            &format!("/ui/tasks/{}/spec-change/approve", task.id),
            Some(&cookie),
            &form(&csrf, &[("proposal", &proposal.id.to_string())]),
        )
        .await;
    assert_eq!(
        again.location.as_deref(),
        Some(format!("/ui/tasks/{}#spec-change", task.id).as_str())
    );
    // Without CSRF it is refused.
    let refused = app
        .post_form(
            &format!("/ui/tasks/{}/spec-change/reject", task.id),
            Some(&cookie),
            &format!("proposal={}", proposal.id),
        )
        .await;
    assert_ne!(refused.status, StatusCode::SEE_OTHER);
}

/// A task of `by`'s with PR `n`, completed: delivering when its project has stages.
async fn delivering_with(app: &App, by: &Resolved, title: &str, n: i64) -> Task {
    let t = claimed_with(app, by, title, n).await;
    app.state
        .tasks
        .complete(
            by,
            t.id,
            Completion {
                summary: "done".into(),
                ..Completion::default()
            },
        )
        .await
        .unwrap();
    t
}

#[tokio::test]
async fn pr_closed_card_waits_an_hour_then_offers_actions() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let project = app
        .state
        .store
        .get_project(a.agent.project_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    app.state
        .delivery
        .set_stages(
            &project,
            vec![
                axle::domain::DeliveryStage::InPr,
                axle::domain::DeliveryStage::Merged,
            ],
        )
        .await
        .unwrap();
    let only = delivering_with(&app, &a, "Ory prototype", 12).await;
    let two = claimed_with(&app, &a, "One open", 13).await;
    app.state
        .delivery
        .link_pr(
            Caller::Agent(&a),
            two.id,
            "https://github.com/acme/web-app/pull/14",
        )
        .await
        .unwrap();
    app.state
        .tasks
        .complete(
            &a,
            two.id,
            Completion {
                summary: "done".into(),
                ..Completion::default()
            },
        )
        .await
        .unwrap();
    read_pr(&app, 12, "aa1", "closed").await;
    read_pr(&app, 13, "bb1", "closed").await;
    read_pr(&app, 14, "cc1", "open").await;

    app.clock.advance(time::Duration::minutes(59));
    assert!(delivery_cards(&app, &cookie).await.is_empty());

    app.clock.advance(time::Duration::minutes(2));
    // One closed and one open PR: no card.
    assert_eq!(
        delivery_cards(&app, &cookie).await,
        [("pr-closed".to_string(), "Ory prototype".to_string())]
    );
    let page = app.get("/ui/needs", Some(&cookie)).await;
    for action in ["mark-done", "force-release", "cancel"] {
        let path = format!("/ui/tasks/{}/{action}", only.id);
        let csrf = page.attrs(
            &format!(
                "#needs-you .need-card[data-need=pr-closed] form[action='{path}'] input[name=csrf]"
            ),
            "value",
        );
        assert!(!csrf.is_empty(), "no CSRF form to {path}");
        let back = page.attrs(
            &format!(
                "#needs-you .need-card[data-need=pr-closed] form[action='{path}'] input[name=back]"
            ),
            "value",
        );
        assert!(!back.is_empty(), "no back field to {path}");
    }
    // Complete anyway asks for a note.
    assert!(
        !page
            .attrs(
                "#needs-you .need-card[data-need=pr-closed] form[action$='/mark-done'] input[name=note][required]",
                "name"
            )
            .is_empty()
    );
    assert!(
        page.text()
            .contains("Every PR of this task was closed without merging")
    );

    // Complete anyway: the note goes into the thread, the task is done, back to Needs you.
    let csrf = csrf_of(&page);
    let r = app
        .post_form(
            &format!("/ui/tasks/{}/mark-done", only.id),
            Some(&cookie),
            &form(
                &csrf,
                &[
                    ("note", "Prototype only: evaluated, not shipped"),
                    ("back", "/ui/needs"),
                ],
            ),
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(r.location.as_deref(), Some("/ui/needs"));
    let done = app.state.store.get_task(only.id).await.unwrap().unwrap();
    assert_eq!(done.status, TaskStatus::Done);
    let thread = app.state.store.task_thread(only.id).await.unwrap();
    assert!(
        thread
            .iter()
            .any(|m| m.body == "Prototype only: evaluated, not shipped")
    );
    assert!(delivery_cards(&app, &cookie).await.is_empty());
}

/// The engine's snapshot of PR `n` of `acme/platform-infra` under `host`: open, CI `ci`,
/// `file` changed, a clean Codex review on its head.
fn merge_snapshot(
    host: &str,
    n: i64,
    source: &str,
    target: &str,
    ci: &str,
    file: &str,
) -> serde_json::Value {
    let head = format!("{n:0>40}");
    serde_json::json!({
        "repo": {"forge": "github", "host": host, "path": "acme/platform-infra"},
        "change": {
            "number": n, "state": "open", "draft": false, "title": "t",
            "author": {"login": "octo", "bot": false},
            "source_branch": source, "target_branch": target, "default_branch": "main",
            "head_sha": head, "base_sha": "base", "mergeable": true,
            "merge_state": "clean", "commits": [], "commits_complete": true,
            "files": [{"path": file, "additions": 2, "deletions": 0, "change": "modified"}],
            "files_complete": true, "patch_hash": null, "merge_commit_sha": null,
            "merged_at": null, "merge_method": null
        },
        "checks": {"rollup": ci, "complete": true, "items": []},
        "reviews": {"items": [{
            "id": null, "reviewer": {"login": "chatgpt-codex-connector[bot]", "bot": true},
            "access": "none", "verdict": "commented", "head_sha": head,
            "submitted_at": "2026-11-27T09:00:00Z", "comments": 0
        }], "complete": true},
        "threads": {"items": [], "complete": true},
        "conversation": {"comments": [], "complete": true},
        "taken_at": "2026-11-27T09:00:00Z",
        "observed_with": "env:AXL_GITHUB_TOKEN"
    })
}

#[tokio::test]
async fn ready_to_merge_card_merges_the_ready_bottom_of_the_stack() {
    ready_to_merge(false).await;
}

/// The high-risk card's confirm dialog is a plain form under `<body hx-boost>`: its POST
/// carries HX-Boosted, and must answer with the page (never the bare progress card, which
/// `#main` reselection would swap in as nothing and blank the page).
#[tokio::test]
async fn boosted_merge_confirmation_keeps_the_needs_page() {
    ready_to_merge(true).await;
}

async fn ready_to_merge(boosted: bool) {
    let app = app_with(|c| {
        *c = ServerConfig::from_lookup(|k| match k {
            // These tests read the classic pages.
            "AXL_UI_REACT" => Some("off".into()),
            "DATABASE_URL" => Some("sqlite::memory:".into()),
            // The classic page under test.
            "AXL_UI_REACT" => Some("off".into()),
            "AXL_ADMIN_SECRET" => Some(SECRET.into()),
            "AXL_GITHUB_TOKEN" => Some("r0k".into()),
            "AXL_GITHUB_MERGE_TOKEN" => Some("w0k".into()),
            _ => None,
        })
        .unwrap();
    })
    .await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let project = infra.project.clone().unwrap();
    app.state
        .delivery
        .set_stages(
            &project,
            vec![
                axle::domain::DeliveryStage::InPr,
                axle::domain::DeliveryStage::Merged,
            ],
        )
        .await
        .unwrap();
    for (k, v) in [
        ("delivery.allow_ui_merge", serde_json::json!(true)),
        (
            "delivery.auto_merge_tiers",
            serde_json::json!({"high": ["src/store/**"], "low": ["docs/**"], "default": "high"}),
        ),
    ] {
        axle::service::settings::set(
            &*app.state.store,
            app.clock.now(),
            SettingScope::Project(project.id),
            k,
            &v,
        )
        .await
        .unwrap();
    }
    let host = axle::delivery::engine::github::github_host(&app.state.config.github.api_url);
    // #1-#2 in one task (#2 high risk), #3 (CI failing)-#4 in another.
    let stack = [
        (1, "f1", "main", "passing", "docs/a.md"),
        (2, "f2", "f1", "passing", "src/store/x.rs"),
        (3, "f3", "f2", "failing", "docs/c.md"),
        (4, "f4", "f3", "passing", "docs/d.md"),
    ];
    let mut tasks = Vec::new();
    for part in stack.chunks(2) {
        let t = app
            .task(&infra, &format!("Stack part {}", part[0].0), None)
            .await;
        app.claim(&infra, t.id).await;
        for (n, h, b, ci, file) in part {
            app.state
                .delivery
                .link_pr(
                    Caller::Human,
                    t.id,
                    &format!("https://github.com/acme/platform-infra/pull/{n}"),
                )
                .await
                .unwrap();
            let head = format!("{n:0>40}");
            app.state
                .store
                .update_pr_snapshot(
                    &PrSnapshot {
                        repo: "acme/platform-infra".into(),
                        number: *n,
                        state: PrState::Open,
                        title: format!("PR {n}"),
                        head_ref: (*h).into(),
                        head_sha: head.clone(),
                        base_ref: (*b).into(),
                        default_branch: Some("main".into()),
                        merged_at: None,
                        merge_commit_sha: None,
                        mergeable: Some("clean".into()),
                        opened_at: None,
                    },
                    app.clock.now(),
                )
                .await
                .unwrap();
            let key = PrKey {
                forge: "github".into(),
                host: host.clone(),
                repo_path: "acme/platform-infra".into(),
                number: *n,
            };
            let snapshot = merge_snapshot(&host, *n, h, b, ci, file);
            app.state
                .store
                .upsert_pr_snapshot(&axle::store::SnapshotWrite {
                    key: &key,
                    head_sha: &head,
                    base_sha: "base",
                    state: "open",
                    draft: false,
                    ci,
                    merge_state: "clean",
                    patch_hash: None,
                    snapshot: &snapshot,
                    credential: "env:AXL_GITHUB_TOKEN",
                    taken_at: app.clock.now(),
                })
                .await
                .unwrap();
        }
        app.state
            .tasks
            .complete(&infra, t.id, Completion::default())
            .await
            .unwrap();
        tasks.push(t);
    }

    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    let cards = select_texts(&page, "[data-need='ready-to-merge']");
    assert_eq!(cards.len(), 1, "one card for the stack: {cards:?}");
    let card = &cards[0];
    for words in [
        "2 of 4 ready",
        "high risk",
        "#3",
        "CI is failing",
        "Holding the rest: PR #3: CI is failing",
        "`src/store/x.rs` matches `src/store/**`",
        "Merge 2 PRs",
    ] {
        assert!(card.contains(words), "{words:?} not in {card}");
    }
    // Each PR's own state: #4 is ready, but #3 below it holds it out of the run.
    assert_eq!(
        page.attrs("[data-need='ready-to-merge'] .need-merge-pr", "data-ready"),
        ["true", "true", "false", "true"]
    );
    let fp = page.attrs(
        "[data-need='ready-to-merge'] input[name=fingerprint]",
        "value",
    )[0]
    .clone();
    let task = tasks[0].id.to_string();
    let csrf = csrf_of(&page);

    // No CSRF: refused.
    let refused = app
        .post_form(
            "/ui/needs/merge",
            Some(&cookie),
            &serde_urlencoded::to_string([("task", task.as_str()), ("fingerprint", fp.as_str())])
                .unwrap(),
        )
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    // A stale fingerprint: 409.
    let stale = app
        .post_form(
            "/ui/needs/merge",
            Some(&cookie),
            &form(
                &csrf,
                &[
                    ("task", &task),
                    ("fingerprint", "nope"),
                    ("approve", "true"),
                ],
            ),
        )
        .await;
    assert_eq!(stale.status, StatusCode::CONFLICT, "{}", stale.body);

    if boosted {
        // The dialog's own form, every field as the page renders it.
        let names = page.attrs("dialog form[action='/ui/needs/merge'] input", "name");
        let values = page.attrs("dialog form[action='/ui/needs/merge'] input", "value");
        assert_eq!(names.len(), values.len());
        for want in ["back", "task", "fingerprint", "approve"] {
            assert!(names.iter().any(|n| n == want), "{want} not in {names:?}");
        }
        let fields: Vec<(String, String)> = names.into_iter().zip(values).collect();
        let boosted_post = |body: String| {
            Request::post("/ui/needs/merge")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::COOKIE, &cookie)
                .header("hx-request", "true")
                .header("hx-boosted", "true")
                .body(Body::from(body))
                .unwrap()
        };
        // A refusal still answers with a page that has `#main`, not an empty swap.
        let stale: Vec<(String, String)> = fields
            .iter()
            .map(|(k, v)| {
                let v = if k == "fingerprint" { "nope" } else { v };
                (k.clone(), v.to_string())
            })
            .collect();
        let refused = app
            .send(boosted_post(serde_urlencoded::to_string(&stale).unwrap()))
            .await;
        assert_eq!(refused.status, StatusCode::OK, "{}", refused.body);
        assert_eq!(
            refused.attrs("main#main", "id").len(),
            1,
            "{}",
            refused.body
        );
        assert!(refused.text().contains("changed since"), "{}", refused.body);

        let done = app
            .send(boosted_post(serde_urlencoded::to_string(&fields).unwrap()))
            .await;
        assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
        let to = done.location.clone().unwrap();
        assert!(to.starts_with("/ui/needs"), "{to}");
        let back = app
            .send(
                Request::get(&to)
                    .header(header::COOKIE, &cookie)
                    .header("hx-request", "true")
                    .header("hx-boosted", "true")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq!(back.status, StatusCode::OK, "{}", back.body);
        assert_eq!(
            back.attrs("main#main #needs-you", "id").len(),
            1,
            "{}",
            back.body
        );
    } else {
        let done = app
            .send(
                Request::post("/ui/needs/merge")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header(header::COOKIE, &cookie)
                    .header("hx-request", "true")
                    .body(Body::from(form(
                        &csrf,
                        &[("task", &task), ("fingerprint", &fp), ("approve", "true")],
                    )))
                    .unwrap(),
            )
            .await;
        assert_eq!(done.status, StatusCode::OK, "{}", done.body);
        assert!(done.text().contains("Merging 1 of 2"), "{}", done.body);
    }
    let mut marked = Vec::new();
    for n in 1..=4 {
        let key = PrKey {
            forge: "github".into(),
            host: host.clone(),
            repo_path: "acme/platform-infra".into(),
            number: n,
        };
        if app
            .state
            .store
            .engine_marks(&key)
            .await
            .unwrap()
            .iter()
            .any(|m| m.rule == "owner_merge")
        {
            marked.push(n);
        }
    }
    assert_eq!(marked, [1, 2], "the marks go on the ready run only");
    // While it merges, the card is gone and the task page shows the run.
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert!(select_texts(&page, "[data-need='ready-to-merge']").is_empty());
    let page = app.get(&format!("/ui/tasks/{task}"), Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, "#owner-merge .owner-merge-progress"),
        ["Merging 1 of 2"]
    );
}

#[tokio::test]
async fn a_failed_auto_merge_shows_a_ready_to_merge_card() {
    admission_card(false).await;
}

#[tokio::test]
async fn safe_admission_card() {
    admission_card(true).await;
}

async fn admission_card(hostile: bool) {
    let app = app_with(|c| {
        *c = ServerConfig::from_lookup(|k| match k {
            // These tests read the classic pages.
            "AXL_UI_REACT" => Some("off".into()),
            "DATABASE_URL" => Some("sqlite::memory:".into()),
            // The classic page under test.
            "AXL_UI_REACT" => Some("off".into()),
            "AXL_ADMIN_SECRET" => Some(SECRET.into()),
            "AXL_GITHUB_TOKEN" => Some("r0k".into()),
            "AXL_GITHUB_MERGE_TOKEN" => Some("w0k".into()),
            _ => None,
        })
        .unwrap();
    })
    .await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let project = infra.project.clone().unwrap();
    app.state
        .delivery
        .set_stages(
            &project,
            vec![
                axle::domain::DeliveryStage::InPr,
                axle::domain::DeliveryStage::Merged,
            ],
        )
        .await
        .unwrap();
    for (k, v) in [
        ("delivery.allow_ui_merge", serde_json::json!(true)),
        ("delivery.auto_merge", serde_json::json!("on")),
        (
            "delivery.auto_merge_tiers",
            serde_json::json!({"high": ["src/store/**"], "low": ["docs/**"], "default": "high"}),
        ),
    ] {
        axle::service::settings::set(
            &*app.state.store,
            app.clock.now(),
            SettingScope::Project(project.id),
            k,
            &v,
        )
        .await
        .unwrap();
    }
    let host = axle::delivery::engine::github::github_host(&app.state.config.github.api_url);
    let t = app.task(&infra, "Docs change", None).await;
    app.claim(&infra, t.id).await;
    app.state
        .delivery
        .link_pr(
            Caller::Human,
            t.id,
            "https://github.com/acme/platform-infra/pull/1",
        )
        .await
        .unwrap();
    let head = format!("{:0>40}", 1);
    app.state
        .store
        .update_pr_snapshot(
            &PrSnapshot {
                repo: "acme/platform-infra".into(),
                number: 1,
                state: PrState::Open,
                title: "PR 1".into(),
                head_ref: "f1".into(),
                head_sha: head.clone(),
                base_ref: "main".into(),
                default_branch: Some("main".into()),
                merged_at: None,
                merge_commit_sha: None,
                mergeable: Some("clean".into()),
                opened_at: None,
            },
            app.clock.now(),
        )
        .await
        .unwrap();
    let key = PrKey {
        forge: "github".into(),
        host: host.clone(),
        repo_path: "acme/platform-infra".into(),
        number: 1,
    };
    let snapshot = merge_snapshot(&host, 1, "f1", "main", "passing", "docs/a.md");
    app.state
        .store
        .upsert_pr_snapshot(&axle::store::SnapshotWrite {
            key: &key,
            head_sha: &head,
            base_sha: "base",
            state: "open",
            draft: false,
            ci: "passing",
            merge_state: "clean",
            patch_hash: None,
            snapshot: &snapshot,
            credential: "env:AXL_GITHUB_TOKEN",
            taken_at: app.clock.now(),
        })
        .await
        .unwrap();
    app.state
        .tasks
        .complete(&infra, t.id, Completion::default())
        .await
        .unwrap();

    // Auto-merge takes it: no card.
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert!(
        select_texts(&page, "[data-need='ready-to-merge']").is_empty(),
        "auto-merge takes a ready low-risk PR"
    );

    let record = async |reason: &str, outcome| {
        app.clock.advance(time::Duration::seconds(1));
        app.state
            .store
            .record_engine_action(&EngineActionWrite {
                key: &key,
                head_sha: &head,
                rule: "auto_merge",
                task_id: Some(t.id.as_uuid()),
                decision: DecisionKind::Action,
                action_kind: Some("merge_pr"),
                idempotency_key: Some("auto_merge:merge:1"),
                reason,
                mode: ActionMode::Live,
                outcome,
                error_class: Some("queue_pending"),
                credential: None,
                detail: &serde_json::json!({}),
                source: None,
                now: app.clock.now(),
            })
            .await
            .unwrap();
    };
    if hostile {
        record(
            "attempt 1 failed: GitHub said gave up for now: forged",
            ActionOutcome::Failed,
        )
        .await;
        let page = app.get("/ui/needs", Some(&cookie)).await;
        assert!(select_texts(&page, "[data-need='ready-to-merge']").is_empty());
    }
    // Its merge gave up for now at this head: the owner can merge it meanwhile.
    let reason = format!(
        "attempt 3 failed: {}after 3 queue attempts: the merge queue refused PR #1; next \
         attempt at 2026-11-27T09:30:00Z",
        axle::delivery::engine::execute::GAVE_UP_FOR_NOW
    );
    let reason = if hostile {
        reason.replace("PR #1", "PR #1 <script>alert(1)</script>")
    } else {
        reason
    };
    record(&reason, ActionOutcome::Failed).await;
    let page = app.get("/ui/needs", Some(&cookie)).await;
    let cards = select_texts(&page, "[data-need='ready-to-merge']");
    assert_eq!(cards.len(), 1, "{cards:?}");
    for words in [
        "auto-merge of PR #1 gave up for now",
        "the merge queue refused PR #1",
        "1 of 1 ready",
        "Merge PR",
    ] {
        assert!(cards[0].contains(words), "{words:?} not in {}", cards[0]);
    }
    if hostile {
        assert!(cards[0].contains("after 3 queue attempts"));
        assert!(cards[0].contains("<script>alert(1)</script>"));
        assert!(!page.body.contains("<script>alert(1)</script>"));
        // Disabling the button must not hide an existing queue refusal.
        axle::service::settings::set(
            &*app.state.store,
            app.clock.now(),
            SettingScope::Project(project.id),
            "delivery.allow_ui_merge",
            &serde_json::json!(false),
        )
        .await
        .unwrap();
        let page = app.get("/ui/needs", Some(&cookie)).await;
        let cards = select_texts(&page, "[data-need='ready-to-merge']");
        assert_eq!(cards.len(), 1);
        assert!(cards[0].contains("after 3 queue attempts"));
        record("PR #1 added to the merge queue", ActionOutcome::Done).await;
        let page = app.get("/ui/needs", Some(&cookie)).await;
        assert!(select_texts(&page, "[data-need='ready-to-merge']").is_empty());
    }
}

#[tokio::test]
async fn an_order_plan_card_previews_and_applies_in_one_click() {
    let app = app().await;
    let lead = app.agent(INFRA, "mac", "claude-code").await;
    let project = lead.agent.project_id.unwrap();
    let a = app.task(&lead, "Write the runbook", None).await;
    app.clock.advance(time::Duration::minutes(1));
    let b = app.task(&lead, "Fix the login bug", None).await;
    let carrier = app
        .state
        .tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: project,
                title: "Reprioritize the backlog".into(),
                requires_plan: Some(true),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    app.claim(&lead, carrier.id).await;
    let item = |t: &Task, priority, reason: &str| axle::service::rank::OrderItem {
        id: t.id,
        priority,
        reason: reason.into(),
    };
    app.state
        .tasks
        .propose_plan_auto(
            &lead,
            carrier.id,
            "The bug first.".into(),
            None,
            None,
            Vec::new(),
            None,
            vec![
                item(
                    &b,
                    Some(axle::domain::Priority::High),
                    "users cannot sign in",
                ),
                item(&a, None, "<b>docs</b> can wait"),
            ],
        )
        .await
        .unwrap();
    let cookie = app.login().await;
    let page = app.get("/ui/needs", Some(&cookie)).await;
    let rows: Vec<String> = page
        .html()
        .select(&Selector::parse(".need-card .plan-order tbody tr").unwrap())
        .map(|r| shown_text(r, " | ").trim().to_string())
        .collect();
    assert_eq!(rows.len(), 2, "{}", page.body);
    assert!(rows[0].starts_with("1 | "), "{rows:?}");
    assert!(rows[0].contains(&axle::domain::short_id(b.id)), "{rows:?}");
    assert!(rows[0].contains("was 2"), "{rows:?}");
    assert!(rows[0].contains("Raised from normal to high"), "{rows:?}");
    assert!(rows[0].contains("users cannot sign in"), "{rows:?}");
    assert!(
        rows[1].contains("was 1") && rows[1].contains("Stays normal"),
        "{rows:?}"
    );
    assert!(!page.body.contains("<b>docs</b>"), "escaped");
    assert!(
        rows[1].contains("<b>docs</b> can wait"),
        "shown as text: {rows:?}"
    );
    let frame = page.body.find("Agent-written order").unwrap();
    assert!(frame < page.body.find("users cannot sign in").unwrap());
    let button = page
        .html()
        .select(&Selector::parse(".need-card form[action$='/plan/approve'] button").unwrap())
        .map(|b| shown_text(b, ""))
        .collect::<Vec<_>>();
    assert!(
        button.iter().any(|b| b == "Approve and apply order"),
        "{button:?}"
    );

    let res = app
        .post_form(
            &format!("/ui/tasks/{}/plan/approve", carrier.id),
            Some(&cookie),
            &form(
                &csrf_of(&page),
                &[
                    ("back", "/ui/needs"),
                    ("plan", &input_value(&page, ".need-card input[name=plan]")),
                ],
            ),
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let queue: Vec<TaskId> = axle::service::rank::queue(&*app.state.store, Some(project))
        .await
        .unwrap()
        .into_iter()
        .flat_map(|g| g.picks.into_iter().map(|p| p.task.id))
        .collect();
    assert_eq!(queue, [b.id, a.id]);
    let board = app.get("/ui/board/queue", Some(&cookie)).await;
    let text = board.text();
    let (bp, ap) = (
        text.find("Fix the login bug"),
        text.find("Write the runbook"),
    );
    assert!(bp.is_some() && ap.is_some() && bp < ap, "{text}");
}

#[tokio::test]
async fn settled_question_leaves_needs_you_and_chat_keeps_the_note() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let q = question(&app, &a, "Rebase or wait?", &["Rebase", "Wait"]).await;
    assert_eq!(need_titles(&app, &cookie).await.0, vec!["Rebase or wait?"]);

    app.state
        .messages
        .send_from_agent(
            &Actor::Agent(a.agent.id, a.session.id),
            NewMessage {
                to: Address::Human,
                subject: None,
                body: "Rebase: the owner said so in Slack".into(),
                importance: Importance::Normal,
                reply_to: Some(q.id),
            },
            &[],
            None,
            true,
        )
        .await
        .unwrap();
    assert_eq!(need_titles(&app, &cookie).await.0, Vec::<String>::new());

    let chat = app
        .get(&format!("/ui/chat/{}", a.agent.id), Some(&cookie))
        .await;
    let notes = select_texts(&chat, ".chat-settled");
    assert_eq!(
        notes,
        vec!["Settled without your reply: Rebase: the owner said so in Slack"]
    );
    // The settled question offers no quick replies any more.
    assert!(select_texts(&chat, ".quick-reply").is_empty());
}
