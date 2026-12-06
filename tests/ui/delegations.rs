//! Delegations in the UI: the task page's Delegations section (status chips with their
//! word), and the Overview's last activity and tool per agent.

use super::*;
use axle::clock::Clock;
use axle::store::{Delegation, DelegationActivity, DelegationDispatch, DelegationLaunch};

async fn dispatch(app: &App, by: &Resolved, call: &str, description: &str) -> Delegation {
    app.state
        .store
        .record_delegation(&DelegationDispatch {
            session: by.session.id,
            agent: by.agent.id,
            project: by.agent.project_id,
            call_id: Some(call),
            description,
            brief: "go",
            model: Some("opus"),
            subagent_type: Some("Explore"),
            isolation: None,
            task_hints: &[],
            launch: Some(DelegationLaunch {
                harness_agent_id: Some(call),
                output_path: Some("/tmp/out <b>x</b>"),
                completed: false,
            }),
            now: app.clock.now(),
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn the_task_page_lists_delegations_with_status_words() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let t = app.task(&a, "rotate keys", None).await;
    let page = app.get(&format!("/ui/tasks/{}", t.id), Some(&cookie)).await;
    assert!(
        page.text()
            .contains("No subagents dispatched for this task yet")
    );

    app.claim(&a, t.id).await;
    // One of each status: done, lost, quiet (no activity for 10 minutes), active.
    let done = dispatch(&app, &a, "c-done", "finished one").await;
    app.state
        .store
        .delegation_activity(&DelegationActivity {
            session: a.session.id,
            harness_agent_id: "c-done",
            agent_type: None,
            tool: None,
            start: false,
            finish: true,
            reopen: false,
            output_path: None,
            now: app.clock.now(),
        })
        .await
        .unwrap();
    let lost = dispatch(&app, &a, "c-lost", "lost one").await;
    app.state
        .store
        .mark_delegations_lost(a.session.id, app.clock.now())
        .await
        .unwrap();
    dispatch(&app, &a, "c-quiet", "quiet one").await;
    app.clock.advance(time::Duration::minutes(10));
    dispatch(&app, &a, "c-active", "<script>alert(1)</script> active one").await;

    let page = app.get(&format!("/ui/tasks/{}", t.id), Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    let chips = select_texts(&page, ".delegation .chip");
    assert_eq!(chips, ["active", "quiet", "lost", "done"], "newest first");
    let html = page.html();
    for status in ["active", "quiet", "lost", "done"] {
        let sel = Selector::parse(&format!(".chip[data-chip=\"delegation-{status}\"]")).unwrap();
        assert_eq!(html.select(&sel).count(), 1, "{status}");
    }
    // Agent-written text is escaped and marked as peer text.
    assert!(!page.body.contains("<script>alert(1)</script>"));
    assert!(!page.body.contains("<b>x</b>"));
    assert!(page.text().contains("/tmp/out <b>x</b>"));
    assert_eq!(select_texts(&page, ".delegation-what.peer-text").len(), 4);
    let text = page.text().split_whitespace().collect::<Vec<_>>().join(" ");
    assert_eq!(select_texts(&page, ".delegations .count"), ["4"]);
    assert!(
        text.contains("Explore · opus · by claude-code@mac started 10m ago"),
        "{text}"
    );
    // Only the lost one offers its saved brief.
    assert!(text.contains(&format!("delegation_get {}", lost.id)));
    assert!(!text.contains(&format!("delegation_get {}", done.id)));
    let id_sel = Selector::parse(&format!("#delegation-{}", lost.id)).unwrap();
    assert_eq!(html.select(&id_sel).count(), 1);
}

#[tokio::test]
async fn the_overview_shows_each_agents_last_activity_and_tool() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let page = app.get("/ui/", Some(&cookie)).await;
    let activity = select_texts(&page, ".agent-activity");
    assert_eq!(activity, ["last activity 0s ago"], "no tool reported yet");

    app.clock.advance(time::Duration::minutes(3));
    app.state
        .store
        .record_session_tool(a.session.id, "Bash", app.clock.now())
        .await
        .unwrap();
    let page = app.get("/ui/", Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, ".agent-activity"),
        ["last activity 3m ago · Bash"]
    );
}
