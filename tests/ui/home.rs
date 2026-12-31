//! Home (spec D.1): Needs you and Stuck from the shared snapshot, the Projects strip,
//! Agents and Recent, in every project scope, live and without JavaScript.

use super::*;

/// A claimed task in `by`'s project, blocked on something outside Axle.
async fn blocked_external(app: &App, by: &Resolved, title: &str) -> Task {
    let t = app.task(by, title, None).await;
    app.claim(by, t.id).await;
    block(
        app,
        by,
        t.id,
        "the vendor API is down",
        WaitingOn::External("vendor API".into()),
        "the API answers",
    )
    .await;
    t
}

fn home_ids(page: &Page) -> Vec<String> {
    let sel = Selector::parse("#needs-you .need-row").unwrap();
    page.html()
        .select(&sel)
        .map(|e| e.value().attr("data-need").unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn home_says_nothing_waits_and_nothing_is_stuck() {
    let app = app().await;
    let cookie = app.login().await;
    let page = app.get("/ui/", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(select_texts(&page, "h1"), ["Home"]);
    let text = page.text();
    assert!(text.contains("Nothing waits on you."), "{text}");
    assert!(text.contains("Nothing is stuck."), "{text}");
    assert!(text.contains("No agents yet."), "{text}");
    assert!(
        text.contains("Nothing finished in the last 2 hours."),
        "{text}"
    );
    assert!(
        page.attrs("#home-panel a", "href")
            .contains(&"/ui/tokens#connect".to_string())
    );
}

#[tokio::test]
async fn home_splits_decisions_from_stuck_work_in_each_scope() {
    let app = app().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let web = app.agent(WEB_APP, "mini", "codex").await;
    submitted_plan(&app, &infra, "Plan the bucket").await;
    blocked_external(&app, &web, "Wait for the vendor").await;
    // Blocked on the human: a decision, so not stuck as well.
    let on_me = app.task(&infra, "Pick a region", None).await;
    app.claim(&infra, on_me.id).await;
    block(
        &app,
        &infra,
        on_me.id,
        "which region?",
        WaitingOn::Human,
        "an answer",
    )
    .await;
    // A claim whose lease runs out (15 minutes), not yet stalled (30).
    let quiet = app.task(&web, "Quiet claim", None).await;
    app.claim(&web, quiet.id).await;
    app.clock.advance(time::Duration::minutes(20));
    let cookie = app.login().await;

    let all = app.get("/ui/?project=", Some(&cookie)).await;
    assert_eq!(all.status, StatusCode::OK);
    assert_eq!(home_ids(&all), ["plan", "blocked"]);
    let stuck = select_texts(&all, "#stuck .stuck-row");
    assert_eq!(stuck.len(), 2, "{stuck:?}");
    assert!(
        stuck.iter().any(|s| s.contains("Blocked")
            && s.contains("Wait for the vendor")
            && s.contains("waiting on: vendor API")),
        "{stuck:?}"
    );
    assert!(
        stuck.iter().any(|s| s.contains("Lease expired")
            && s.contains("Quiet claim")
            && s.contains("held by codex@mini")),
        "{stuck:?}"
    );
    assert!(
        !stuck.iter().any(|s| s.contains("Pick a region")),
        "{stuck:?}"
    );
    assert_eq!(select_texts(&all, "[data-home-scope]"), ["All projects"]);

    // Scoped to web-app: its stuck work, and no infra decisions.
    let web_id = web.agent.project_id.unwrap();
    let scoped = app
        .get(&format!("/ui/?project={web_id}"), Some(&cookie))
        .await;
    assert!(home_ids(&scoped).is_empty());
    assert!(scoped.text().contains("Nothing waits on you."));
    assert_eq!(select_texts(&scoped, "#stuck .stuck-row").len(), 2);
    assert_eq!(select_texts(&scoped, ".project-row").len(), 1);
    assert_eq!(select_texts(&scoped, "[data-home-scope]"), ["acme/web-app"]);
    // The regions re-fetch in the same scope.
    assert_eq!(
        scoped.attrs("#home-attention", "hx-get"),
        [format!("/ui/home/attention?project={web_id}")]
    );
    assert_eq!(
        scoped.attrs("#home-panel", "hx-get"),
        [format!("/ui/home/panel?project={web_id}")]
    );

    // The remembered scope applies when the URL names none.
    let infra_id = infra.agent.project_id.unwrap();
    let csrf = csrf_for(&app, &cookie).await;
    let set = app
        .post_form(
            "/ui/scope",
            Some(&cookie),
            &form(&csrf, &[("project", &infra_id.to_string())]),
        )
        .await;
    assert_eq!(set.status, StatusCode::SEE_OTHER);
    let remembered = cookie_pair(set.set_cookie.as_deref().unwrap());
    let both = format!("{cookie}; {remembered}");
    let home = app.get("/ui/", Some(&both)).await;
    assert_eq!(home_ids(&home), ["plan", "blocked"]);
    assert!(home.text().contains("Nothing is stuck."), "{}", home.text());

    // Once the quiet claim is stalled, Needs you's Stalled card speaks for it: one row.
    app.clock.advance(time::Duration::hours(3));
    let later = app.get("/ui/?project=", Some(&cookie)).await;
    let rows = select_texts(&later, "#stuck .stuck-row");
    assert_eq!(
        rows.iter().filter(|r| r.contains("Quiet claim")).count(),
        1,
        "{rows:?}"
    );
}

#[tokio::test]
async fn home_shows_five_decisions_then_links_to_the_rest() {
    let app = app().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    for i in 0..7 {
        submitted_plan(&app, &infra, &format!("Plan {i}")).await;
    }
    let cookie = app.login().await;
    let page = app.get("/ui/", Some(&cookie)).await;
    assert_eq!(select_texts(&page, "#needs-you .need-row").len(), 5);
    assert_eq!(select_texts(&page, "#home-needs-title .count"), ["7"]);
    let foot = select_texts(&page, "#needs-you .home-foot").join(" ");
    assert!(foot.contains("… 2 more."), "{foot}");
    assert!(foot.contains("Open Needs you (7 in all)"), "{foot}");
}

#[tokio::test]
async fn home_actions_work_without_javascript_and_return_to_home_in_scope() {
    let app = app().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let task = submitted_plan(&app, &infra, "Plan the bucket").await;
    let cookie = app.login().await;
    let pid = infra.agent.project_id.unwrap();
    let page = app.get(&format!("/ui/?project={pid}"), Some(&cookie)).await;
    // A plain POST form (no hx-post needed), sending the scoped Home back.
    let action = format!("/ui/tasks/{}/plan/approve", task.id);
    assert_eq!(
        page.attrs(&format!("#needs-you form[action='{action}']"), "method"),
        ["post"]
    );
    let back = input_value(
        &page,
        &format!("#needs-you form[action='{action}'] input[name=back]"),
    );
    assert_eq!(back, format!("/ui/?project={pid}"));
    let plan = input_value(
        &page,
        &format!("#needs-you form[action='{action}'] input[name=plan]"),
    );
    let csrf = csrf_of(&page);
    let done = app
        .post_form(
            &action,
            Some(&cookie),
            &form(&csrf, &[("back", &back), ("plan", &plan)]),
        )
        .await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    assert_eq!(done.location, Some(format!("/ui/?project={pid}#needs-you")));
    let after = app.get(&format!("/ui/?project={pid}"), Some(&cookie)).await;
    assert!(after.text().contains("Nothing waits on you."));
}

#[tokio::test]
async fn home_agents_put_live_first_and_stale_behind_a_toggle() {
    let app = app().await;
    let _old = app.agent(INFRA, "old-box", "codex").await;
    app.clock.advance(time::Duration::minutes(30));
    let mac = app.agent(INFRA, "mac", "claude-code").await;
    let busy = app.task(&mac, "Busy with this", None).await;
    app.claim(&mac, busy.id).await;
    let cookie = app.login().await;
    let page = app.get("/ui/", Some(&cookie)).await;
    let live = select_texts(&page, ".home-agents > .agents .agent");
    assert_eq!(live.len(), 1);
    assert!(
        live[0].contains("live") && live[0].contains("Busy with this"),
        "{live:?}"
    );
    // The stale one is in a native disclosure, labelled with its count.
    assert_eq!(
        select_texts(&page, ".home-stale > summary"),
        ["Show 1 stale"]
    );
    let stale = select_texts(&page, ".home-stale .agent");
    assert!(
        stale[0].contains("stale") && stale[0].contains("codex@old-box"),
        "{stale:?}"
    );
    // Hand off asks first (a ConfirmDialog, with a no-script fallback).
    assert_eq!(
        select_texts(&page, ".home-agents dialog .dialog-title"),
        ["Ask claude-code@mac to hand off?"]
    );
}

#[tokio::test]
async fn home_agent_rows_show_the_account_label() {
    let app = app().await;
    let work = app.agent(INFRA, "mac", "claude-code").await;
    let _plain = app.agent(INFRA, "mini", "codex").await;
    let limits: axle::usage::limits::WireLimits = serde_json::from_value(serde_json::json!({
        "session_id": work.session.id, "harness": "claude-code", "account_ref": "default",
        "account_name": "work", "source": "claude_statusline",
        "observed_at": "2026-11-27T09:00:00Z",
        "windows": [{"minutes": 300, "used_percent": 10.0}]
    }))
    .unwrap();
    app.state.usage.ingest_limits(&work, &limits).await.unwrap();
    let cookie = app.login().await;
    let page = app.get("/ui/", Some(&cookie)).await;
    let ids = select_texts(&page, ".home-agents .agent .agent-id");
    // The machine account in words, after harness@host; the normal login shows none.
    assert!(
        ids.contains(&"claude-code@mac · account work".to_string()),
        "{ids:?}"
    );
    assert!(ids.contains(&"codex@mini".to_string()), "{ids:?}");
    assert_eq!(select_texts(&page, ".agent-account").len(), 1);
    // Only the name: no address reaches the page.
    assert!(!page.text().contains("@example"), "{ids:?}");
}

#[tokio::test]
async fn home_recent_lists_the_last_two_hours() {
    let app = app().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let old = app.task(&infra, "Old work", None).await;
    app.complete(&infra, old.id).await;
    app.clock.advance(time::Duration::hours(3));
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let new = app.task(&infra, "Fresh work", None).await;
    app.complete(&infra, new.id).await;
    let cookie = app.login().await;
    let page = app.get("/ui/", Some(&cookie)).await;
    let recent = select_texts(&page, ".recent-row");
    assert_eq!(recent.len(), 1, "{recent:?}");
    assert!(
        recent[0].contains("done") && recent[0].contains("Fresh work"),
        "{recent:?}"
    );
    assert!(recent[0].contains("by claude-code@mac"), "{recent:?}");
    assert_eq!(
        page.attrs(".home-recent .section-link", "href"),
        ["/ui/activity?view=finished"]
    );
}

#[tokio::test]
async fn home_regions_refresh_live_and_boosted_home_is_content_only() {
    let app = app().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let cookie = app.login().await;
    let page = app.get("/ui/", Some(&cookie)).await;
    // Needs you and Stuck follow each pushed pulse (the snapshot is current then); the rest
    // follows `overview`.
    assert!(
        page.attrs("#home-attention", "hx-trigger")[0].contains("sse:pulse"),
        "{}",
        page.body
    );
    assert!(page.attrs("#home-attention", "data-keep-drafts").len() == 1);
    assert!(page.attrs("#home-panel", "hx-trigger")[0].contains("sse:overview"));
    // The panel's refresh waits while a confirmation or Show stale is open (static/app.js
    // keys on data-keep-drafts) and catches up on axl:refresh.
    assert!(page.attrs("#home-panel", "data-keep-drafts").len() == 1);
    assert!(page.attrs("#home-panel", "hx-trigger")[0].contains("axl:refresh"));

    // A plan arrives: the attention fragment shows it, on its own (no page around it).
    submitted_plan(&app, &infra, "Plan the bucket").await;
    let frag = app.get("/ui/home/attention", Some(&cookie)).await;
    assert_eq!(frag.status, StatusCode::OK);
    assert!(!frag.body.contains("<html"));
    assert!(frag.text().contains("Plan the bucket"), "{}", frag.body);
    // A task change pushes `overview`, which the panel re-fetches on.
    let mut live = open_live(&app, &cookie).await;
    let t = app.task(&infra, "New work", None).await;
    let _ = t;
    assert!(
        wait_for_event(&mut live, "overview", Duration::from_secs(5))
            .await
            .is_some()
    );
    // ... and the hub pushes `pulse`, which the attention region re-fetches on.
    assert!(
        wait_for_event(&mut live, "pulse", Duration::from_secs(5))
            .await
            .is_some()
    );

    let boosted = app
        .send(
            Request::get("/ui/")
                .header(header::COOKIE, &cookie)
                .header("HX-Request", "true")
                .header("HX-Boosted", "true")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(boosted.status, StatusCode::OK);
    assert!(!boosted.body.contains("data-component=\"topbar\""));
    assert!(boosted.body.contains("id=\"home-attention\""));
}

#[test]
fn app_js_holds_a_kept_region_while_a_confirm_dialog_is_open() {
    let js = include_str!("../../static/app.js");
    assert!(js.contains("dialog[open]"));
    assert!(js.contains(r#"["focusout", "input", "toggle", "close"]"#));
}

#[tokio::test]
async fn home_handoff_steps_open_needs_you_in_homes_scope() {
    use axle::clock::Clock;
    use axle::domain::{HandoffBy, HandoffState, HandoffTrigger};
    let app = app().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let web = app.agent(WEB_APP, "mini", "claude-code").await;
    // An infra decision first, so the handoff's number differs between scopes.
    submitted_plan(&app, &infra, "Plan the bucket").await;
    let h = app
        .state
        .handoff
        .request(
            web.session.id,
            HandoffTrigger::Human,
            HandoffBy::Human,
            None,
        )
        .await
        .unwrap()
        .unwrap();
    app.state
        .handoff
        .save(web.session.id, "## Goal")
        .await
        .unwrap()
        .unwrap();
    app.state
        .store
        .transition_handoff(
            h.id,
            &[HandoffState::Saved],
            &axle::store::HandoffChange::to(HandoffState::AwaitingClear, app.clock.now()),
        )
        .await
        .unwrap()
        .unwrap();
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    // A remembered scope (infra) that a Home URL overrides.
    let infra_id = infra.agent.project_id.unwrap();
    let set = app
        .post_form(
            "/ui/scope",
            Some(&cookie),
            &form(&csrf, &[("project", &infra_id.to_string())]),
        )
        .await;
    let both = format!(
        "{cookie}; {}",
        cookie_pair(set.set_cookie.as_deref().unwrap())
    );
    let web_id = web.agent.project_id.unwrap().to_string();
    for (scope, param) in [(Some(web_id.as_str()), web_id.as_str()), (Some(""), "")] {
        let home = app
            .get(&format!("/ui/?project={}", scope.unwrap()), Some(&both))
            .await;
        let steps = home.attrs("#needs-you [data-need=handoff-ready] a.button-like", "href");
        assert_eq!(steps.len(), 1, "{}", home.body);
        let (path, anchor) = steps[0].split_once('#').unwrap();
        assert_eq!(path, format!("/ui/needs?project={param}"));
        // Needs you numbers its cards as Home did: the anchor is the handoff card.
        let needs = app.get(path, Some(&both)).await;
        assert_eq!(
            needs.attrs(&format!("#{anchor}"), "data-need"),
            ["handoff-ready"],
            "{anchor}: {}",
            needs.body
        );
    }
}

/// Delivery health: no line while nothing merged, waited or deployed; then the last 30
/// days' follow-up rate in words, with what has no samples said so, and a Metrics link.
#[tokio::test]
async fn home_delivery_health_line() {
    use axle::clock::Clock;
    use axle::delivery::followups::revert_marks;
    use axle::store::DeliveryMergeWrite;
    let app = app().await;
    let cookie = app.login().await;
    let page = app.get("/ui/", Some(&cookie)).await;
    assert!(
        select_texts(&page, ".home-delivery").is_empty(),
        "{}",
        page.body
    );

    let now = app.clock.now();
    for (number, days, title, body) in [
        (1, 5, "feat: a", None),
        (2, 4, "Revert \"feat: a\"", Some("Reverts acme/infra#1")),
        // Outside the 30 days.
        (3, 40, "feat: old", None),
    ] {
        let revert = revert_marks(title, body, "acme/infra");
        app.state
            .store
            .record_delivery_merge(&DeliveryMergeWrite {
                repo: "acme/infra",
                number,
                title,
                merge_sha: Some(&format!("{number:0>8}abcdef")),
                merged_at: now - time::Duration::days(days),
                merged_by: None,
                is_release: false,
                revert: &revert,
                body_read: body.is_some(),
                files: &[],
                hunks: None,
                base_hunks: None,
                observed_at: None,
                additions: None,
                deletions: None,
                opened_at: None,
            })
            .await
            .unwrap();
    }
    let page = app.get("/ui/", Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, ".home-delivery"),
        [
            "Delivery health, last 30 days: follow-ups 500.0 per 1,000 merges (1 of 2) · no owner wait answered · nothing deployed Open Metrics →"
        ]
    );
    assert!(
        page.attrs(".home-delivery a", "href")
            .iter()
            .any(|h| h.starts_with("/ui/metrics")),
        "{}",
        page.body
    );
    // The live re-fetch of the panel carries it, so it keeps up while Home stays open.
    let panel = app.get("/ui/home/panel", Some(&cookie)).await;
    assert_eq!(
        select_texts(&panel, ".home-delivery").len(),
        1,
        "{}",
        panel.body
    );
}

/// Standing jobs (step 3): an agent row says which enabled standing jobs pin it.
#[tokio::test]
async fn an_agent_row_says_which_standing_jobs_it_handles() {
    use axle::clock::Clock;
    let app = app().await;
    let cookie = app.login().await;
    let pinned = app.agent(INFRA, "mac", "claude-code").await;
    app.agent(INFRA, "mac", "codex").await;
    standing_job(&app, &pinned, "Issue intake").await;
    let captain = standing_job(&app, &pinned, "Release captain").await;
    let handles = |page: &Page| select_texts(page, ".agent-handles");

    let home = app.get("/ui/", Some(&cookie)).await;
    assert_eq!(handles(&home), ["handles: Issue intake, Release captain"]);
    // On the pinned agent's row only, not on the codex agent's beside it.
    let rows: Vec<String> = select_texts(&home, "li.agent")
        .into_iter()
        .filter(|r| r.contains("handles:"))
        .collect();
    assert_eq!(rows.len(), 1);
    assert!(
        rows[0].contains("claude-code") && !rows[0].contains("codex"),
        "{rows:?}"
    );

    // A disabled job handles nothing.
    app.state
        .store
        .set_standing_job_enabled(captain.id, false, app.clock.now())
        .await
        .unwrap();
    let home = app.get("/ui/home/panel", Some(&cookie)).await;
    assert_eq!(handles(&home), ["handles: Issue intake"]);
}

/// Skills spec §12: an agent row lists the skills its latest session was served, each with
/// its digest and source commit.
#[tokio::test]
async fn an_agent_row_lists_the_skills_its_session_was_served() {
    use axle::clock::Clock;
    let app = app().await;
    let cookie = app.login().await;
    let me = app.agent(INFRA, "mac", "claude-code").await;
    app.agent(INFRA, "mac", "codex").await;
    app.state
        .store
        .record_session_skill(&axle::store::SessionSkill {
            session: me.session.id,
            source: "acme/skills".into(),
            name: "review".into(),
            commit: "b".repeat(40),
            digest: "1a2b3c4d5e6f".into(),
            served_at: app.clock.now(),
        })
        .await
        .unwrap();
    let home = app.get("/ui/", Some(&cookie)).await;
    assert_eq!(
        select_texts(&home, ".agent-skills"),
        ["skills served: review 1a2b3c4d5e6f from acme/skills@bbbbbbb"]
    );
}
