//! Delivery stage columns on the board (`ui.board_delivery_layout = stages`; the default
//! single Shipping column is tested in `board`).

use super::*;
use axle::domain::DeliveryStage::{self, Deployed, InPr, Merged, Released};

const WEB: &str = "github.com/acme/web";
const SHOP: &str = "github.com/acme/shop";

pub(super) async fn set_stages(app: &App, agent: &Resolved, stages: &[DeliveryStage]) {
    let project = app
        .state
        .store
        .get_project(agent.agent.project_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    app.state
        .delivery
        .set_stages(&project, stages.to_vec())
        .await
        .unwrap();
}

/// Puts the board in `layout` (`single` or `stages`) in the owner's defaults.
pub(super) async fn set_layout(app: &App, layout: &str) {
    axle::service::settings::set(
        &*app.state.store,
        axle::clock::Clock::now(&*app.clock),
        axle::settings::SettingScope::User,
        "ui.board_delivery_layout",
        &serde_json::json!(layout),
    )
    .await
    .unwrap();
}

/// A task with a linked PR, completed into `delivering`.
pub(super) async fn delivering(app: &App, by: &Resolved, title: &str, pr: &str) -> Task {
    let task = app.task(by, title, None).await;
    deliver(app, by, task, pr).await
}

/// `task` claimed by `by`, its PR linked, and completed into `delivering`.
pub(super) async fn deliver(app: &App, by: &Resolved, task: Task, pr: &str) -> Task {
    app.claim(by, task.id).await;
    app.state
        .delivery
        .link_pr(Caller::Agent(by), task.id, pr)
        .await
        .unwrap();
    let done = app
        .state
        .tasks
        .complete(
            by,
            task.id,
            Completion {
                summary: "done".into(),
                ..Completion::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(done.status, TaskStatus::Delivering);
    done
}

fn column_names(page: &Page) -> Vec<String> {
    select_texts(page, ".column > header h2")
}

async fn two_projects() -> (App, String, Resolved, Resolved) {
    let app = app().await;
    let cookie = app.login().await;
    let web = app.agent(WEB, "mac", "claude-code").await;
    let shop = app.agent(SHOP, "mac", "claude-code").await;
    set_stages(&app, &web, &[InPr, Merged]).await;
    set_layout(&app, "stages").await;
    (app, cookie, web, shop)
}

#[tokio::test]
async fn stage_columns_per_project() {
    let (app, cookie, web, shop) = two_projects().await;
    set_stages(&app, &shop, &[Released]).await;
    let web_id = web.agent.project_id.unwrap();

    let filtered = app
        .get(&format!("/ui/board?project={web_id}"), Some(&cookie))
        .await;
    assert_eq!(
        column_names(&filtered),
        [
            "Open", "Claimed", "Blocked", "Review", "In PR", "Merged", "Done"
        ]
    );
    let all = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(
        column_names(&all),
        [
            "Open", "Claimed", "Blocked", "Review", "In PR", "Merged", "Released", "Done"
        ]
    );
}

#[tokio::test]
async fn compact_rows_keep_stage_and_pr_chips() {
    let (app, cookie, web, _shop) = two_projects().await;
    set_stages(&app, &web, &[InPr, Merged]).await;
    delivering(&app, &web, "web work", "https://github.com/acme/web/pull/4").await;
    let set = app
        .get("/ui/board/density?set=compact", Some(&cookie))
        .await;
    let both = format!("{cookie}; {}", cookie_pair(&set.set_cookie.unwrap()));
    let page = app.get("/ui/board", Some(&both)).await;
    let row = "article.card[data-density=\"compact\"]";
    assert_eq!(select_texts(&page, &format!("{row} .pr-chip")), ["PR #4"]);
    assert_eq!(
        select_texts(&page, &format!("{row} .stage-word")),
        ["In PR"]
    );
}

#[tokio::test]
async fn task_sits_in_own_column() {
    let (app, cookie, web, shop) = two_projects().await;
    // The task reaches `in_pr` while the shop has it enabled, then the shop narrows to
    // Released only.
    set_stages(&app, &shop, &[InPr, Released]).await;
    delivering(
        &app,
        &shop,
        "shop work",
        "https://github.com/acme/shop/pull/3",
    )
    .await;
    set_stages(&app, &shop, &[Released]).await;
    delivering(&app, &web, "web work", "https://github.com/acme/web/pull/4").await;

    let page = app.get("/ui/board", Some(&cookie)).await;
    let html = page.html();
    let sections = Selector::parse("section.column").unwrap();
    let titles = Selector::parse(".card-title").unwrap();
    let in_column = |stage: &str| -> Vec<String> {
        html.select(&sections)
            .filter(|c| c.value().attr("data-stage") == Some(stage))
            .flat_map(|c| {
                c.select(&titles)
                    .map(|t| t.text().collect::<String>().trim().to_string())
                    .collect::<Vec<_>>()
            })
            .collect()
    };
    assert_eq!(in_column("in_pr"), ["web work"]);
    assert_eq!(in_column("released"), ["shop work"]);
    assert_eq!(
        select_texts(&page, ".waiting-for"),
        ["waiting for Released"]
    );
    for status in ["open", "claimed", "blocked", "review", "done"] {
        let cards =
            Selector::parse(&format!("section.column[data-status={status}] .card")).unwrap();
        assert_eq!(html.select(&cards).count(), 0, "{status}");
    }
}

#[tokio::test]
async fn spanning_task_sits_in_a_column_the_board_has() {
    let (app, cookie, web, shop) = two_projects().await;
    set_stages(&app, &web, &[InPr, Merged, Released, Deployed]).await;
    set_stages(&app, &shop, &[Merged, Deployed]).await;
    let shop_id = shop.agent.project_id.unwrap();
    let early = delivering(&app, &web, "early", "https://github.com/acme/web/pull/4").await;
    let late = delivering(&app, &web, "late", "https://github.com/acme/web/pull/5").await;
    app.state.delivery.advance(late.id).await.unwrap();
    app.state.delivery.advance(late.id).await.unwrap();
    for t in [&early, &late] {
        app.state
            .tasks
            .add_projects(Caller::Human, t.id, &[shop_id])
            .await
            .unwrap();
    }

    // The shop board has no In PR or Released column: a web task sits in the nearest
    // shop stage at or below its own, keeping its own stage word, or else in Review.
    let page = app
        .get(&format!("/ui/board?project={shop_id}"), Some(&cookie))
        .await;
    let html = page.html();
    let titles = Selector::parse(".card-title").unwrap();
    let in_column = |attr: &str, value: &str| -> Vec<String> {
        let sel = Selector::parse(&format!("section.column[{attr}={value}]")).unwrap();
        html.select(&sel)
            .flat_map(|c| {
                c.select(&titles)
                    .map(|t| t.text().collect::<String>().trim().to_string())
                    .collect::<Vec<_>>()
            })
            .collect()
    };
    assert_eq!(in_column("data-stage", "merged"), ["late"]);
    assert_eq!(in_column("data-status", "review"), ["early"]);
    let words = select_texts(&page, ".state .stage-word");
    assert!(words.contains(&"Released".to_string()), "{words:?}");
}

#[tokio::test]
async fn empty_stage_column_sentence() {
    let (app, cookie, _web, _shop) = two_projects().await;
    let page = app.get("/ui/board", Some(&cookie)).await;
    let empties = select_texts(&page, "section.column[data-stage] .empty");
    assert_eq!(
        empties,
        ["Nothing waiting for merge", "Nothing waiting for release"]
    );
}

#[tokio::test]
async fn card_pr_chip_and_short_id() {
    let (app, cookie, web, _shop) = two_projects().await;
    delivering(
        &app,
        &web,
        "web work",
        "https://github.com/acme/web/pull/12",
    )
    .await;
    let page = app.get("/ui/board", Some(&cookie)).await;
    let html = page.html();
    let link = Selector::parse("a[href=\"https://github.com/acme/web/pull/12\"]").unwrap();
    let a = html.select(&link).next().expect("PR chip");
    assert_eq!(a.text().collect::<String>(), "PR #12");
    assert_eq!(a.value().attr("rel"), Some("noopener noreferrer"));
    assert_eq!(a.value().attr("target"), Some("_blank"));
    let ids = select_texts(&page, ".short-id");
    assert!(ids.iter().any(|t| t.starts_with("axl-")), "{ids:?}");
    assert_eq!(select_texts(&page, ".state .stage-word"), ["In PR"]);
}

#[tokio::test]
async fn stage_column_head_reads_label_dot_count() {
    let (app, cookie, web, _shop) = two_projects().await;
    delivering(
        &app,
        &web,
        "web work",
        "https://github.com/acme/web/pull/12",
    )
    .await;
    let page = app.get("/ui/board", Some(&cookie)).await;
    let html = page.html();
    let head = Selector::parse("section.column[data-stage=in_pr] > header").unwrap();
    let text: Vec<String> = html
        .select(&head)
        .next()
        .unwrap()
        .text()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(String::from)
        .collect();
    assert_eq!(text.join(" "), "In PR · 1");
}

#[tokio::test]
async fn stranded_delivering_task_sits_in_review() {
    let app = app().await;
    let cookie = app.login().await;
    let web = app.agent(WEB, "mac", "claude-code").await;
    set_layout(&app, "stages").await;
    let task = app.task(&web, "stranded", None).await;
    // Stages are off, so no path produces this; force the row.
    sqlx::query("UPDATE tasks SET status = 'delivering' WHERE id = ?")
        .bind(task.id.to_string())
        .execute(&app.pool)
        .await
        .unwrap();
    let page = app.get("/ui/board", Some(&cookie)).await;
    let html = page.html();
    let sel = Selector::parse("section.column[data-status=review] .card .state .status").unwrap();
    let words: Vec<String> = html
        .select(&sel)
        .map(|e| e.text().collect::<String>())
        .collect();
    assert_eq!(words, ["delivering"]);
}

#[tokio::test]
async fn no_stages_board_unchanged() {
    let app = app().await;
    let cookie = app.login().await;
    let web = app.agent(WEB, "mac", "claude-code").await;
    app.task(&web, "plain", None).await;
    let page = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(
        column_names(&page),
        ["Open", "Claimed", "Blocked", "Review", "Done"]
    );
}

#[tokio::test]
async fn stage_column_sorts_by_priority() {
    let (app, cookie, web, _shop) = two_projects().await;
    let normal = app.task(&web, "normal", None).await;
    deliver(&app, &web, normal, "https://github.com/acme/web/pull/1").await;
    let high = app.task(&web, "high", None).await;
    app.state
        .tasks
        .set_priority(Caller::Human, high.id, axle::domain::Priority::High)
        .await
        .unwrap();
    deliver(&app, &web, high, "https://github.com/acme/web/pull/2").await;
    let page = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, "section.column[data-stage=in_pr] .card-title"),
        ["high", "normal"]
    );
}

#[tokio::test]
async fn shipping_tags_say_why_stuck() {
    let app = app().await;
    let cookie = app.login().await;
    let web = app.agent(WEB, "mac", "claude-code").await;
    let shop = app.agent(SHOP, "mac", "claude-code").await;
    set_stages(&app, &web, &[InPr, Merged]).await;
    set_stages(&app, &shop, &[InPr, Merged, Released]).await;
    // The shop records no releases at all.
    let mut d = app
        .state
        .store
        .get_project_delivery(shop.agent.project_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    d.release_source = axle::domain::ReleaseSource::None;
    app.state
        .store
        .set_project_delivery(&d, None, None)
        .await
        .unwrap();
    delivering(
        &app,
        &web,
        "plain merge",
        "https://github.com/acme/web/pull/3",
    )
    .await;
    delivering(
        &app,
        &web,
        "closed work",
        "https://github.com/acme/web/pull/4",
    )
    .await;
    let merged = delivering(
        &app,
        &shop,
        "merged work",
        "https://github.com/acme/shop/pull/5",
    )
    .await;
    app.state.delivery.advance(merged.id).await.unwrap();
    app.state
        .store
        .update_pr_snapshot(
            &axle::store::PrSnapshot {
                repo: "acme/web".into(),
                number: 4,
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
            },
            axle::clock::Clock::now(&*app.clock),
        )
        .await
        .unwrap();

    let page = app.get("/ui/board", Some(&cookie)).await;
    let shipping = "section.column[data-shipping]";
    let titles = select_texts(&page, &format!("{shipping} .card-title"));
    let tags = select_texts(&page, &format!("{shipping} .ship-tag"));
    let of = |title: &str| {
        let i = titles.iter().position(|t| t == title).unwrap();
        (i, tags[i].clone())
    };
    let (closed, closed_tag) = of("closed work");
    let (stuck, stuck_tag) = of("merged work");
    let (plain, plain_tag) = of("plain merge");
    assert_eq!(closed_tag, "stuck · PRs closed");
    assert_eq!(stuck_tag, "stuck · no releases");
    assert_eq!(plain_tag, "needs your merge");
    // They need you, so they sort with (before) the cards waiting for a merge.
    assert!(closed < plain && stuck < plain, "{titles:?}");
    assert_eq!(
        select_texts(&page, &format!("{shipping} [data-chip=ship-stuck]")).len(),
        2
    );
    // The Key explains them.
    let key = select_texts(&page, ".key-list dt");
    assert!(
        key.iter().any(|k| k.contains("stuck · PRs closed")),
        "{key:?}"
    );
}
