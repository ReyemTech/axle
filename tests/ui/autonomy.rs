//! Autonomy in the UI: the Projects panel, the kill switch, the board, card and top-bar
//! chips, the No progress card and the history lines.

use super::*;

use axle::clock::Clock;
use axle::domain::{Billing, TurnState, WakeChannel};
use axle::settings::SettingScope;
use axle::store::{
    AccountKey, LimitKind, LimitReport, LimitSource, LimitStop, LimitStopReport, LimitWindow,
    ModelFamily, NewUsage, Priced, Pricer, UsageBatch, UsageCounts,
};
use serde_json::json;

const WEB: &str = "github.com/acme/web";

/// The words the page shows (tips, shown on hover or focus, left out).
fn words(page: &Page) -> String {
    shown_text(page.html().root_element(), " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

async fn set_mode(app: &App, a: &Resolved, mode: &str) {
    axle::service::settings::set(
        &*app.state.store,
        app.clock.now(),
        SettingScope::Project(a.agent.project_id.unwrap()),
        "work.autonomy",
        &json!(mode),
    )
    .await
    .unwrap();
}

/// A Claude reading for `a`'s account: (window minutes, used percent); the five-hour window
/// resets in three hours, the weekly one on Tue 2026-12-01 09:00 UTC.
async fn reading(app: &App, a: &Resolved, windows: &[(i64, f64)]) {
    let now = app.clock.now();
    app.state
        .store
        .record_account_limits(&LimitReport {
            account_name: None,
            key: AccountKey {
                host: a.agent.host.clone(),
                harness: a.agent.harness.clone(),
                account_ref: "acct".into(),
            },
            source: LimitSource::ClaudeStatusline,
            plan: None,
            session: a.session.id,
            observed_at: now,
            received_at: now,
            windows: windows
                .iter()
                .map(|(minutes, used)| LimitWindow {
                    minutes: *minutes,
                    used_percent: *used,
                    resets_at: Some(if *minutes == 300 {
                        now + time::Duration::hours(3)
                    } else {
                        datetime!(2026-12-01 9:00 UTC)
                    }),
                })
                .collect(),
        })
        .await
        .unwrap();
}

struct Flat(i64);

impl Pricer for Flat {
    fn price(&self, _model: &str, _speed: Option<&str>, _counts: &UsageCounts) -> Option<Priced> {
        Some(Priced {
            cost_micros: self.0,
            price_ref: "test".into(),
        })
    }
}

/// One usage record of `a`, billed `billing`, priced at `cost` micro-dollars.
async fn usage(app: &App, a: &Resolved, billing: Billing, cost: i64) {
    let (token, _) = app.state.auth.create("usage").await.unwrap();
    let records = [NewUsage {
        key: format!("u-{}", a.session.id),
        model: "m".into(),
        counts: UsageCounts {
            input: 1,
            ..UsageCounts::default()
        },
        speed: None,
        billing,
        occurred_at: app.clock.now(),
        task: None,
    }];
    app.state
        .store
        .insert_usage(
            &UsageBatch {
                session: a.session.id,
                agent: &a.agent,
                token,
                parser: "test/1",
                harness_session_id: None,
                records: &records,
                now: app.clock.now(),
            },
            &Flat(cost),
        )
        .await
        .unwrap();
}

/// An agent on `mbp` holding a claimed task, idle for 16 minutes, with a reading under the
/// limit, in a project with autonomy `resume`.
async fn holding(app: &App, title: &str) -> (Resolved, Task) {
    let a = app.agent(WEB, "mbp", "claude-code").await;
    reading(app, &a, &[(300, 10.0), (10080, 10.0)]).await;
    let task = app.task(&a, title, None).await;
    app.claim(&a, task.id).await;
    app.state
        .store
        .report_turn(
            a.session.id,
            Some(TurnState::Idle),
            Some(WakeChannel::ClaudeSocket),
            app.clock.now() - time::Duration::minutes(16),
        )
        .await
        .unwrap();
    set_mode(app, &a, "resume").await;
    (a, task)
}

/// Keeps `a` live with a fresh reading, then runs one autonomy pass.
async fn pass(app: &App, a: &Resolved) -> axle::service::autonomy::TickReport {
    app.state
        .store
        .touch_heartbeat(a.session.id, app.clock.now())
        .await
        .unwrap();
    app.state
        .store
        .extend_session_leases(a.session.id, app.clock.now(), time::Duration::hours(4))
        .await
        .unwrap();
    reading(app, a, &[(300, 10.0), (10080, 10.0)]).await;
    app.state.autonomy.tick().await.unwrap()
}

/// Lets the agent take its turn (busy then idle), then advances `minutes`.
async fn turn(app: &App, a: &Resolved, minutes: i64) {
    for state in [TurnState::Busy, TurnState::Idle] {
        app.state
            .store
            .report_turn(
                a.session.id,
                Some(state),
                Some(WakeChannel::ClaudeSocket),
                app.clock.now(),
            )
            .await
            .unwrap();
    }
    app.clock.advance(time::Duration::minutes(minutes));
}

// ---------------------------------------------------------------- Projects panel

/// The page of `a`'s project, where its Autonomy section is.
async fn project_page(app: &App, cookie: &str, a: &Resolved) -> Page {
    let project = a.agent.project_id.unwrap();
    app.get(&format!("/ui/projects/{project}"), Some(cookie))
        .await
}

#[tokio::test]
async fn projects_panel_off() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB, "mbp", "claude-code").await;
    let page = project_page(&app, &cookie, &a).await;
    let text = words(&page);
    assert!(text.contains("Autonomy · off"), "{text}");
    assert!(
        select_texts(&page, ".autonomy-panel .autonomy-off").is_empty(),
        "no kill switch while off"
    );
}

#[tokio::test]
async fn projects_panel_shows_account_windows() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB, "mbp", "claude-code").await;
    reading(&app, &a, &[(300, 62.0), (10080, 81.0)]).await;
    set_mode(&app, &a, "pickup").await;
    let page = project_page(&app, &cookie, &a).await;
    let lines = select_texts(&page, ".autonomy-accounts li");
    assert_eq!(
        lines,
        vec!["Claude (mbp) 5h: 62% · week: 81% (resets Tue 09:00) — holding"]
    );
}

#[tokio::test]
async fn projects_panel_held_shows_reason_in_words() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB, "mbp", "claude-code").await;
    reading(&app, &a, &[(300, 62.0), (10080, 81.0)]).await;
    set_mode(&app, &a, "pickup").await;
    let page = project_page(&app, &cookie, &a).await;
    let summary = select_texts(&page, ".autonomy-panel .autonomy-summary");
    assert_eq!(summary, vec!["Autonomy · held: Claude week 81%"]);
    let chip = select_texts(
        &page,
        ".autonomy-panel .autonomy-summary [data-chip=autonomy-held]",
    );
    assert_eq!(chip, vec!["held: Claude week 81%"]);
    // Running reads as running (a later reading: readings only move forward).
    app.clock.advance(time::Duration::minutes(1));
    reading(&app, &a, &[(300, 12.0), (10080, 30.0)]).await;
    let page = project_page(&app, &cookie, &a).await;
    assert_eq!(
        select_texts(&page, ".autonomy-panel .autonomy-summary"),
        vec!["Autonomy · pick up · running"]
    );
}

#[tokio::test]
async fn projects_panel_no_reading_shows_install_hint() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB, "mbp", "claude-code").await;
    usage(&app, &a, Billing::Subscription, 0).await;
    set_mode(&app, &a, "resume").await;
    let page = project_page(&app, &cookie, &a).await;
    let text = words(&page);
    assert!(text.contains("axl install --statusline"), "{text}");
    assert!(text.contains("Autonomy · held: no limit reading"), "{text}");
}

#[tokio::test]
async fn projects_panel_api_budget_only_with_api_sessions() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB, "mbp", "claude-code").await;
    set_mode(&app, &a, "resume").await;
    let page = project_page(&app, &cookie, &a).await;
    assert!(!words(&page).contains("API budget"));
    usage(&app, &a, Billing::Api, 4_100_000).await;
    let page = project_page(&app, &cookie, &a).await;
    let text = words(&page);
    assert!(
        text.contains("API budget: $4.10 of $20.00 used today, $15.90 left"),
        "{text}"
    );
}

#[tokio::test]
async fn projects_panel_lists_nudging_and_recent_wakes() {
    let app = app().await;
    let cookie = app.login().await;
    let (a, task) = holding(&app, "Port the <b>fix</b>").await;
    assert_eq!(pass(&app, &a).await.nudged, 1);
    let page = project_page(&app, &cookie, &a).await;
    let nudging = select_texts(&page, ".autonomy-nudging li");
    assert_eq!(nudging.len(), 1, "{nudging:?}");
    assert!(nudging[0].contains("Port the <b>fix</b>"), "{nudging:?}");
    assert!(nudging[0].contains("nudge 1 of 3"), "{nudging:?}");
    let recent = select_texts(&page, ".autonomy-recent li");
    assert_eq!(recent.len(), 1, "{recent:?}");
    assert!(recent[0].contains("resume"), "{recent:?}");
    // Titles are escaped, never markup.
    assert!(!page.body.contains("<b>fix</b>"));
    assert!(page.body.contains(&format!("/ui/tasks/{}", task.id)));
}

// ---------------------------------------------------------------- kill switch

#[tokio::test]
async fn turn_off_requires_csrf() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB, "mbp", "claude-code").await;
    set_mode(&app, &a, "pickup").await;
    let project = a.agent.project_id.unwrap();
    let page = app
        .post_form(
            &format!("/ui/projects/{project}/autonomy/off"),
            Some(&cookie),
            "",
        )
        .await;
    assert_eq!(page.status, StatusCode::FORBIDDEN);
    let eff = axle::service::settings::effective(&*app.state.store, Some(project))
        .await
        .unwrap();
    assert_eq!(eff.autonomy().mode, "pickup");
}

#[tokio::test]
async fn turn_off_sets_project_setting_and_clears_reservations() {
    let app = app().await;
    let cookie = app.login().await;
    let (a, _task) = holding(&app, "Keep going").await;
    let other = app.agent(INFRA, "mbp", "codex").await;
    set_mode(&app, &other, "pickup").await;
    assert_eq!(pass(&app, &a).await.nudged, 1);
    let reserved = app.state.store.get_session(a.session.id).await.unwrap();
    assert!(
        reserved.unwrap().wake_until.is_some(),
        "the nudge reserved the session"
    );

    let project = a.agent.project_id.unwrap();
    let csrf = csrf_for(&app, &cookie).await;
    let page = app
        .post_form(
            &format!("/ui/projects/{project}/autonomy/off"),
            Some(&cookie),
            &form(&csrf, &[]),
        )
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert_eq!(
        page.location.as_deref(),
        Some(format!("/ui/projects/{project}#autonomy").as_str())
    );
    let mode = |p| {
        let app = &app;
        async move {
            axle::service::settings::effective(&*app.state.store, Some(p))
                .await
                .unwrap()
                .autonomy()
                .mode
                .to_string()
        }
    };
    assert_eq!(mode(project).await, "off");
    assert_eq!(
        mode(other.agent.project_id.unwrap()).await,
        "pickup",
        "other projects keep theirs"
    );
    let s = app
        .state
        .store
        .get_session(a.session.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(s.wake_until, None, "the autonomous reservation is cleared");
}

#[tokio::test]
async fn task_page_shows_and_cancels_its_limit_continuation() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB, "mbp", "claude-code").await;
    let task = app.task(&a, "Continue after reset", None).await;
    app.claim(&a, task.id).await;
    let reset = app.clock.now() + time::Duration::hours(2);
    app.state
        .store
        .record_limit_stop(&LimitStopReport {
            account_name: None,
            id: "ui-stop".into(),
            chain_id: "ui-chain".into(),
            key: AccountKey {
                host: a.agent.host.clone(),
                harness: a.agent.harness.clone(),
                account_ref: "default".into(),
            },
            session: a.session.id,
            stop: LimitStop {
                kind: LimitKind::ModelWeekly,
                model: Some(ModelFamily::Opus),
                resets_at: Some(reset),
            },
            observed_at: app.clock.now(),
            cooldown_until: reset,
            continue_at: Some(reset),
            chain_count: 1,
        })
        .await
        .unwrap();

    let page = app
        .get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
        .await;
    assert!(
        page.text().contains("Waiting: continues at"),
        "{}",
        page.body
    );
    assert!(page.text().contains("Cancel continuation"), "{}", page.body);
    let denied = app
        .post_form(
            &format!("/ui/tasks/{}/limit-continue/cancel", task.id),
            Some(&cookie),
            "wait_id=ui-stop",
        )
        .await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN);
    let csrf = csrf_for(&app, &cookie).await;
    let cancelled = app
        .post_form(
            &format!("/ui/tasks/{}/limit-continue/cancel", task.id),
            Some(&cookie),
            &form(&csrf, &[("wait_id", "ui-stop")]),
        )
        .await;
    assert_eq!(
        cancelled.status,
        StatusCode::SEE_OTHER,
        "{}",
        cancelled.body
    );
    let waits = app
        .state
        .store
        .limit_waits_for_session(a.session.id)
        .await
        .unwrap();
    assert!(waits[0].cancelled_at.is_some());
}

// ---------------------------------------------------------------- board, card, pulse

#[tokio::test]
async fn board_chip_for_filtered_project() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB, "mbp", "claude-code").await;
    reading(&app, &a, &[(300, 62.0), (10080, 71.0)]).await;
    set_mode(&app, &a, "pickup").await;
    let project = a.agent.project_id.unwrap();
    let page = app
        .get(&format!("/ui/board?project={project}"), Some(&cookie))
        .await;
    assert_eq!(
        select_texts(&page, ".board-bar .autonomy-chip"),
        vec!["Autonomy: pick up · Claude 5h 62% · week 71%"]
    );
}

#[tokio::test]
async fn board_chip_held_names_the_window() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB, "mbp", "claude-code").await;
    reading(&app, &a, &[(300, 62.0), (10080, 81.0)]).await;
    set_mode(&app, &a, "pickup").await;
    let project = a.agent.project_id.unwrap();
    let page = app
        .get(&format!("/ui/board?project={project}"), Some(&cookie))
        .await;
    assert_eq!(
        select_texts(&page, ".board-bar .autonomy-chip"),
        vec!["Autonomy held · Claude week 81%"]
    );
    // Twenty minutes later the reading is stale.
    app.clock.advance(time::Duration::minutes(20));
    app.state
        .store
        .touch_heartbeat(a.session.id, app.clock.now())
        .await
        .unwrap();
    let page = app
        .get(&format!("/ui/board?project={project}"), Some(&cookie))
        .await;
    assert_eq!(
        select_texts(&page, ".board-bar .autonomy-chip"),
        vec!["Autonomy held · no limit reading"]
    );
}

#[tokio::test]
async fn board_chip_all_projects() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB, "mbp", "claude-code").await;
    let b = app.agent(INFRA, "mbp", "claude-code").await;
    app.agent("github.com/acme/quiet", "mbp", "claude-code")
        .await;
    reading(&app, &a, &[(300, 62.0), (10080, 81.0)]).await;
    set_mode(&app, &a, "pickup").await;
    set_mode(&app, &b, "resume").await;
    let page = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, ".board-bar .autonomy-chip"),
        vec!["Autonomy on in 2 projects · 2 held"]
    );
}

#[tokio::test]
async fn card_shows_nudge_chip_with_words() {
    let app = app().await;
    let cookie = app.login().await;
    let (a, task) = holding(&app, "Keep going").await;
    assert_eq!(pass(&app, &a).await.nudged, 1);
    let page = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, &format!("#task-{} [data-chip=nudge]", task.id)),
        vec!["nudge 1 of 3"]
    );
}

#[tokio::test]
async fn pulse_shows_autonomy_held_only_when_held() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB, "mbp", "claude-code").await;
    reading(&app, &a, &[(300, 12.0), (10080, 30.0)]).await;
    set_mode(&app, &a, "pickup").await;
    let held = |page: &Page| {
        select_texts(page, "#pulse .pulse-item")
            .iter()
            .any(|t| t.contains("autonomy held"))
    };
    let page = app.get("/ui/board", Some(&cookie)).await;
    assert!(!held(&page));
    app.clock.advance(time::Duration::minutes(1));
    reading(&app, &a, &[(300, 12.0), (10080, 90.0)]).await;
    // A reading publishes no event: the worker's next pass publishes the snapshot.
    app.state.autonomy.publish().await.unwrap();
    let page = app.get("/ui/board", Some(&cookie)).await;
    assert!(
        held(&page),
        "{:?}",
        select_texts(&page, "#pulse .pulse-item")
    );
}

#[tokio::test]
async fn key_explains_autonomy_chips() {
    let app = app().await;
    let cookie = app.login().await;
    app.agent(WEB, "mbp", "claude-code").await;
    let page = app.get("/ui/board", Some(&cookie)).await;
    let key = words(&page);
    assert!(key.contains("nudge 2 of 3"), "{key}");
    assert!(key.contains("Autonomy held"), "{key}");
}

// ---------------------------------------------------------------- No progress, history

/// A custom lifecycle policy that blocks the task once K nudges went unanswered, as the
/// built-in policy did before it learned to keep nudging.
struct StopAtK;

impl axle::embed::policy::LifecyclePolicy for StopAtK {
    fn resume(
        &self,
        ctx: &axle::embed::policy::PolicyCtx,
        input: &axle::embed::policy::ResumeInput,
    ) -> axle::embed::policy::ResumeAction {
        use axle::embed::policy::{BuiltinPolicy, ResumeAction};
        match BuiltinPolicy.resume(ctx, input) {
            ResumeAction::Nudge(n) if n > input.max_nudges => ResumeAction::Stop,
            other => other,
        }
    }
}

/// Nudges the held task three times with no progress, so the fourth pass blocks it (under a
/// custom policy: the built-in one never blocks).
async fn stopped(app: &App) -> (Resolved, Task) {
    app.state.lifecycle.set_policy(std::sync::Arc::new(StopAtK));
    let (a, task) = holding(app, "Keep going").await;
    for _ in 0..3 {
        assert_eq!(pass(app, &a).await.nudged, 1);
        turn(app, &a, 8 * 60).await;
    }
    assert_eq!(pass(app, &a).await.blocked, 1);
    (a, task)
}

#[tokio::test]
async fn no_progress_card_replaces_blocked_card() {
    let app = app().await;
    let (a, task) = stopped(&app).await;
    app.state
        .tasks
        .block_with(
            &a,
            task.id,
            BlockInput {
                reason: Some("Waiting for a decision".into()),
                waiting_on: Some(WaitingOn::Human),
                ask: Some("Which channel should I prepare?".into()),
                options: Some(vec!["Stable".into(), "Preview".into()]),
                ..BlockInput::default()
            },
        )
        .await
        .unwrap();
    // (The pass took hours: sign in afterwards.)
    let cookie = app.login().await;
    let t = app.state.store.get_task(task.id).await.unwrap().unwrap();
    assert_eq!(t.status, TaskStatus::Blocked, "{:?}", t.block);
    assert!(
        t.block
            .as_ref()
            .is_some_and(|b| b.waiting_on == Some(WaitingOn::Human)),
        "{:?}",
        t.block
    );
    let board = app.get("/ui/needs", Some(&cookie)).await;
    let kinds: Vec<String> = board
        .html()
        .select(&Selector::parse("#needs-you .need-card").unwrap())
        .map(|c| c.value().attr("data-need").unwrap().to_string())
        .collect();
    assert_eq!(kinds, vec!["no-progress"], "{kinds:?}");
    let text = select_texts(&board, "#needs-you .need-card").join(" ");
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(text.contains("No progress"), "{text}");
    assert!(
        text.contains("Axle nudged this task 3 times since"),
        "{text}"
    );
    assert!(
        text.contains(
            "with no status change, declared paths or push to its PR. Autonomy stopped for this task."
        ),
        "{text}"
    );
    assert!(text.contains("Which channel should I prepare?"), "{text}");
    assert!(text.contains("Answer and resume the agent"), "{text}");
    // Its actions: reply in the thread, release, turn autonomy off.
    let actions: Vec<String> = board
        .html()
        .select(&Selector::parse("#needs-you .need-card form").unwrap())
        .map(|f| f.value().attr("action").unwrap().to_string())
        .collect();
    let project = task.project_id;
    assert!(
        actions.contains(&format!("/ui/tasks/{}/post", task.id)),
        "{actions:?}"
    );
    assert!(
        actions.contains(&format!("/ui/tasks/{}/answer", task.id)),
        "{actions:?}"
    );
    assert!(
        actions.contains(&format!("/ui/tasks/{}/force-release", task.id)),
        "{actions:?}"
    );
    assert!(
        actions.contains(&format!("/ui/projects/{project}/autonomy/off")),
        "{actions:?}"
    );
}

#[tokio::test]
async fn history_lines_for_autonomy() {
    let app = app().await;
    let (_a, task) = stopped(&app).await;
    // (The pass took hours: sign in afterwards.)
    let cookie = app.login().await;
    let page = app
        .get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
        .await;
    let text = words(&page);
    assert!(
        text.contains("Autonomy nudge 1 of 3: Axle started this turn because the agent was idle 15 minutes holding this task"),
        "{text}"
    );
    assert!(
        text.contains("Axle blocked this task: no progress after 3 nudges"),
        "{text}"
    );
}

/// Newer autonomous wakes in other projects do not push a project's own off its panel.
#[tokio::test]
async fn recent_wakes_survive_other_projects_traffic() {
    use axle::domain::{WakeAttempt, WakeKind, WakeOutcome, WakeTrigger};
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB, "mbp", "claude-code").await;
    let b = app.agent(INFRA, "mbp", "claude-code").await;
    set_mode(&app, &a, "pickup").await;
    let mine = app.task(&a, "Mine", None).await;
    let theirs = app.task(&b, "Theirs", None).await;
    let wake = |task: TaskId, at| WakeAttempt {
        id: uuid::Uuid::now_v7(),
        kind: WakeKind::Wake,
        trigger: WakeTrigger::AutonomyPickup,
        task_id: Some(task),
        session_id: Some(a.session.id),
        from_agent_id: None,
        runner_id: None,
        run_id: None,
        outcome: WakeOutcome::Sent,
        detail: None,
        pr_url: None,
        at,
    };
    let t0 = app.clock.now();
    app.state
        .store
        .insert_wake_attempt(&wake(mine.id, t0))
        .await
        .unwrap();
    for i in 1..=150 {
        app.state
            .store
            .insert_wake_attempt(&wake(theirs.id, t0 + time::Duration::seconds(i)))
            .await
            .unwrap();
    }
    let page = project_page(&app, &cookie, &a).await;
    let panel = format!(
        "#autonomy-{} .autonomy-recent li",
        a.agent.project_id.unwrap()
    );
    let recent = select_texts(&page, &panel);
    assert_eq!(recent.len(), 1, "{recent:?}");
    assert!(recent[0].contains("Mine"), "{recent:?}");
}

/// The Projects panel and the board chip refresh in place: each names its fragment URL, and
/// the fragment reflects the state now.
#[tokio::test]
async fn panel_and_board_chip_refresh_in_place() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB, "mbp", "claude-code").await;
    reading(&app, &a, &[(300, 12.0), (10080, 30.0)]).await;
    set_mode(&app, &a, "pickup").await;
    let project = a.agent.project_id.unwrap();

    let page = project_page(&app, &cookie, &a).await;
    let panel = format!("#autonomy-{project}");
    let sel = Selector::parse(&panel).unwrap();
    let html = page.html();
    let el = html.select(&sel).next().unwrap();
    let url = format!("/ui/projects/{project}/autonomy");
    assert_eq!(el.value().attr("hx-get"), Some(url.as_str()));
    assert_eq!(el.value().attr("hx-swap"), Some("innerHTML"));

    let board = app
        .get(&format!("/ui/board?project={project}"), Some(&cookie))
        .await;
    let chip_url = format!("/ui/board/autonomy?project={project}");
    assert_eq!(
        href_attr(&board, ".board-bar #autonomy-chip", "hx-get"),
        chip_url
    );

    // Later the week window is at 90%: both fragments say held.
    app.clock.advance(time::Duration::minutes(1));
    reading(&app, &a, &[(300, 12.0), (10080, 90.0)]).await;
    // A reading publishes no event: the worker's next pass publishes the snapshot.
    app.state.autonomy.publish().await.unwrap();
    let frag = app.get(&url, Some(&cookie)).await;
    assert_eq!(frag.status, StatusCode::OK, "{}", frag.body);
    assert_eq!(
        select_texts(&frag, ".autonomy-summary"),
        vec!["Autonomy · held: Claude week 90%"]
    );
    assert!(words(&frag).contains("Turn autonomy off"));
    let chip = app.get(&chip_url, Some(&cookie)).await;
    assert_eq!(
        select_texts(&chip, ".autonomy-chip"),
        vec!["Autonomy held · Claude week 90%"]
    );
}

fn href_attr(page: &Page, css: &str, attr: &str) -> String {
    let sel = Selector::parse(css).unwrap();
    page.html()
        .select(&sel)
        .next()
        .unwrap_or_else(|| panic!("no element matches {css}"))
        .value()
        .attr(attr)
        .unwrap()
        .to_string()
}

/// The kill switch never clears a reservation a newer, non-autonomous wake made after it
/// read the session.
#[tokio::test]
async fn expire_leaves_a_newer_reservation_alone() {
    use axle::domain::{WakeAttempt, WakeKind, WakeOutcome, WakeTrigger};
    use axle::store::Reservation;
    let app = app().await;
    let (a, task) = holding(&app, "Keep going").await;
    assert_eq!(pass(&app, &a).await.nudged, 1);
    let s = app
        .state
        .store
        .get_session(a.session.id)
        .await
        .unwrap()
        .unwrap();
    let stale = app
        .state
        .store
        .last_wake_sent(a.session.id)
        .await
        .unwrap()
        .unwrap();
    let until = s.wake_until.unwrap();
    // The autonomous wake's reservation goes (the claim), and a human post wakes anew.
    app.state
        .store
        .clear_session_reservation(a.session.id, None)
        .await
        .unwrap();
    app.clock.advance(time::Duration::seconds(5));
    let now = app.clock.now();
    assert!(
        app.state
            .store
            .reserve_session(&Reservation {
                session: a.session.id,
                task: None,
                now,
                until: now + time::Duration::minutes(2),
                live_since: now - time::Duration::minutes(5),
                idle_before: now,
                new_job: false,
                claim_cap: 1,
                allow_unsanctioned: false,
            })
            .await
            .unwrap()
    );
    app.state
        .store
        .insert_wake_attempt(&WakeAttempt {
            id: uuid::Uuid::now_v7(),
            kind: WakeKind::Wake,
            trigger: WakeTrigger::HumanPost,
            task_id: Some(task.id),
            session_id: Some(a.session.id),
            from_agent_id: None,
            runner_id: None,
            run_id: None,
            outcome: WakeOutcome::Sent,
            detail: None,
            pr_url: None,
            at: now,
        })
        .await
        .unwrap();
    let cleared = app
        .state
        .wake
        .expire_reservation(a.session.id, stale.id, until, None, task.id)
        .await
        .unwrap();
    assert!(!cleared, "the newer reservation is not the autonomous one");
    let s = app
        .state
        .store
        .get_session(a.session.id)
        .await
        .unwrap()
        .unwrap();
    assert!(s.wake_until.is_some(), "the human post's reservation stays");
}

/// A planning task autonomy stopped nudging (it is not blocked: no plan yet) shows as No
/// progress too, with the same actions.
#[tokio::test]
async fn planning_stop_shows_card() {
    let app = app().await;
    let a = app.agent(WEB, "mbp", "claude-code").await;
    reading(&app, &a, &[(300, 10.0), (10080, 10.0)]).await;
    let task = app
        .state
        .tasks
        .create(
            Caller::Agent(&a),
            NewTask {
                project_id: a.agent.project_id.unwrap(),
                title: "Plan the move".into(),
                body: "body".into(),
                requires_plan: Some(true),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    app.claim(&a, task.id).await;
    assert_eq!(
        app.state
            .store
            .get_task(task.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        TaskStatus::Planning
    );
    app.state
        .store
        .report_turn(
            a.session.id,
            Some(TurnState::Idle),
            Some(WakeChannel::ClaudeSocket),
            app.clock.now() - time::Duration::minutes(16),
        )
        .await
        .unwrap();
    set_mode(&app, &a, "resume").await;
    for _ in 0..3 {
        assert_eq!(pass(&app, &a).await.nudged, 1);
        turn(&app, &a, 8 * 60).await;
    }
    app.state.autonomy.publish().await.unwrap();
    let cookie = app.login().await;
    let board = app.get("/ui/needs", Some(&cookie)).await;
    let kinds: Vec<String> = board
        .html()
        .select(&Selector::parse("#needs-you .need-card").unwrap())
        .map(|c| c.value().attr("data-need").unwrap().to_string())
        .collect();
    assert_eq!(kinds, vec!["no-progress"], "{kinds:?}");
    let text = words(&board);
    assert!(text.contains("Axle nudged this task 3 times"), "{text}");
    assert!(text.contains("Autonomy keeps nudging it"), "{text}");
    // Flagged, not stopped: the next pass nudges it again, and it stays planning.
    let next = pass(&app, &a).await;
    assert_eq!((next.nudged, next.blocked), (1, 0));
    let actions: Vec<String> = board
        .html()
        .select(&Selector::parse("#needs-you .need-card form").unwrap())
        .map(|f| f.value().attr("action").unwrap().to_string())
        .collect();
    assert!(
        actions.contains(&format!("/ui/tasks/{}/post", task.id)),
        "{actions:?}"
    );
    assert!(
        actions.contains(&format!("/ui/tasks/{}/force-release", task.id)),
        "{actions:?}"
    );
}

/// A parent autonomy stopped leaves Needs you once its last child closes: the block lifts
/// and the parent moves on (to review here).
#[tokio::test]
async fn no_progress_card_leaves_when_the_children_finish() {
    let app = app().await;
    let (a, parent) = holding(&app, "Wrap the subtasks").await;
    // The creator is the subtask's last-ranked new-task recipient: announcing it would
    // reserve `a`, which is not what this test is about.
    axle::service::settings::set(
        &*app.state.store,
        app.clock.now(),
        SettingScope::Project(a.agent.project_id.unwrap()),
        "work.wake_on_new_task",
        &json!(false),
    )
    .await
    .unwrap();
    let child = app.task(&a, "the subtask", Some(parent.id)).await;
    // Stopped while its subtask sat open; then the subtask is taken on.
    let p = app.state.store.get_task(parent.id).await.unwrap().unwrap();
    app.state
        .tasks
        .block_for_autonomy(parent.id, a.session.id, p.version, 3, app.clock.now())
        .await
        .unwrap()
        .expect("autonomy blocks it");
    app.claim(&a, child.id).await;
    let cookie = app.login().await;
    let needs = |board: &Page| -> Vec<String> {
        board
            .html()
            .select(&Selector::parse("#needs-you .need-card").unwrap())
            .map(|c| c.value().attr("data-need").unwrap().to_string())
            .collect()
    };
    let board = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(needs(&board), vec!["no-progress"]);

    app.complete(&a, child.id).await;
    let p = app.state.store.get_task(parent.id).await.unwrap().unwrap();
    assert_eq!(p.status, TaskStatus::Review, "{:?}", p.block);
    let board = app.get("/ui/needs", Some(&cookie)).await;
    assert!(
        !needs(&board).contains(&"no-progress".to_string()),
        "{:?}",
        needs(&board)
    );
}

/// The No progress flag stays while the owner works: it is about unanswered nudges, not
/// about the turn in progress.
#[tokio::test]
async fn no_progress_flag_stays_while_the_owner_works() {
    let app = app().await;
    let a = app.agent(WEB, "mbp", "claude-code").await;
    reading(&app, &a, &[(300, 10.0), (10080, 10.0)]).await;
    let task = app
        .state
        .tasks
        .create(
            Caller::Agent(&a),
            NewTask {
                project_id: a.agent.project_id.unwrap(),
                title: "Plan the move".into(),
                body: "body".into(),
                requires_plan: Some(true),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    app.claim(&a, task.id).await;
    app.state
        .store
        .report_turn(
            a.session.id,
            Some(TurnState::Idle),
            Some(WakeChannel::ClaudeSocket),
            app.clock.now() - time::Duration::minutes(16),
        )
        .await
        .unwrap();
    set_mode(&app, &a, "resume").await;
    for _ in 0..3 {
        assert_eq!(pass(&app, &a).await.nudged, 1);
        turn(&app, &a, 8 * 60).await;
    }
    // A long turn starts.
    app.state
        .store
        .report_turn(
            a.session.id,
            Some(TurnState::Busy),
            Some(WakeChannel::ClaudeSocket),
            app.clock.now(),
        )
        .await
        .unwrap();
    keep_alive(&app, &a).await;
    app.state.autonomy.publish().await.unwrap();
    let cookie = app.login().await;
    let board = app.get("/ui/needs", Some(&cookie)).await;
    let kinds: Vec<String> = board
        .html()
        .select(&Selector::parse("#needs-you .need-card").unwrap())
        .map(|c| c.value().attr("data-need").unwrap().to_string())
        .collect();
    assert_eq!(kinds, vec!["no-progress"]);
    assert!(words(&board).contains(&task.title));
}

/// Keeps `a` live and its leases running, without a pass.
async fn keep_alive(app: &App, a: &Resolved) {
    app.state
        .store
        .touch_heartbeat(a.session.id, app.clock.now())
        .await
        .unwrap();
    app.state
        .store
        .extend_session_leases(a.session.id, app.clock.now(), time::Duration::hours(4))
        .await
        .unwrap();
}

/// A task homed in A and shared into B carries A's nudge count and threshold everywhere,
/// once, and no chip once A turns autonomy off, whatever B's settings.
#[tokio::test]
async fn shared_task_nudge_chip_follows_its_home_project() {
    let app = app().await;
    let cookie = app.login().await;
    let b = app.agent(INFRA, "mini", "claude-code").await;
    let pb = b.agent.project_id.unwrap();
    let a = app.agent(WEB, "mbp", "claude-code").await;
    reading(&app, &a, &[(300, 10.0), (10080, 10.0)]).await;
    let task = app
        .state
        .tasks
        .create(
            Caller::Agent(&a),
            NewTask {
                project_id: a.agent.project_id.unwrap(),
                title: "Shared work".into(),
                body: "body".into(),
                extra_projects: vec![pb],
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    app.claim(&a, task.id).await;
    app.state
        .store
        .report_turn(
            a.session.id,
            Some(TurnState::Idle),
            Some(WakeChannel::ClaudeSocket),
            app.clock.now() - time::Duration::minutes(16),
        )
        .await
        .unwrap();
    set_mode(&app, &a, "resume").await;
    set_mode(&app, &b, "resume").await;
    axle::service::settings::set(
        &*app.state.store,
        app.clock.now(),
        SettingScope::Project(pb),
        "work.autonomy_max_nudges",
        &json!(10),
    )
    .await
    .unwrap();
    assert_eq!(pass(&app, &a).await.nudged, 1);
    let chip = format!("#task-{} [data-chip=nudge]", task.id);
    for path in ["/ui/board".to_string(), format!("/ui/board?project={pb}")] {
        let page = app.get(&path, Some(&cookie)).await;
        assert_eq!(select_texts(&page, &chip), vec!["nudge 1 of 3"], "{path}");
    }
    // A turns autonomy off: no chip, even on B's board where autonomy is on. (Set in the
    // store here; a save through the UI publishes the snapshot itself.)
    set_mode(&app, &a, "off").await;
    app.state.autonomy.publish().await.unwrap();
    for path in ["/ui/board".to_string(), format!("/ui/board?project={pb}")] {
        let page = app.get(&path, Some(&cookie)).await;
        assert!(select_texts(&page, &chip).is_empty(), "{path}");
    }
}

// ---------------------------------------------------------------- published snapshot

/// The board reads autonomy's published snapshot: a change that publishes nothing (a new
/// limit reading) shows once the snapshot is stale (two passes missed), and a snapshot
/// older than 45 seconds says when it was computed.
#[tokio::test]
async fn board_chip_reads_the_snapshot_until_it_is_stale() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB, "mbp", "claude-code").await;
    reading(&app, &a, &[(300, 12.0), (10080, 30.0)]).await;
    set_mode(&app, &a, "pickup").await;
    let project = a.agent.project_id.unwrap();
    let chip_url = format!("/ui/board/autonomy?project={project}");
    let chip = app.get(&chip_url, Some(&cookie)).await;
    assert_eq!(
        select_texts(&chip, ".autonomy-chip"),
        vec!["Autonomy: pick up · Claude 5h 12% · week 30%"]
    );
    assert!(select_texts(&chip, ".autonomy-as-of").is_empty());
    // The week window jumps to 90%; nothing publishes, so the snapshot stands.
    reading(&app, &a, &[(300, 12.0), (10080, 90.0)]).await;
    app.clock.advance(time::Duration::seconds(50));
    let chip = app.get(&chip_url, Some(&cookie)).await;
    assert_eq!(
        select_texts(&chip, ".autonomy-chip"),
        vec!["Autonomy: pick up · Claude 5h 12% · week 30%"]
    );
    let as_of = select_texts(&chip, ".autonomy-as-of");
    assert_eq!(as_of.len(), 1, "{}", chip.body);
    assert!(as_of[0].starts_with("as of "), "{as_of:?}");
    // Past 60 seconds it is stale: the request computes (and publishes) a new one.
    app.clock.advance(time::Duration::seconds(11));
    reading(&app, &a, &[(300, 12.0), (10080, 90.0)]).await;
    let chip = app.get(&chip_url, Some(&cookie)).await;
    assert_eq!(
        select_texts(&chip, ".autonomy-chip"),
        vec!["Autonomy held · Claude week 90%"]
    );
    assert!(select_texts(&chip, ".autonomy-as-of").is_empty());
}

/// Pausing wake-ups (an owner action) shows on the board chip at once: the action publishes
/// the snapshot again before it answers, and so does resuming.
#[tokio::test]
async fn wake_pause_shows_on_the_chip_at_once() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB, "mbp", "claude-code").await;
    reading(&app, &a, &[(300, 12.0), (10080, 30.0)]).await;
    set_mode(&app, &a, "pickup").await;
    let project = a.agent.project_id.unwrap();
    let board_url = format!("/ui/board?project={project}");
    let board = app.get(&board_url, Some(&cookie)).await;
    assert_eq!(
        select_texts(&board, ".board-bar .autonomy-chip"),
        vec!["Autonomy: pick up · Claude 5h 12% · week 30%"]
    );
    for (pause, want) in [
        ("on", "Autonomy held · wake-ups paused"),
        ("off", "Autonomy: pick up · Claude 5h 12% · week 30%"),
    ] {
        let csrf = csrf_of(&board);
        let (res, _) = super::nav::post_cookies(
            &app,
            "/ui/settings/wake-pause",
            &cookie,
            &form(&csrf, &[("pause", pause)]),
            "http://localhost/ui/board",
        )
        .await;
        assert_eq!(res.location.as_deref(), Some("/ui/board"));
        let board = app.get(&board_url, Some(&cookie)).await;
        assert_eq!(
            select_texts(&board, ".board-bar .autonomy-chip"),
            vec![want],
            "pause={pause}"
        );
    }
}

// ---------------------------------------------------------------- Waiting on agents

#[tokio::test]
async fn waiting_on_agents_entry_and_wake_now() {
    let app = app().await;
    let a = app.agent(WEB, "mbp", "claude-code").await;
    let task = app.task(&a, "Sits behind the usage cap", None).await;
    set_mode(&app, &a, "pickup").await;
    // It has sat the idle minutes; the only agent is idle but its account is at 90%.
    app.clock.advance(time::Duration::minutes(20));
    app.state
        .store
        .report_turn(
            a.session.id,
            Some(TurnState::Idle),
            Some(WakeChannel::ClaudeSocket),
            app.clock.now() - time::Duration::minutes(16),
        )
        .await
        .unwrap();
    app.state
        .store
        .touch_heartbeat(a.session.id, app.clock.now())
        .await
        .unwrap();
    reading(&app, &a, &[(300, 90.0)]).await;
    assert_eq!(app.state.autonomy.tick().await.unwrap().routed, 0);
    let cookie = app.login().await;
    let page = app.get("/ui/needs", Some(&cookie)).await;
    let cards: Vec<String> =
        select_texts(&page, "#needs-you .need-card[data-need=waiting-on-agents]")
            .iter()
            .map(|t| t.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect();
    assert_eq!(cards.len(), 1, "{}", words(&page));
    assert!(cards[0].contains("Waiting on agents"), "{}", cards[0]);
    assert!(
        cards[0].contains("1 task waiting on agents"),
        "{}",
        cards[0]
    );
    assert!(
        cards[0].contains("Why no wake: Usage cap until"),
        "{}",
        cards[0]
    );
    assert!(cards[0].contains("Usage cap until "), "{}", cards[0]);
    // Wake now: a labelled button in a form (keyboard reachable), with its CSRF token.
    let project = a.agent.project_id.unwrap();
    let action = format!("/ui/projects/{project}/autonomy/wake-now");
    let buttons = select_texts(
        &page,
        &format!("#needs-you .need-card form[action=\"{action}\"] button[type=submit]"),
    );
    assert_eq!(buttons, vec!["Wake now"]);
    let refused = app.post_form(&action, Some(&cookie), "").await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    let csrf = csrf_for(&app, &cookie).await;
    let done = app
        .post_form(
            &action,
            Some(&cookie),
            &form(&csrf, &[("back", "/ui/needs")]),
        )
        .await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    let s = app
        .state
        .store
        .get_session(a.session.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        s.wake_task_id,
        Some(task.id),
        "Wake now routed it past the cap"
    );
    let routed = app
        .state
        .store
        .task_events(task.id)
        .await
        .unwrap()
        .into_iter()
        .rev()
        .find(|e| e.kind == axle::domain::TaskEventKind::Routed)
        .and_then(|e| e.note);
    assert_eq!(routed.as_deref(), Some("Picked: Wake now, oldest open"));
}

/// The hidden fields of the `n`th form in the "Autonomy off" banner, as `(name, value)`.
fn notice_form(page: &Page, n: usize) -> Vec<(String, String)> {
    let forms = Selector::parse(".autonomy-notice form").unwrap();
    let inputs = Selector::parse("input").unwrap();
    let html = page.html();
    let form = html.select(&forms).nth(n).expect("notice form");
    assert_eq!(form.value().attr("hx-post"), Some("/ui/settings/set"));
    form.select(&inputs)
        .map(|i| {
            let v = i.value();
            (
                v.attr("name").unwrap().to_string(),
                v.attr("value").unwrap().to_string(),
            )
        })
        .collect()
}

fn field<'a>(fields: &'a [(String, String)], name: &str) -> &'a str {
    &fields.iter().find(|(n, _)| n == name).unwrap().1
}

async fn project_named(app: &App, a: &Resolved) -> (axle::domain::ProjectId, String) {
    let id = a.agent.project_id.unwrap();
    let p = app.state.store.get_project(id).await.unwrap().unwrap();
    (id, p.display_name)
}

#[tokio::test]
async fn the_shell_shows_autonomy_off_with_one_click_enable() {
    let app = app().await;
    let cookie = app.login().await;
    let home = app.get("/ui/", Some(&cookie)).await;
    assert_eq!(
        home.attrs("#autonomy-notice", "hx-get"),
        ["/ui/autonomy/notice"]
    );

    // All projects, defaults off: one button, for your defaults.
    let page = app.get("/ui/autonomy/notice", Some(&cookie)).await;
    assert_eq!(
        words(&page),
        "Autonomy off: Autonomy is off in your defaults: agents are not woken to keep working. \
         Enable for all projects"
    );
    let all = notice_form(&page, 0);
    assert_eq!(field(&all, "scope"), "user");
    assert_eq!(field(&all, "key"), "work.autonomy");
    assert_eq!(field(&all, "work.autonomy:value"), "chain");
    assert!(!field(&all, "csrf").is_empty());

    let a = app.agent(WEB, "mbp", "claude-code").await;
    set_mode(&app, &a, "resume").await;
    app.state.autonomy.publish().await.unwrap();
    let page = app.get("/ui/autonomy/notice", Some(&cookie)).await;
    assert!(
        words(&page).contains("On in 1 project by override."),
        "{}",
        page.body
    );

    // A project that inherits off: both buttons; this project's sets its own override.
    let other = app.agent("github.com/acme/api", "mbp", "claude-code").await;
    let (id, name) = project_named(&app, &other).await;
    let scoped = super::options::scoped(&app, &cookie, id).await;
    let page = app.get("/ui/autonomy/notice", Some(&scoped)).await;
    assert_eq!(
        words(&page),
        format!(
            "Autonomy off: Autonomy is off for {name} (from your defaults): agents are not woken \
             to keep working. Enable for this project Enable for all projects"
        )
    );
    let this = notice_form(&page, 0);
    assert_eq!(field(&this, "scope"), id.to_string());
    assert_eq!(field(&this, "work.autonomy:value"), "chain");
    assert_eq!(field(&notice_form(&page, 1), "scope"), "user");

    // The click saves through the settings form: the toast with Undo, then no banner.
    let body = serde_urlencoded::to_string(&this).unwrap();
    let (status, _, answer) =
        super::settings::hx_post(&app, &scoped, "/ui/settings/set", body).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert!(
        answer.contains("data-setting-toast") && answer.contains("Undo"),
        "{answer}"
    );
    assert_eq!(
        super::settings::stored(&app, SettingScope::Project(id), "work.autonomy").await,
        Some(json!("chain"))
    );
    let page = app.get("/ui/autonomy/notice", Some(&scoped)).await;
    assert!(page.text().trim().is_empty(), "{}", page.body);

    // Without the CSRF token nothing is saved.
    let bare: Vec<_> = all.iter().filter(|(n, _)| n != "csrf").cloned().collect();
    let (status, _, _) = super::settings::hx_post(
        &app,
        &cookie,
        "/ui/settings/set",
        serde_urlencoded::to_string(&bare).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        super::settings::stored(&app, SettingScope::User, "work.autonomy").await,
        None
    );
}

#[tokio::test]
async fn a_project_override_that_turns_autonomy_off_is_named() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB, "mbp", "claude-code").await;
    let (id, name) = project_named(&app, &a).await;
    axle::service::settings::set(
        &*app.state.store,
        app.clock.now(),
        SettingScope::User,
        "work.autonomy",
        &json!("chain"),
    )
    .await
    .unwrap();
    // Defaults on: nothing to say across projects.
    let page = app.get("/ui/autonomy/notice", Some(&cookie)).await;
    assert!(page.text().trim().is_empty(), "{}", page.body);

    set_mode(&app, &a, "off").await;
    let scoped = super::options::scoped(&app, &cookie, id).await;
    let page = app.get("/ui/autonomy/notice", Some(&scoped)).await;
    assert_eq!(
        words(&page),
        format!(
            "Autonomy off: Autonomy is off for {name} by this project's override: agents are not \
             woken to keep working. Open the override Enable for this project Enable for all \
             projects"
        )
    );
    assert_eq!(
        page.attrs(".autonomy-notice a", "href"),
        [format!("/ui/settings?scope={id}#setting-work.autonomy")]
    );
    assert_eq!(field(&notice_form(&page, 0), "scope"), id.to_string());
}

#[tokio::test]
async fn an_autonomy_change_refreshes_every_page() {
    let app = app().await;
    let frames = |key: &str| axle::events::Event::settings_changed(SettingScope::User, key);
    let on = axle::ui::views::live_frames(&app.state, &frames("work.autonomy")).await;
    assert!(on.iter().any(|(name, _)| name == "overview"), "{on:?}");
    let other = axle::ui::views::live_frames(&app.state, &frames("ui.theme")).await;
    assert!(other.is_empty(), "{other:?}");
}
