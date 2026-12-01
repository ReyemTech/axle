//! Session handoff in the UI: the Hand off button on live agent rows (with its confirm and
//! CSRF), its refusal in words, the row's state word with Cancel handoff, and the Needs you
//! card while the human is asked to type `/clear`.

use super::*;
use axle::clock::Clock;
use axle::domain::{HandoffBy, HandoffState, HandoffTrigger};

fn row_sel(r: &Resolved) -> String {
    format!("#agent-{}", r.agent.id)
}

/// The action paths of the forms inside `css`.
fn actions(page: &Page, css: &str) -> Vec<String> {
    let sel = Selector::parse(&format!("{css} form")).unwrap();
    page.html()
        .select(&sel)
        .filter_map(|f| f.value().attr("action").map(str::to_string))
        .collect()
}

#[tokio::test]
async fn hand_off_button_on_live_rows() {
    let app = app().await;
    let cookie = app.login().await;
    let stale = app.agent(INFRA, "linux", "codex").await;
    app.clock.advance(time::Duration::minutes(5));
    let live = app.agent(INFRA, "mac", "claude-code").await;
    let page = app.get("/ui/", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(
        actions(&page, &row_sel(&live)),
        [format!("/ui/sessions/{}/handoff", live.session.id)]
    );
    assert_eq!(
        select_texts(&page, &format!("{} button", row_sel(&live))),
        ["Hand off"]
    );
    let confirm = Selector::parse(&format!("{} form", row_sel(&live))).unwrap();
    assert_eq!(
        page.html()
            .select(&confirm)
            .next()
            .unwrap()
            .value()
            .attr("data-confirm"),
        Some("Ask claude-code@mac to write a handoff and continue in a fresh session?")
    );
    assert!(actions(&page, &row_sel(&stale)).is_empty());
}

#[tokio::test]
async fn hand_off_requests_human_trigger() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let csrf = csrf_for(&app, &cookie).await;
    let path = format!("/ui/sessions/{}/handoff", a.session.id);
    // Without the CSRF token, nothing happens.
    let refused = app.post_form(&path, Some(&cookie), "back=/ui/").await;
    assert_ne!(refused.status, StatusCode::SEE_OTHER);
    assert!(
        app.state
            .store
            .live_handoff(a.session.id)
            .await
            .unwrap()
            .is_none()
    );
    let done = app.post_form(&path, Some(&cookie), &form(&csrf, &[])).await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    assert_eq!(done.location.as_deref(), Some("/ui/"));
    let h = app
        .state
        .store
        .live_handoff(a.session.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(h.trigger, HandoffTrigger::Human);
    assert_eq!(h.requested_by, HandoffBy::Human);
    // The row says where it stands, in words, and offers Cancel handoff.
    let page = app.get("/ui/", Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, &format!("{} .agent-handoff", row_sel(&a))),
        ["Handoff: asked"]
    );
    assert_eq!(
        actions(&page, &row_sel(&a)),
        [format!("/ui/handoffs/{}/cancel", h.id)]
    );
    assert_eq!(
        select_texts(&page, &format!("{} button", row_sel(&a))),
        ["Cancel handoff"]
    );
    let cancel = app
        .post_form(
            &format!("/ui/handoffs/{}/cancel", h.id),
            Some(&cookie),
            &form(&csrf, &[("back", "/ui/")]),
        )
        .await;
    assert_eq!(cancel.status, StatusCode::SEE_OTHER);
    let h = app.state.store.get_handoff(h.id).await.unwrap().unwrap();
    assert_eq!(h.state, HandoffState::Cancelled);
    assert_eq!(h.detail.as_deref(), Some("Cancelled by the owner"));
}

#[tokio::test]
async fn hand_off_refusal_flashes() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let csrf = csrf_for(&app, &cookie).await;
    app.clock.advance(time::Duration::minutes(5));
    let page = app
        .post_form(
            &format!("/ui/sessions/{}/handoff", a.session.id),
            Some(&cookie),
            &form(&csrf, &[]),
        )
        .await;
    assert_eq!(page.status, StatusCode::CONFLICT);
    assert!(
        page.body.contains("That session is not live."),
        "{}",
        page.body
    );
}

#[tokio::test]
async fn needs_you_handoff_ready_card() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let h = app
        .state
        .handoff
        .request(a.session.id, HandoffTrigger::Human, HandoffBy::Human, None)
        .await
        .unwrap()
        .unwrap();
    app.state
        .handoff
        .save(a.session.id, "## Goal")
        .await
        .unwrap()
        .unwrap();
    // Not yet: the card shows once the reset is the human's.
    let page = app.get("/ui/", Some(&cookie)).await;
    assert!(select_texts(&page, "[data-need=\"handoff-ready\"]").is_empty());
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
    let page = app.get("/ui/", Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, "[data-need=\"handoff-ready\"] .need-what"),
        ["Handoff ready"]
    );
    assert_eq!(
        select_texts(&page, "[data-need=\"handoff-ready\"] .card-title"),
        ["Handoff ready — type /clear in claude-code on mac"]
    );
    assert_eq!(
        actions(&page, "[data-need=\"handoff-ready\"]"),
        [format!("/ui/handoffs/{}/cancel", h.id)]
    );
    assert_eq!(
        select_texts(&page, &format!("{} .agent-handoff", row_sel(&a))),
        ["Handoff: ready — type /clear"]
    );
    let csrf = csrf_of(&page);
    let cancel = app
        .post_form(
            &format!("/ui/handoffs/{}/cancel", h.id),
            Some(&cookie),
            &form(&csrf, &[("back", "/ui/")]),
        )
        .await;
    assert_eq!(cancel.status, StatusCode::SEE_OTHER);
    assert_eq!(cancel.location.as_deref(), Some("/ui/#needs-you"));
    let page = app.get("/ui/", Some(&cookie)).await;
    assert!(select_texts(&page, "[data-need=\"handoff-ready\"]").is_empty());
}
