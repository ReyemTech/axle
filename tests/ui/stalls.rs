//! "Stalled" cards in Needs you: a quiet delegation and a quiet claimed task, each with its
//! actions (Re-dispatch for a delegation only, Release, and Needs you's Snooze and
//! Dismiss), all behind CSRF.

use super::*;
use axle::clock::Clock;
use axle::store::{DelegationActivity, DelegationDispatch, DelegationStatus};

async fn dispatch(app: &App, by: &Resolved) -> axle::store::Delegation {
    let d = app
        .state
        .store
        .record_delegation(&DelegationDispatch {
            session: by.session.id,
            agent: by.agent.id,
            project: by.agent.project_id,
            call_id: Some("c1"),
            description: "<i>review</i> the store",
            brief: "go",
            model: None,
            subagent_type: Some("Explore"),
            isolation: None,
            task_hints: &[],
            launch: None,
            now: app.clock.now(),
        })
        .await
        .unwrap();
    app.state
        .store
        .delegation_activity(&DelegationActivity {
            session: by.session.id,
            harness_agent_id: "ag-1",
            agent_type: None,
            tool: Some("Grep"),
            start: false,
            finish: false,
            reopen: false,
            output_path: None,
            now: app.clock.now(),
        })
        .await
        .unwrap();
    d
}

fn stalled(page: &Page) -> Vec<String> {
    select_texts(page, "[data-need=\"stalled\"] .card-title")
}

#[tokio::test]
async fn stalled_work_shows_in_needs_you_with_its_actions() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let t = app.task(&a, "rotate keys", None).await;
    app.claim(&a, t.id).await;
    let d = dispatch(&app, &a).await;
    assert_eq!(d.task_id, Some(t.id));
    app.clock.advance(time::Duration::minutes(29));
    let page = app.get("/ui/board", Some(&cookie)).await;
    assert!(stalled(&page).is_empty(), "under the 30 minutes");

    app.clock.advance(time::Duration::minutes(1));
    let page = app.get("/ui/needs", Some(&cookie)).await;
    // Equally quiet: the older id (the task) first.
    assert_eq!(stalled(&page), ["rotate keys", "<i>review</i> the store"]);
    assert!(
        !page.body.contains("<i>review</i>"),
        "agent text is escaped"
    );
    let labels = select_texts(&page, "[data-need=\"stalled\"] .need-what");
    assert_eq!(labels, ["Stalled", "Stalled"]);
    let previews = select_texts(&page, "[data-need=\"stalled\"] .need-preview");
    assert_eq!(
        previews,
        [
            "Claimed task · No activity for 30m (stall after 30m)",
            "Subagent, Explore, last tool Grep · No activity for 30m (stall after 30m)"
        ]
    );
    // A delegation offers all three actions; a task has no brief to re-dispatch.
    let actions = |kind: &str, id: String| {
        let sel = Selector::parse(&format!("form[action^=\"/ui/stalls/{kind}/{id}/\"]")).unwrap();
        page.html()
            .select(&sel)
            .map(|f| {
                f.value()
                    .attr("action")
                    .unwrap()
                    .rsplit('/')
                    .next()
                    .unwrap()
                    .to_string()
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        actions("delegation", d.id.to_string()),
        ["redispatch", "release"]
    );
    assert_eq!(actions("task", t.id.to_string()), ["release"]);
    // One Dismiss per card: Needs you's own.
    assert_eq!(
        select_texts(&page, "[data-need=\"stalled\"] button.need-dismiss"),
        ["Dismiss", "Dismiss"]
    );
    let key = format!("stalled:delegation:{}", d.id);
    let fp = input_value(
        &page,
        &format!(
            "form[action=\"/ui/needs/hide\"]:has(input[value=\"{key}\"]) input[name=fingerprint]"
        ),
    );

    // Without the CSRF token, nothing happens.
    let path = "/ui/needs/hide";
    let fields = [
        ("key", key.as_str()),
        ("fingerprint", fp.as_str()),
        ("for", "dismiss"),
        ("back", "/ui/board"),
    ];
    let refused = app
        .post_form(path, Some(&cookie), &form("nope", &fields))
        .await;
    assert_ne!(refused.status, StatusCode::SEE_OTHER);
    let csrf = csrf_for(&app, &cookie).await;

    // Dismiss hides it until new activity.
    let done = app
        .post_form(path, Some(&cookie), &form(&csrf, &fields))
        .await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    assert_eq!(done.location.as_deref(), Some("/ui/board#needs-you"));
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(stalled(&page), ["rotate keys"]);
    assert_eq!(
        select_texts(&page, "[data-hidden=dismissed] .card-title"),
        ["<i>review</i> the store"]
    );

    // Re-dispatch posts the human's note in the task thread.
    let p = app
        .post_form(
            &format!("/ui/stalls/delegation/{}/redispatch", d.id),
            Some(&cookie),
            &form(&csrf, &[("back", "/ui/")]),
        )
        .await;
    assert_eq!(p.location.as_deref(), Some("/ui/#needs-you"));
    let thread = app.state.store.task_thread(t.id).await.unwrap();
    assert!(
        thread
            .last()
            .unwrap()
            .body
            .contains(&format!("delegation_get {}", d.id))
    );
    // A task cannot be re-dispatched; an unknown kind is not found.
    let p = app
        .post_form(
            &format!("/ui/stalls/task/{}/redispatch", t.id),
            Some(&cookie),
            &form(&csrf, &[]),
        )
        .await;
    assert_ne!(p.status, StatusCode::SEE_OTHER);
    let p = app
        .post_form(
            &format!("/ui/stalls/bogus/{}/release", t.id),
            Some(&cookie),
            &form(&csrf, &[]),
        )
        .await;
    assert_eq!(p.status, StatusCode::NOT_FOUND);

    // Release: the delegation is marked lost, the task released.
    let p = app
        .post_form(
            &format!("/ui/stalls/delegation/{}/release", d.id),
            Some(&cookie),
            &form(&csrf, &[]),
        )
        .await;
    assert_eq!(p.status, StatusCode::SEE_OTHER);
    let got = app
        .state
        .store
        .get_delegation(d.id, app.clock.now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.status, DelegationStatus::Lost);
    let p = app
        .post_form(
            &format!("/ui/stalls/task/{}/release", t.id),
            Some(&cookie),
            &form(&csrf, &[]),
        )
        .await;
    assert_eq!(p.status, StatusCode::SEE_OTHER);
    let task = app.state.store.get_task(t.id).await.unwrap().unwrap();
    assert_eq!(task.status, TaskStatus::Open);
    let page = app.get("/ui/board", Some(&cookie)).await;
    assert!(stalled(&page).is_empty());
}

/// A stall dismissed before Needs you had hides (moved by the migration as `before:<time>`)
/// stays hidden while the work is quiet, and comes back after new activity.
#[tokio::test]
async fn a_migrated_stall_dismissal_holds_until_new_activity() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let d = dispatch(&app, &a).await;
    app.clock.advance(time::Duration::minutes(31));
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(stalled(&page), ["<i>review</i> the store"]);
    let at = app.clock.now();
    app.state
        .store
        .set_needs_you_hide(
            &axle::store::NeedsYouHide {
                card_key: format!("stalled:delegation:{}", d.id),
                fingerprint: format!(
                    "before:{}",
                    at.format(&time::format_description::well_known::Rfc3339)
                        .unwrap()
                ),
                until: None,
                created_at: at,
            },
            None,
        )
        .await
        .unwrap();
    app.clock.advance(time::Duration::hours(3));
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert!(stalled(&page).is_empty(), "still quiet: dismissed");
    // New activity, then quiet again: back, and the old row is pruned.
    app.state
        .store
        .delegation_activity(&DelegationActivity {
            session: a.session.id,
            harness_agent_id: "ag-1",
            agent_type: None,
            tool: Some("Grep"),
            start: false,
            finish: false,
            reopen: false,
            output_path: None,
            now: app.clock.now(),
        })
        .await
        .unwrap();
    app.clock.advance(time::Duration::minutes(31));
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(stalled(&page), ["<i>review</i> the store"]);
    assert!(app.state.store.needs_you_hides().await.unwrap().is_empty());
}
