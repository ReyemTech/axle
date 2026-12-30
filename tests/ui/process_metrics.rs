use super::*;

#[tokio::test]
async fn process_metrics_ui_and_v1_match_filters() {
    let app = app().await;
    let alice = app.agent(INFRA, "mac", "codex").await;
    let bob = app.agent("github.com/acme/other", "pc", "codex").await;
    let a = app.task(&alice, "Waiting in infra", None).await;
    let b = app.task(&bob, "Waiting in other project", None).await;
    app.claim(&alice, a.id).await;
    app.claim(&bob, b.id).await;
    app.clock.advance(time::Duration::minutes(35));
    let (_, token) = app.state.auth.create("metrics reader").await.unwrap();

    assert_eq!(
        app.get("/v1/metrics", None).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        app.get("/ui/metrics", None).await.status,
        StatusCode::SEE_OTHER
    );
    let cookie = app.login().await;
    let request = |uri: &str| {
        Request::get(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap()
    };
    let api = app
        .send(request(&format!("/v1/metrics?project={INFRA}&days=7")))
        .await;
    assert_eq!(api.status, StatusCode::OK, "{}", api.body);
    let data: serde_json::Value = serde_json::from_str(&api.body).unwrap();
    assert_eq!(data["days"], 7);
    assert_eq!(data["project"], INFRA);
    assert_eq!(data["stalled_tasks"].as_array().unwrap().len(), 1);
    assert_eq!(data["stalled_tasks"][0]["title"], a.title);

    let ui = app
        .get(
            &format!("/ui/metrics?project={INFRA}&days=7"),
            Some(&cookie),
        )
        .await;
    assert_eq!(ui.status, StatusCode::OK, "{}", ui.body);
    let text = ui.text();
    for label in [
        "Process metrics",
        "Completed durations",
        "In-progress age",
        "Review rounds by pull request",
        "Observed failure episodes",
        "same head SHA",
        "Stalled tasks now",
        "Refused wakes",
        "Waiting in infra",
    ] {
        assert!(text.contains(label), "missing {label}");
    }
    assert!(!text.contains(&b.title));
    let html = ui.html();
    let project_id = alice.project.as_ref().unwrap().id.to_string();
    for (name, value) in [("project", project_id.as_str()), ("days", "7")] {
        let selector = Selector::parse(&format!(
            "select[name='{name}'] option[value='{value}'][selected]"
        ))
        .unwrap();
        assert!(html.select(&selector).next().is_some(), "selected {name}");
    }
    let all = app.send(request("/v1/metrics?project=all")).await;
    let data: serde_json::Value = serde_json::from_str(&all.body).unwrap();
    assert!(data["project"].is_null());
    assert_eq!(data["days"], 30);
    assert_eq!(data["stalled_tasks"].as_array().unwrap().len(), 2);
    assert_eq!(
        app.send(request("/v1/metrics?days=15")).await.status,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        app.get("/ui/metrics?days=15", Some(&cookie)).await.status,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn process_metrics_defaults_to_the_top_bar_scope() {
    let app = app().await;
    let alice = app.agent(INFRA, "mac", "codex").await;
    let bob = app.agent("github.com/acme/other", "pc", "codex").await;
    let a = app.task(&alice, "Scoped task", None).await;
    let b = app.task(&bob, "Other task", None).await;
    app.claim(&alice, a.id).await;
    app.claim(&bob, b.id).await;
    app.clock.advance(time::Duration::minutes(35));

    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let project_id = alice.agent.project_id.unwrap();
    let (scope_response, scope_cookies) = nav::post_cookies(
        &app,
        "/ui/scope",
        &cookie,
        &form(&csrf, &[("project", &project_id.to_string())]),
        "http://localhost/ui/metrics",
    )
    .await;
    assert_eq!(scope_response.status, StatusCode::SEE_OTHER);
    let scoped_cookie = format!("{cookie}; {}", nav::scope_pair(&scope_cookies));

    let scoped = app.get("/ui/metrics", Some(&scoped_cookie)).await;
    assert_eq!(scoped.status, StatusCode::OK, "{}", scoped.body);
    let html = scoped.html();
    let selected = Selector::parse("#metrics-project option[selected]").unwrap();
    let selected_project = project_id.to_string();
    assert_eq!(
        html.select(&selected).next().unwrap().value().attr("value"),
        Some(selected_project.as_str())
    );

    let overridden = app.get("/ui/metrics?project=", Some(&scoped_cookie)).await;
    assert_eq!(overridden.status, StatusCode::OK, "{}", overridden.body);
    let html = overridden.html();
    assert_eq!(
        html.select(&selected).next().unwrap().value().attr("value"),
        Some("")
    );
}

/// Delivery health: `/v1/metrics` carries `delivery.followups` and `/ui/metrics` shows the
/// rate, its parts and the 12-week strip, with the direction in words.
#[tokio::test]
async fn delivery_health_followup_rate() {
    use axle::clock::Clock;
    use axle::delivery::followups::{RevertMarks, revert_marks};
    use axle::store::DeliveryMergeWrite;
    let app = app().await;
    let now = app.clock.now();
    // (number, days ago, title, body, files)
    type Merge<'a> = (i64, i64, &'a str, Option<&'a str>, &'a [&'a str]);
    let merges: [Merge; 6] = [
        // The previous 30 days: two merges, none followed up.
        (1, 40, "feat: old a", None, &["old.rs"]),
        (2, 39, "feat: old b", None, &["old2.rs"]),
        // This period: five merges, one fixed forward (linked), one reverted.
        (3, 20, "feat: a", None, &["a.rs"]),
        (4, 19, "fix: a", Some("Fixes #3"), &["a.rs"]),
        // A shared file alone is only a possible follow-up, not counted.
        (7, 18, "fix: a again", None, &["a.rs"]),
        (5, 10, "feat: b", None, &["b.rs"]),
    ];
    let record = |number: i64,
                  days: i64,
                  title: &'static str,
                  body: Option<&'static str>,
                  files: &'static [&'static str]| {
        let store = app.state.store.clone();
        async move {
            let revert: RevertMarks = revert_marks(title, body, "acme/infra");
            let files: Vec<String> = files.iter().map(|s| s.to_string()).collect();
            store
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
                    files: &files,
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
    };
    for (n, d, t, b, f) in merges {
        record(n, d, t, b, f).await;
    }
    record(
        6,
        9,
        "Revert \"feat: b\"",
        Some("Reverts acme/infra#5"),
        &[],
    )
    .await;
    let (_, token) = app.state.auth.create("metrics reader").await.unwrap();
    let api = app
        .send(
            Request::get("/v1/metrics?days=30")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(api.status, StatusCode::OK, "{}", api.body);
    let data: serde_json::Value = serde_json::from_str(&api.body).unwrap();
    let f = &data["delivery"]["followups"];
    assert_eq!(f["window_days"], 7);
    assert_eq!(f["current"]["merges"], 5);
    assert_eq!(f["current"]["followed_up"], 2);
    assert_eq!(f["current"]["reverted"], 1);
    assert_eq!(f["current"]["fixed_forward"], 1);
    assert_eq!(f["current"]["possible_followups"], 1);
    assert_eq!(f["current"]["file_records"], 4);
    assert_eq!(f["current"]["rate_per_1000"], 400.0);
    assert_eq!(f["previous"]["merges"], 2);
    assert_eq!(f["previous"]["rate_per_1000"], 0.0);
    assert_eq!(f["rate_change_percent"], serde_json::Value::Null);
    assert_eq!(f["weeks"].as_array().unwrap().len(), 12);
    assert_eq!(f["weeks"][11]["provisional"], true);
    assert_eq!(f["weeks"][9]["provisional"], false);

    let cookie = app.login().await;
    let ui = app.get("/ui/metrics?days=30", Some(&cookie)).await;
    assert_eq!(ui.status, StatusCode::OK);
    assert!(ui.body.contains("Delivery health"), "{}", ui.body);
    let section = &ui.body[ui.body.find("Delivery health").unwrap()..];
    assert!(section.contains("Linked follow-ups per 1,000 merges"));
    assert!(section.contains("400.0"));
    assert!(section.contains("not enough history"));
    assert!(section.contains("Possible follow-ups"));
    assert!(section.contains("Fixed forward by changed lines"));
    assert!(section.contains("file-only matches; not counted in the linked rate"));
    assert!(section.contains("up 3"), "merges went from 2 to 5");
    assert!(section.contains("(provisional)"));
    assert!(section.find("Delivery health") < section.find("Cycle time by stage"));
}

/// Delivery health: `/v1/metrics` carries `delivery.owner_waits` (p50, p90 and samples per
/// kind, for the period, the one before and 12 weeks) and `/ui/metrics` shows the table
/// and the weekly strip, with "No samples" where nothing was answered.
#[tokio::test]
async fn delivery_health_owner_waits() {
    use axle::clock::Clock;
    use axle::store::{ReadySeen, ReadyWaitWrite};
    let app = app().await;
    let alice = app.agent(INFRA, "mac", "codex").await;
    let now = app.clock.now();
    let ready = |task, minutes_ago: i64, seen: ReadySeen<'static>| {
        let store = app.state.store.clone();
        async move {
            assert!(
                store
                    .record_ready_wait(&ReadyWaitWrite {
                        task: Some(task),
                        at: now - time::Duration::minutes(minutes_ago),
                        seen,
                    })
                    .await
                    .unwrap()
            );
        }
    };

    super::stage_board::set_stages(
        &app,
        &alice,
        &[
            axle::domain::DeliveryStage::InPr,
            axle::domain::DeliveryStage::Merged,
        ],
    )
    .await;
    // This period: waits of 1h, 2h and 10h; the previous period: one of 30 minutes.
    let days = 24 * 60;
    for (number, ago, wait) in [
        (1, 3 * days, 60),
        (2, 4 * days, 120),
        (3, 5 * days, 600),
        (4, 40 * days, 30),
    ] {
        // Only a delivering task waits on the owner's merge.
        let task = super::stage_board::delivering(
            &app,
            &alice,
            "Ready",
            &format!("https://github.com/acme/platform-infra/pull/{number}"),
        )
        .await
        .id;
        ready(task, ago + wait, ReadySeen::Ready).await;
        let merged = ReadySeen::Merged {
            repo: "acme/platform-infra",
            number,
        };
        ready(task, ago, merged).await;
    }
    let (_, token) = app.state.auth.create("metrics reader").await.unwrap();
    let api = app
        .send(
            Request::get("/v1/metrics?days=30")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(api.status, StatusCode::OK, "{}", api.body);
    let data: serde_json::Value = serde_json::from_str(&api.body).unwrap();
    let waits = data["delivery"]["owner_waits"].as_array().unwrap();
    let kinds: Vec<&str> = waits.iter().map(|w| w["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["ready_to_merge", "plan_approval", "blocked_on_you"]);
    let r = &waits[0];
    assert_eq!(r["current"]["samples"], 3);
    assert_eq!(r["current"]["p50_seconds"], 7200);
    assert_eq!(r["current"]["p90_seconds"], 36000);
    assert_eq!(r["previous"]["samples"], 1);
    assert_eq!(r["previous"]["p50_seconds"], 1800);
    assert_eq!(r["weeks"].as_array().unwrap().len(), 12);
    assert_eq!(r["weeks"][11]["samples"], 3);
    assert_eq!(waits[1]["current"]["samples"], 0);
    assert!(waits[1]["current"]["p50_seconds"].is_null());

    let cookie = app.login().await;
    let ui = app.get("/ui/metrics?days=30", Some(&cookie)).await;
    assert_eq!(ui.status, StatusCode::OK);
    let section = &ui.body[ui.body.find("Delivery health").unwrap()..];
    let table = &section[section.find("data-wait=\"ready_to_merge\"").unwrap()..];
    let row = &table[..table.find("</tr>").unwrap()];
    for cell in ["Ready to merge", "2h 0m", "10h 0m", ">3<", "30m 0s", ">1<"] {
        assert!(row.contains(cell), "missing {cell} in {row}");
    }
    assert!(section.contains("Plan approval"));
    assert!(section.contains("Blocked on you"));
    assert!(section.contains("No samples"));
    assert!(section.contains("Time waiting for you (p50), last 12 weeks"));
    assert!(section.find("owner-waits") < section.find("Cycle time by stage"));
}

/// Delivery health: `/v1/metrics` carries `delivery.push_to_deploy` (first push to deployed:
/// p50, p90 and samples for the period, the one before and 12 weeks) and `/ui/metrics`
/// shows its table and weekly strip; the stage table gains its average.
#[tokio::test]
async fn delivery_health_push_to_deploy() {
    use super::stage_board::{delivering, set_stages};
    use axle::domain::DeliveryStage::{InPr, Merged, Released};
    let app = app().await;
    let alice = app.agent(INFRA, "mac", "codex").await;
    set_stages(&app, &alice, &[InPr, Merged, Released]).await;
    // Linked, then merged and released (the last stage) `minutes` later.
    let ship = |number: u32, minutes: i64| {
        let (app, alice) = (&app, &alice);
        async move {
            let task = delivering(
                app,
                alice,
                "Ship",
                &format!("https://github.com/acme/platform-infra/pull/{number}"),
            )
            .await;
            app.clock.advance(time::Duration::minutes(minutes / 2));
            app.state.delivery.advance(task.id).await.unwrap();
            app.clock
                .advance(time::Duration::minutes(minutes - minutes / 2));
            app.state.delivery.advance(task.id).await.unwrap();
        }
    };
    // The previous period: 30 minutes; this one: 1h and 5h.
    ship(1, 30).await;
    app.clock.advance(time::Duration::days(40));
    ship(2, 60).await;
    ship(3, 300).await;
    app.clock.advance(time::Duration::minutes(1));

    let (_, token) = app.state.auth.create("metrics reader").await.unwrap();
    let api = app
        .send(
            Request::get("/v1/metrics?days=30")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(api.status, StatusCode::OK, "{}", api.body);
    let data: serde_json::Value = serde_json::from_str(&api.body).unwrap();
    let d = &data["delivery"]["push_to_deploy"];
    assert_eq!(d["current"]["samples"], 2);
    assert_eq!(d["current"]["p50_seconds"], 3600);
    assert_eq!(d["current"]["p90_seconds"], 18000);
    assert_eq!(d["previous"]["samples"], 1);
    assert_eq!(d["previous"]["p50_seconds"], 1800);
    assert_eq!(d["weeks"].as_array().unwrap().len(), 12);
    assert_eq!(d["weeks"][11]["samples"], 2);
    let stage = data["stages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["stage"] == "push_to_deployed")
        .unwrap();
    assert_eq!(stage["completed"]["samples"], 2);
    assert_eq!(stage["completed"]["mean_seconds"], 10800);

    let cookie = app.login().await;
    let ui = app.get("/ui/metrics?days=30", Some(&cookie)).await;
    assert_eq!(ui.status, StatusCode::OK);
    let section = &ui.body[ui.body.find("Delivery health").unwrap()..];
    let table = &section[section.find("data-period=\"current\"").unwrap()..];
    let row = &table[..table.find("</tr>").unwrap()];
    for cell in ["Last 30 days", "1h 0m", "5h 0m", ">2<"] {
        assert!(row.contains(cell), "missing {cell} in {row}");
    }
    let table = &section[section.find("data-period=\"previous\"").unwrap()..];
    let row = &table[..table.find("</tr>").unwrap()];
    assert!(row.contains("30m 0s"), "{row}");
    assert!(section.contains("First push to deployed (p50), last 12 weeks"));
    assert!(section.find("push-to-deploy") < section.find("Cycle time by stage"));
    assert!(section.contains("First push to deployed</th>"));
}

#[tokio::test]
async fn process_metrics_sections_folds_and_top_ten() {
    let app = app().await;
    let alice = app.agent(INFRA, "mac", "codex").await;
    let task = app.task(&alice, "Observed", None).await;
    // PR n gets n review rounds (one head each) and check-n fails n times: 12 of each.
    let mut id = 0;
    let mut insert = |kind: &'static str, pr: u32, names: Option<String>| {
        id += 1;
        let pool = app.pool.clone();
        let task = task.id.to_string();
        async move {
            sqlx::query(
                "INSERT INTO process_observations (id, scope_id, task_id, repo, pr_number,
                     head_sha, observed_at, kind, ci_state, item_count, check_names)
                 SELECT ?1, scope_id, id, 'acme/platform-infra', ?2, ?1, created_at, ?3,
                        CASE WHEN ?3 = 'ci' THEN 'failing' END, 1, ?4
                   FROM tasks WHERE id = ?5",
            )
            .bind(format!("obs-{id}"))
            .bind(pr)
            .bind(kind)
            .bind(names)
            .bind(task)
            .execute(&pool)
            .await
            .unwrap();
        }
    };
    for n in 1..=12u32 {
        for _ in 0..n {
            insert("review", n, None).await;
            insert("ci", n, Some(format!("[\"check-{n:02}\"]"))).await;
        }
    }
    app.clock.advance(time::Duration::minutes(1));
    let cookie = app.login().await;
    let project = alice.project.as_ref().unwrap().id.to_string();
    let page = |query: String| {
        let (app, cookie) = (&app, &cookie);
        async move {
            let ui = app.get(&format!("/ui/metrics?{query}"), Some(cookie)).await;
            assert_eq!(ui.status, StatusCode::OK, "{}", ui.body);
            ui.html()
        }
    };
    let rows = |html: &scraper::Html, section: &str| {
        let s = Selector::parse(&format!("section[aria-labelledby={section}] tbody tr")).unwrap();
        html.select(&s).count()
    };
    let link = |html: &scraper::Html, show: &str| {
        let s = Selector::parse(&format!("[data-show={show}] a")).unwrap();
        let a = html.select(&s).next().expect("show link");
        (
            a.text().collect::<String>(),
            a.value().attr("href").unwrap().to_string(),
        )
    };

    let html = page(format!("project={project}&days=7")).await;
    assert_eq!(rows(&html, "metrics-reviews"), 10);
    assert_eq!(rows(&html, "metrics-ci"), 10);
    let top = Selector::parse("section[aria-labelledby=metrics-reviews] tbody tr th").unwrap();
    assert!(
        html.select(&top)
            .next()
            .unwrap()
            .text()
            .any(|t| t.contains("#12"))
    );
    let (text, href) = link(&html, "rounds");
    assert_eq!(text, "Show all 12");
    assert_eq!(
        href,
        format!("/ui/metrics?project={project}&days=7&rounds=all#metrics-reviews")
    );
    let (text, href) = link(&html, "checks");
    assert_eq!(text, "Show all 12");
    assert_eq!(
        href,
        format!("/ui/metrics?project={project}&days=7&checks=all#metrics-ci")
    );
    // Delivery health is in sub-blocks; every weekly table is folded away.
    let h3 =
        Selector::parse("section[aria-labelledby=metrics-delivery] .metric-block > h3").unwrap();
    let headings: Vec<String> = html.select(&h3).map(|h| h.text().collect()).collect();
    assert_eq!(
        headings,
        [
            "Follow-ups",
            "Time waiting for you",
            "First push to deployed"
        ]
    );
    let folded = Selector::parse("details.metric-weeks:not([open]) table").unwrap();
    let classes: Vec<&str> = html
        .select(&folded)
        .filter_map(|t| t.value().attr("class"))
        .collect();
    assert_eq!(
        classes,
        [
            "usage-table throughput-types-weeks",
            "usage-table throughput-lines-weeks",
            "usage-table lead-time-weeks",
            "usage-table pr-size-weeks",
            "usage-table feature-cycle-weeks",
            "usage-table feature-time-weeks",
            "usage-table wip-weeks",
            "usage-table followup-weeks",
            "usage-table owner-wait-weeks",
            "usage-table push-to-deploy-weeks",
            "usage-table queue-weeks",
            "usage-table releases-weeks",
        ]
    );
    let summary = Selector::parse("details.metric-weeks > summary").unwrap();
    let summaries: Vec<String> = html
        .select(&summary)
        .map(|s| s.text().collect::<String>())
        .collect();
    assert!(
        summaries
            .iter()
            .all(|s| s == "Weekly numbers" || s == "Daily numbers"),
        "{summaries:?}"
    );
    assert_eq!(summaries[6], "Daily numbers", "work in progress is per day");

    let html = page(format!("project={project}&days=7&rounds=all")).await;
    assert_eq!(rows(&html, "metrics-reviews"), 12);
    assert_eq!(rows(&html, "metrics-ci"), 10);
    let (text, href) = link(&html, "rounds");
    assert_eq!(text, "Show top 10");
    assert_eq!(
        href,
        format!("/ui/metrics?project={project}&days=7#metrics-reviews")
    );
    let (_, href) = link(&html, "checks");
    assert_eq!(
        href,
        format!("/ui/metrics?project={project}&days=7&rounds=all&checks=all#metrics-ci")
    );

    let html = page("days=30&checks=all".into()).await;
    assert_eq!(rows(&html, "metrics-reviews"), 10);
    assert_eq!(rows(&html, "metrics-ci"), 12);
    let (text, href) = link(&html, "checks");
    assert_eq!(text, "Show top 10");
    assert_eq!(href, "/ui/metrics?days=30#metrics-ci");
}

/// The charts: "At a glance" tiles with 12-week sparklines, the review-rounds histogram and
/// the stage bars carry their data and labels in `data-` attributes, `role="img"` and an
/// `aria-label` that says the same values as the tables; the same markup in the light and
/// dark themes, under the unchanged CSP.
#[tokio::test]
async fn process_metrics_charts_carry_data_and_text() {
    let app = app().await;
    let alice = app.agent(INFRA, "mac", "codex").await;
    let task = app.task(&alice, "Observed", None).await;
    // Review rounds per PR: 1, 2, 2, 5 and 7 (one head each).
    let mut id = 0;
    for (pr, rounds) in [(1, 1), (2, 2), (3, 2), (4, 5), (5, 7)] {
        for _ in 0..rounds {
            id += 1;
            sqlx::query(
                "INSERT INTO process_observations (id, scope_id, task_id, repo, pr_number,
                     head_sha, observed_at, kind, item_count)
                 SELECT ?1, scope_id, id, 'acme/platform-infra', ?2, ?1, created_at, 'review', 1
                   FROM tasks WHERE id = ?3",
            )
            .bind(format!("obs-{id}"))
            .bind(pr)
            .bind(task.id.to_string())
            .execute(&app.pool)
            .await
            .unwrap();
        }
    }
    app.clock.advance(time::Duration::minutes(1));
    let cookie = app.login().await;
    let get = |cookie: String| {
        let app = &app;
        async move {
            let res = app
                .router
                .clone()
                .oneshot(
                    Request::get("/ui/metrics?days=30")
                        .header(header::COOKIE, cookie)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            let csp = res.headers()[header::CONTENT_SECURITY_POLICY]
                .to_str()
                .unwrap()
                .to_string();
            let body = res.into_body().collect().await.unwrap().to_bytes();
            (csp, String::from_utf8(body.to_vec()).unwrap())
        }
    };
    let (csp, light) = get(cookie.clone()).await;
    assert_eq!(
        csp,
        "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; \
         connect-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'"
    );
    let html = Html::parse_document(&light);
    let sel = |css: &str| Selector::parse(css).unwrap();
    // The vendored uPlot and charts.js load from 'self', no inline script.
    let scripts: Vec<&str> = html
        .select(&sel("script"))
        .map(|s| s.value().attr("src").expect("no inline script"))
        .collect();
    assert!(
        scripts
            .iter()
            .any(|s| s.starts_with("/ui/static/uplot.min."))
    );
    assert!(scripts.iter().any(|s| s.starts_with("/ui/static/charts.")));

    // Every chart is an image with words.
    let charts: Vec<_> = html.select(&sel("[data-chart]")).collect();
    assert_eq!(
        charts.len(),
        7 + 2 + 10,
        "seven sparklines, the histogram, the stage bars and ten velocity charts"
    );
    for c in &charts {
        let v = c.value();
        assert_eq!(v.attr("role"), Some("img"));
        assert!(!v.attr("aria-label").unwrap().is_empty());
        let labels: Vec<String> = serde_json::from_str(v.attr("data-labels").unwrap()).unwrap();
        let series: Vec<Vec<Option<f64>>> = match v.attr("data-series") {
            Some(json) => serde_json::from_str::<Vec<serde_json::Value>>(json)
                .unwrap()
                .into_iter()
                .map(|s| serde_json::from_value(s["values"].clone()).unwrap())
                .collect(),
            None => vec![serde_json::from_str(v.attr("data-values").unwrap()).unwrap()],
        };
        for values in series {
            assert_eq!(labels.len(), values.len());
        }
        assert!(["rate", "duration", "count"].contains(&v.attr("data-unit").unwrap()));
    }

    // The tiles, in order; the last three have no weekly series to draw.
    let tiles: Vec<&str> = html
        .select(&sel("section[aria-labelledby=metrics-glance] .metric-tile"))
        .map(|t| t.value().attr("data-tile").unwrap())
        .collect();
    assert_eq!(
        tiles,
        [
            "merged-prs",
            "feature-cycle",
            "followup-rate",
            "ready_to_merge",
            "plan_approval",
            "blocked_on_you",
            "push-to-deploy",
            "review-rounds-p95",
            "flake-rate",
            "stalled"
        ]
    );
    let tile = |key: &str| {
        html.select(&sel(&format!("[data-tile={key}]")))
            .next()
            .unwrap()
    };
    let p95 = tile("review-rounds-p95");
    assert_eq!(
        p95.select(&sel(".metric-tile-value"))
            .next()
            .unwrap()
            .text()
            .collect::<String>(),
        "7"
    );
    assert!(p95.select(&sel("[data-chart]")).next().is_none());
    // A week without samples is a null, a gap charts.js keeps (and marks a value with no
    // neighbour as a dot), never a zero.
    let empty = tile("plan_approval")
        .select(&sel("[data-chart=spark]"))
        .next()
        .unwrap();
    let empty: Vec<Option<f64>> =
        serde_json::from_str(empty.value().attr("data-values").unwrap()).unwrap();
    assert_eq!(empty, [None; 12]);
    // The follow-up sparkline says the weekly table's values, week by week.
    let spark = tile("followup-rate")
        .select(&sel("[data-chart=spark]"))
        .next()
        .unwrap();
    let labels: Vec<String> =
        serde_json::from_str(spark.value().attr("data-labels").unwrap()).unwrap();
    assert_eq!(labels.len(), 12);
    let weeks: Vec<String> = html
        .select(&sel("table.followup-weeks thead th.num"))
        .map(|th| th.text().collect())
        .collect();
    assert_eq!(labels, weeks);
    let rates: Vec<String> = html
        .select(&sel("table.followup-weeks tbody tr:first-child td"))
        .map(|td| td.text().collect())
        .collect();
    let said: Vec<String> = labels
        .iter()
        .zip(&rates)
        .map(|(l, r)| format!("{l} {r}"))
        .collect();
    assert_eq!(
        spark.value().attr("aria-label").unwrap(),
        format!(
            "Linked follow-ups per 1,000 merges, last 12 weeks: {}.",
            said.join(", ")
        )
    );

    // The histogram: 1, 2, 3, 4 and 5+ rounds, with the counts written out.
    let hist = html
        .select(&sel(
            "section[aria-labelledby=metrics-reviews] [data-chart=bars]",
        ))
        .next()
        .unwrap()
        .value();
    assert_eq!(
        hist.attr("data-labels").unwrap(),
        r#"["1 round","2 rounds","3 rounds","4 rounds","5+ rounds"]"#
    );
    assert_eq!(hist.attr("data-values").unwrap(), "[1.0,2.0,0.0,0.0,2.0]");
    assert_eq!(
        hist.attr("aria-label").unwrap(),
        "Pull requests by review rounds: 1 round 1, 2 rounds 2, 3 rounds 0, 4 rounds 0, 5+ rounds 2."
    );
    let written: Vec<String> = html
        .select(&sel("[data-histogram=review-rounds] .counter"))
        .map(|c| c.text().collect())
        .collect();
    assert_eq!(
        written,
        [
            "1 round1",
            "2 rounds2",
            "3 rounds0",
            "4 rounds0",
            "5+ rounds2"
        ]
    );

    // The stage bars name every row of the stage table.
    let bars = html
        .select(&sel(
            "section[aria-labelledby=metrics-stages] [data-chart=bars]",
        ))
        .next()
        .unwrap()
        .value();
    let stages: Vec<String> = serde_json::from_str(bars.attr("data-labels").unwrap()).unwrap();
    let rows: Vec<String> = html
        .select(&sel("section[aria-labelledby=metrics-stages] tbody th"))
        .map(|th| th.text().collect())
        .collect();
    assert_eq!(stages, rows);
    assert!(
        bars.attr("aria-label")
            .unwrap()
            .starts_with("Completed cycle time by stage, average: Created to done No samples")
    );

    // The dark theme: the same charts and data; only the theme tokens differ.
    let csrf = csrf_for(&app, &cookie).await;
    let saved = app
        .router
        .clone()
        .oneshot(
            Request::post("/ui/settings/set")
                .header(header::COOKIE, &cookie)
                .header("HX-Request", "true")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(form(
                    &csrf,
                    &[("scope", "user"), ("key", "ui.theme"), ("value", "dark")],
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(saved.status(), StatusCode::OK);
    let (dark_csp, dark) = get(cookie).await;
    assert_eq!(dark_csp, csp);
    let dark_html = Html::parse_document(&dark);
    assert!(
        dark_html
            .select(&sel("html[data-theme=dark]"))
            .next()
            .is_some()
    );
    assert!(html.select(&sel("html[data-theme=dark]")).next().is_none());
    let markup = |h: &Html| {
        h.select(&sel("[data-chart]"))
            .map(|c| c.html())
            .collect::<Vec<_>>()
    };
    assert_eq!(markup(&dark_html), markup(&html));
}

#[tokio::test]
async fn guardrail_rules_table_sorts_by_blocks_and_flags_overrides() {
    use axle::clock::Clock;
    let app = app().await;
    let cookie = app.login().await;
    let alice = app.agent(INFRA, "mac", "codex").await;
    let task = app.task(&alice, "Guarded", None).await;
    let page = app.get("/ui/metrics", Some(&cookie)).await;
    assert!(
        page.text()
            .contains("No axl check run blocked or overrode a rule in this period."),
        "empty state"
    );

    let rule = |id: &str, status: &str| serde_json::json!({ "id": id, "status": status });
    for rules in [
        vec![rule("migrations", "block"), rule("docs", "override")],
        vec![rule("migrations", "block"), rule("docs", "override")],
        vec![
            rule("migrations", "block"),
            rule("fmt", "block"),
            rule("lint", "pass"),
        ],
        vec![rule("docs", "block"), rule("fmt", "override")],
    ] {
        app.state
            .store
            .append_task_event(&axle::domain::TaskEvent {
                id: uuid::Uuid::now_v7(),
                task_id: task.id,
                at: app.clock.now(),
                actor: Actor::Human,
                kind: axle::domain::TaskEventKind::Checked,
                note: None,
                payload: Some(serde_json::json!({
                    "head": "a",
                    "run_id": uuid::Uuid::now_v7().to_string(),
                    "rules": rules,
                })),
            })
            .await
            .unwrap();
    }
    let page = app
        .get(&format!("/ui/metrics?project={INFRA}"), Some(&cookie))
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let sel = Selector::parse(".guardrail-rules tbody tr").unwrap();
    let rows: Vec<String> = page
        .html()
        .select(&sel)
        .map(|r| {
            shown_text(r, " ")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect();
    assert_eq!(
        rows,
        vec![
            "migrations 3 0",
            "docs 1 2 often overridden: may be too strict",
            "fmt 1 1 often overridden: may be too strict",
        ]
    );
    assert_eq!(
        page.attrs(".guardrail-rules tbody tr", "id"),
        vec!["rule-migrations", "rule-docs", "rule-fmt"]
    );
    for label in ["Blocked", "Overridden", "Reading"] {
        assert!(
            select_texts(&page, ".guardrail-rules th").contains(&label.to_string()),
            "{label}"
        );
    }
}

/// Records a non-release merge into `acme/infra` `days` days before now.
async fn velocity_merge(app: &App, number: i64, days: i64, title: &str) {
    use axle::clock::Clock;
    use axle::delivery::followups::revert_marks;
    use axle::store::DeliveryMergeWrite;
    let merged_at = app.clock.now() - time::Duration::days(days);
    app.state
        .store
        .record_delivery_merge(&DeliveryMergeWrite {
            repo: "acme/infra",
            number,
            title,
            merge_sha: Some(&format!("{number:0>8}abcdef")),
            merged_at,
            merged_by: None,
            is_release: false,
            revert: &revert_marks(title, None, "acme/infra"),
            body_read: false,
            files: &[format!("f{number}.rs")],
            hunks: None,
            base_hunks: None,
            observed_at: None,
            additions: Some(10 * number),
            deletions: Some(number),
            opened_at: Some(merged_at - time::Duration::hours(number)),
        })
        .await
        .unwrap();
}

/// Records a merge-queue event `days` days before now.
async fn queue_event(
    app: &App,
    number: i64,
    kind: axle::store::MergeQueueEventKind,
    reason: Option<&str>,
    days: i64,
) {
    use axle::clock::Clock;
    let key = format!("acme/infra#{number}:{}", kind.as_str());
    app.state
        .store
        .record_merge_queue_event(&axle::store::MergeQueueEventWrite {
            repo: "acme/infra",
            number,
            kind,
            reason,
            head: None,
            at: app.clock.now() - time::Duration::days(days),
            dedupe_key: &key,
        })
        .await
        .unwrap();
}

/// Throughput: merged PRs counted by the conventional type of their title.
#[tokio::test]
async fn throughput_by_type() {
    let app = app().await;
    velocity_merge(&app, 1, 3, "feat: a").await;
    velocity_merge(&app, 2, 2, "fix(ui): b").await;
    velocity_merge(&app, 3, 1, "Revert \"c\"").await;
    // Before the window: not counted.
    velocity_merge(&app, 4, 45, "feat: old").await;
    let cookie = app.login().await;
    let ui = app.get("/ui/metrics?days=30", Some(&cookie)).await;
    assert_eq!(ui.status, StatusCode::OK, "{}", ui.body);
    let html = ui.html();
    let sel = |css: &str| Selector::parse(css).unwrap();
    let value = |css: &str| {
        html.select(&sel(css))
            .next()
            .unwrap_or_else(|| panic!("no {css}"))
            .text()
            .collect::<String>()
            .trim()
            .to_string()
    };
    assert_eq!(
        value("section[aria-labelledby=metrics-throughput] [data-count=merged] .value"),
        "3"
    );
    for ty in ["feat", "fix", "revert"] {
        assert_eq!(
            value(&format!(
                "section[aria-labelledby=metrics-throughput] [data-type={ty}] .value"
            )),
            "1",
            "{ty}"
        );
    }
    assert_eq!(
        value("section[aria-labelledby=metrics-throughput] [data-type=perf] .value"),
        "0"
    );
    // The tile, against the previous period's one merge.
    assert_eq!(value("[data-tile=merged-prs] .metric-tile-value"), "3");
    // Every merge type has its own colour (no colour carries meaning alone, but two types
    // sharing one would make the stack ambiguous): chore and other differ.
    let chart = html
        .select(&sel(
            "[data-chart][aria-describedby=throughput-types-legend]",
        ))
        .next()
        .expect("throughput-types chart");
    let series: Vec<serde_json::Value> =
        serde_json::from_str(chart.value().attr("data-series").unwrap()).unwrap();
    let color = |name: &str| {
        series
            .iter()
            .find(|s| s["name"] == name)
            .unwrap_or_else(|| panic!("no {name} series"))["color"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_ne!(color("chore"), color("other"));
    let mut colors: Vec<_> = series
        .iter()
        .map(|s| s["color"].as_str().unwrap())
        .collect();
    colors.sort_unstable();
    colors.dedup();
    assert_eq!(colors.len(), series.len(), "{series:?}");
}

/// Merge queue: runs, the failure rate and dequeues by reason.
#[tokio::test]
async fn merge_queue_health() {
    use axle::store::MergeQueueEventKind as K;
    let app = app().await;
    queue_event(&app, 1, K::Merged, None, 2).await;
    queue_event(&app, 2, K::Merged, None, 1).await;
    queue_event(&app, 3, K::Dequeued, Some("FAILED_CHECKS"), 1).await;
    let cookie = app.login().await;
    let ui = app.get("/ui/metrics?days=30", Some(&cookie)).await;
    assert_eq!(ui.status, StatusCode::OK, "{}", ui.body);
    let html = ui.html();
    let sel = |css: &str| Selector::parse(css).unwrap();
    let value = |css: &str| {
        html.select(&sel(css))
            .next()
            .unwrap_or_else(|| panic!("no {css}"))
            .text()
            .collect::<String>()
            .trim()
            .to_string()
    };
    let q = "section[aria-labelledby=metrics-queue]";
    assert_eq!(value(&format!("{q} [data-count=runs] .value")), "3");
    assert_eq!(
        value(&format!("{q} [data-count=failure-rate] .value")),
        "33%"
    );
    let reasons: Vec<String> = html
        .select(&sel(&format!("{q} table.queue-reasons tbody tr")))
        .map(|r| {
            r.text()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect();
    assert_eq!(reasons, ["failed checks 1"]);
}

/// Every chart with more than one series names each series in words beside its swatch, and
/// the series palette is set in the light and both dark themes.
#[tokio::test]
async fn coloured_series_have_words() {
    use axle::store::MergeQueueEventKind as K;
    let app = app().await;
    let alice = app.agent(INFRA, "mac", "codex").await;
    let task = app.task(&alice, "In progress", None).await;
    app.claim(&alice, task.id).await;
    velocity_merge(&app, 1, 3, "feat: a").await;
    velocity_merge(&app, 2, 10, "fix: b").await;
    queue_event(&app, 1, K::Merged, None, 2).await;
    queue_event(&app, 3, K::Dequeued, Some("FAILED_CHECKS"), 1).await;
    app.clock.advance(time::Duration::hours(1));
    let cookie = app.login().await;
    let ui = app.get("/ui/metrics?days=30", Some(&cookie)).await;
    assert_eq!(ui.status, StatusCode::OK, "{}", ui.body);
    let html = ui.html();
    let sel = |css: &str| Selector::parse(css).unwrap();
    let mut multi = 0;
    for chart in html.select(&sel("[data-chart]")) {
        let Some(series) = chart.value().attr("data-series") else {
            continue;
        };
        let series: Vec<serde_json::Value> = serde_json::from_str(series).unwrap();
        if series.len() < 2 {
            continue;
        }
        multi += 1;
        let id = chart.value().attr("aria-describedby").expect("legend id");
        let legend = html
            .select(&sel(&format!("#{id}")))
            .next()
            .unwrap_or_else(|| panic!("no legend #{id}"));
        let names: Vec<String> = legend
            .select(&sel("li"))
            .map(|li| li.text().collect::<String>().trim().to_string())
            .collect();
        let label = chart.value().attr("aria-label").unwrap();
        for s in &series {
            let name = s["name"].as_str().unwrap();
            assert!(names.iter().any(|n| n == name), "{id}: {name} in {names:?}");
            assert!(label.contains(name), "{id}: aria-label names {name}");
            let color = s["color"].as_str().unwrap();
            let swatch = format!("li .swatch[data-color=\"{color}\"]");
            assert!(
                legend.select(&sel(&swatch)).next().is_some(),
                "{id}: {color}"
            );
        }
    }
    assert!(multi >= 6, "{multi} multi-series charts");
    let css = include_str!("../../static/app.css");
    for n in 1..=6 {
        let token = format!("--chart-{n}:");
        assert_eq!(
            css.matches(&token).count(),
            3,
            "{token} in light and both dark blocks"
        );
    }
}

/// A tile's sparkline: its labels, values, unit and aria-label.
fn tile_spark(html: &Html, key: &str) -> (Vec<String>, Vec<Option<f64>>, String, String) {
    let sel = Selector::parse(&format!("[data-tile={key}] [data-chart=spark]")).unwrap();
    let spark = html
        .select(&sel)
        .next()
        .unwrap_or_else(|| panic!("no {key} spark"));
    let v = spark.value();
    assert_eq!(v.attr("role"), Some("img"));
    (
        serde_json::from_str(v.attr("data-labels").unwrap()).unwrap(),
        serde_json::from_str(v.attr("data-values").unwrap()).unwrap(),
        v.attr("data-unit").unwrap().to_string(),
        v.attr("aria-label").unwrap().to_string(),
    )
}

/// The Merged PRs tile draws merges per week over 12 weeks, whatever the period.
#[tokio::test]
async fn merged_prs_tile_has_a_12_week_sparkline() {
    let app = app().await;
    velocity_merge(&app, 1, 3, "feat: a").await;
    velocity_merge(&app, 2, 10, "fix: b").await;
    velocity_merge(&app, 3, 80, "feat: old").await;
    let cookie = app.login().await;
    let ui = app.get("/ui/metrics?days=7", Some(&cookie)).await;
    assert_eq!(ui.status, StatusCode::OK, "{}", ui.body);
    let (labels, values, unit, label) = tile_spark(&ui.html(), "merged-prs");
    assert_eq!(labels.len(), 12);
    let mut want = [Some(0.0); 12];
    want[0] = Some(1.0);
    want[10] = Some(1.0);
    want[11] = Some(1.0);
    assert_eq!(values, want);
    assert_eq!(unit, "count");
    assert!(
        label.starts_with("Merged PRs per week, last 12 weeks:"),
        "{label}"
    );
}

/// The Feature cycle time tile draws the weekly p50, a gap for a week with no feature.
#[tokio::test]
async fn feature_cycle_tile_has_a_12_week_sparkline() {
    let app = app().await;
    let alice = app.agent(INFRA, "mac", "codex").await;
    let feature = app.task(&alice, "Feature", None).await;
    app.claim(&alice, feature.id).await;
    app.state
        .delivery
        .link_pr(
            Caller::Agent(&alice),
            feature.id,
            "https://github.com/acme/platform-infra/pull/7",
        )
        .await
        .unwrap();
    app.clock.advance(time::Duration::hours(5));
    app.state
        .tasks
        .complete(
            &alice,
            feature.id,
            Completion {
                summary: "done".into(),
                ..Completion::default()
            },
        )
        .await
        .unwrap();
    app.clock.advance(time::Duration::days(2));
    let cookie = app.login().await;
    let ui = app.get("/ui/metrics?days=30", Some(&cookie)).await;
    assert_eq!(ui.status, StatusCode::OK, "{}", ui.body);
    let (labels, values, unit, label) = tile_spark(&ui.html(), "feature-cycle");
    assert_eq!(labels.len(), 12);
    let mut want = [None; 12];
    want[11] = Some(5.0 * 3_600.0);
    assert_eq!(values, want);
    assert_eq!(unit, "duration");
    assert!(
        label.starts_with("Feature cycle time p50, last 12 weeks:"),
        "{label}"
    );
    assert!(label.contains("No samples"), "{label}");
}

/// Reading 12 weeks for the sparkline leaves the previous period at one period.
#[tokio::test]
async fn sparkline_window_leaves_the_previous_period_alone() {
    let app = app().await;
    velocity_merge(&app, 1, 3, "feat: a").await;
    velocity_merge(&app, 2, 10, "fix: b").await;
    velocity_merge(&app, 3, 40, "feat: older").await;
    let cookie = app.login().await;
    let ui = app.get("/ui/metrics?days=7", Some(&cookie)).await;
    assert_eq!(ui.status, StatusCode::OK, "{}", ui.body);
    let html = ui.html();
    let sel = |css: &str| Selector::parse(css).unwrap();
    let text = |css: &str| {
        html.select(&sel(css))
            .next()
            .unwrap_or_else(|| panic!("no {css}"))
            .text()
            .collect::<String>()
            .trim()
            .to_string()
    };
    assert_eq!(text("[data-tile=merged-prs] .metric-tile-value"), "1");
    // One merge now against the one 10 days ago; the one 40 days ago is only in the spark.
    assert_eq!(
        text("[data-tile=merged-prs] .metric-tile-change"),
        "no change"
    );
    let (_, values, _, _) = tile_spark(&html, "merged-prs");
    assert_eq!(values[6], Some(1.0), "{values:?}");
    let throughput = html
        .select(&sel(
            "section[aria-labelledby=metrics-throughput] [data-chart]",
        ))
        .next()
        .unwrap();
    let weeks: Vec<String> =
        serde_json::from_str(throughput.value().attr("data-labels").unwrap()).unwrap();
    assert_eq!(weeks.len(), 1, "{weeks:?}");
}

/// A feature released 2 hours after its merge shows the wait as its own series; a project
/// without a Released stage keeps the six series.
#[tokio::test]
async fn feature_time_chart_shows_merged_waiting_for_release() {
    use super::stage_board::{delivering, set_stages};
    use axle::domain::DeliveryStage::{InPr, Merged, Released};
    let app = app().await;
    let alice = app.agent(INFRA, "mac", "codex").await;
    set_stages(&app, &alice, &[InPr, Merged, Released]).await;
    let task = delivering(
        &app,
        &alice,
        "Released feature",
        "https://github.com/acme/platform-infra/pull/1",
    )
    .await;
    app.clock.advance(time::Duration::hours(1));
    app.state.delivery.advance(task.id).await.unwrap();
    app.clock.advance(time::Duration::hours(2));
    app.state.delivery.advance(task.id).await.unwrap();
    let bob = app.agent(WEB_APP, "mac", "codex").await;
    set_stages(&app, &bob, &[InPr, Merged]).await;
    let task = delivering(
        &app,
        &bob,
        "Merged feature",
        "https://github.com/acme/web-app/pull/2",
    )
    .await;
    app.clock.advance(time::Duration::hours(1));
    app.state.delivery.advance(task.id).await.unwrap();
    app.clock.advance(time::Duration::minutes(1));

    let cookie = app.login().await;
    let sel = |css: &str| Selector::parse(css).unwrap();
    let chart = |project: &str| {
        let (app, cookie) = (&app, &cookie);
        let url = format!("/ui/metrics?project={project}&days=30");
        async move {
            let ui = app.get(&url, Some(cookie)).await;
            assert_eq!(ui.status, StatusCode::OK, "{}", ui.body);
            ui.html()
        }
    };
    let html = chart(INFRA).await;
    let c = html
        .select(&sel("[data-chart][aria-describedby=feature-time-legend]"))
        .next()
        .unwrap();
    let series: Vec<serde_json::Value> =
        serde_json::from_str(c.value().attr("data-series").unwrap()).unwrap();
    let wait = series
        .iter()
        .find(|s| s["name"] == "Merged, waiting for release")
        .expect("the series");
    assert_eq!(wait["color"], "chart-5");
    assert!(
        c.value()
            .attr("aria-label")
            .unwrap()
            .contains("Merged, waiting for release")
    );
    let legend: Vec<String> = html
        .select(&sel("#feature-time-legend li"))
        .filter(|li| {
            li.select(&sel(".swatch[data-color=\"chart-5\"]"))
                .next()
                .is_some()
        })
        .map(|li| li.text().collect::<String>().trim().to_string())
        .collect();
    assert_eq!(legend, ["Merged, waiting for release"]);
    let row = html
        .select(&sel("table.feature-time-weeks tbody tr"))
        .find(|tr| tr.text().any(|t| t == "Merged, waiting for release"))
        .expect("weekly row");
    assert!(row.text().any(|t| t == "2h 0m"), "{}", row.html());

    let html = chart(WEB_APP).await;
    let c = html
        .select(&sel("[data-chart][aria-describedby=feature-time-legend]"))
        .next()
        .unwrap();
    let series: Vec<serde_json::Value> =
        serde_json::from_str(c.value().attr("data-series").unwrap()).unwrap();
    assert_eq!(series.len(), 6);
    let names: Vec<String> = html
        .select(&sel("#feature-time-legend li"))
        .map(|li| li.text().collect::<String>().trim().to_string())
        .collect();
    assert!(!names.iter().any(|n| n == "Merged, waiting for release"));
}

/// Line charts name each series at its line's end; equal last values (p50 = p90 = 0)
/// must not overprint, so the script lifts a label within `LABEL_GAP` of the one below
/// instead of writing it at the raw position of its last value.
#[test]
fn line_end_labels_keep_apart() {
    let js = include_str!("../../static/charts.js");
    assert!(js.contains("const LABEL_GAP = 12;"), "a 12 px gap");
    assert!(
        js.contains("Math.min(e.py, below - LABEL_GAP * devicePixelRatio)"),
        "a label is lifted clear of the one below"
    );
    assert!(
        !js.contains(r#"fillText(s.name, px, u.valToPos(s.data[i], "y", true))"#)
            && !js.contains(r#"const py = u.valToPos(s.data[i], "y", true);"#),
        "fillText no longer takes the raw last-value position"
    );
}

/// Twelve weekly labels at 390 px overprinted: the wrap slot came from the element's
/// width (not the plot's) with a 6-character floor, and every label was drawn. Labels now
/// wrap to the plot width with a 3-character floor and, where even that collides, only
/// every step-th is drawn, counted back from the newest.
#[test]
fn x_labels_wrap_and_thin_to_fit() {
    let js = include_str!("../../static/charts.js");
    assert!(js.contains("const MIN_SLOT = 3;"), "a 3-character floor");
    assert!(
        js.contains("const per = (width - yAxis - padRight) / labels.length;"),
        "the slot comes from the plot width"
    );
    assert!(
        js.contains("splits: () => shown"),
        "the axis draws only the shown labels"
    );
    assert!(
        !js.contains("splits: () => x"),
        "every label is no longer drawn"
    );
    assert!(!js.contains("/ 7), 6)"), "the 6-character floor is gone");
}

/// Series that touch are told apart: in every multi-series chart, each pair of series next
/// to each other in `data-series` (neighbours in a stack, a legend and the end labels), and
/// every pair with red (blocked or failed), differ by at least CIE76 deltaE 32 in the light
/// and both dark themes. Rose once sat 30 from red.
#[tokio::test]
async fn series_that_touch_are_told_apart() {
    use super::contrast::{delta_e, themes, token};
    use axle::store::MergeQueueEventKind as K;
    let app = app().await;
    let alice = app.agent(INFRA, "mac", "codex").await;
    let task = app.task(&alice, "In progress", None).await;
    app.claim(&alice, task.id).await;
    velocity_merge(&app, 1, 3, "feat: a").await;
    velocity_merge(&app, 2, 10, "fix: b").await;
    queue_event(&app, 1, K::Merged, None, 2).await;
    queue_event(&app, 3, K::Dequeued, Some("FAILED_CHECKS"), 1).await;
    app.clock.advance(time::Duration::hours(1));
    let cookie = app.login().await;
    let ui = app.get("/ui/metrics?days=30", Some(&cookie)).await;
    assert_eq!(ui.status, StatusCode::OK, "{}", ui.body);
    let html = ui.html();
    let mut multi = 0;
    for chart in html.select(&Selector::parse("[data-chart]").unwrap()) {
        let Some(series) = chart.value().attr("data-series") else {
            continue;
        };
        let series: Vec<serde_json::Value> = serde_json::from_str(series).unwrap();
        let colours: Vec<&str> = series
            .iter()
            .map(|s| s["color"].as_str().unwrap())
            .collect();
        if colours.len() < 2 {
            continue;
        }
        multi += 1;
        let mut pairs: Vec<(&str, &str)> = colours.windows(2).map(|w| (w[0], w[1])).collect();
        if colours.contains(&"sig-red") {
            pairs.extend(
                colours
                    .iter()
                    .filter(|c| **c != "sig-red")
                    .map(|c| (*c, "sig-red")),
            );
        }
        let label = chart.value().attr("aria-label").unwrap_or_default();
        for (which, theme) in themes() {
            for &(a, b) in &pairs {
                let d = delta_e(token(&theme, a, which), token(&theme, b, which));
                assert!(
                    d >= 32.0,
                    "{which}: --{a} next to --{b} is deltaE {d:.1}, needs 32 ({label})"
                );
            }
        }
    }
    assert!(multi >= 6, "{multi} multi-series charts");
}
