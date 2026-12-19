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
    // Snooze and Dismiss (on every card) aside.
    let sel = Selector::parse(&format!("{css} form:not([action=\"/ui/needs/hide\"])")).unwrap();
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
    let page = with_rows(&app, "/ui/", &cookie).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(
        actions(&page, &row_sel(&live)),
        [format!("/ui/sessions/{}/handoff", live.session.id)]
    );
    assert_eq!(
        select_texts(
            &page,
            &format!("{} button[data-dialog-open]", row_sel(&live))
        ),
        ["Hand off"]
    );
    // It asks first, in a confirm dialog that says what happens.
    assert_eq!(
        select_texts(&page, &format!("{} dialog .dialog-title", row_sel(&live))),
        ["Ask claude-code@mac to hand off?"]
    );
    assert_eq!(
        select_texts(
            &page,
            &format!("{} dialog .dialog-consequence", row_sel(&live))
        ),
        ["Axle asks the agent to write a session handoff, then it continues in a fresh session."]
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
    let page = with_rows(&app, "/ui/", &cookie).await;
    assert_eq!(
        select_texts(&page, &format!("{} .agent-handoff", row_sel(&a))),
        ["Handoff: asked"]
    );
    assert_eq!(
        actions(&page, &row_sel(&a)),
        [format!("/ui/handoffs/{}/cancel", h.id)]
    );
    assert_eq!(
        select_texts(&page, &format!("{} button[data-dialog-open]", row_sel(&a))),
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
    let page = with_rows(&app, "/ui/", &cookie).await;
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
    let page = with_rows(&app, "/ui/", &cookie).await;
    assert_eq!(
        select_texts(&page, "[data-need=\"handoff-ready\"] .need-what"),
        ["Handoff ready"]
    );
    assert_eq!(
        select_texts(&page, "[data-need=\"handoff-ready\"] .card-title"),
        ["Handoff ready — type /clear in claude-code on mac"]
    );
    // The full card, with its Cancel, is on the Needs you page.
    let full = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(
        actions(&full, "[data-need=\"handoff-ready\"]"),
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
    let page = with_rows(&app, "/ui/", &cookie).await;
    assert!(select_texts(&page, "[data-need=\"handoff-ready\"]").is_empty());
}

// ---------------------------------------------------------------- PR 5: chips, page, lines

/// The `name` attribute of every element matching `css`.
fn attr_of(page: &Page, css: &str, name: &str) -> Vec<String> {
    let sel = Selector::parse(css).unwrap();
    page.html()
        .select(&sel)
        .filter_map(|e| e.value().attr(name).map(str::to_string))
        .collect()
}

async fn enable(app: &App) {
    axle::service::settings::set(
        &*app.state.store,
        app.clock.now(),
        axle::settings::SettingScope::User,
        "handoff.enabled",
        &serde_json::json!(true),
    )
    .await
    .unwrap();
}

async fn context_at(app: &App, r: &Resolved, percent: f64) {
    app.state
        .store
        .record_runtime(&axle::store::RuntimeReport {
            context: Some(axle::store::ContextReading {
                percent,
                tokens: Some(144_000),
                window: Some(200_000),
                source: "claude_transcript".into(),
                at: app.clock.now(),
            }),
            ..axle::store::RuntimeReport::empty(r.session.id, app.clock.now())
        })
        .await
        .unwrap();
}

/// A handoff of `a` (asked by the human), saved with `body`.
async fn saved(app: &App, a: &Resolved, body: &str) -> axle::store::Handoff {
    let h = app
        .state
        .handoff
        .request(a.session.id, HandoffTrigger::Human, HandoffBy::Human, None)
        .await
        .unwrap()
        .unwrap();
    app.state
        .handoff
        .save(a.session.id, body)
        .await
        .unwrap()
        .unwrap();
    app.state.store.get_handoff(h.id).await.unwrap().unwrap()
}

async fn move_to(app: &App, h: &axle::store::Handoff, change: axle::store::HandoffChange<'_>) {
    app.state
        .store
        .transition_handoff(h.id, &[h.state], &change)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn context_chip_words() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    context_at(&app, &a, 72.4).await;
    let page = with_rows(&app, "/ui/", &cookie).await;
    let high = format!("{} .chip[data-chip=\"context-high\"]", row_sel(&a));
    assert_eq!(select_texts(&page, &high), ["Context 72% · high"]);
    let title = page.tips(&high);
    assert!(title[0].contains("Claude Code transcript"), "{title:?}");
    app.clock.advance(time::Duration::seconds(30));
    context_at(&app, &a, 41.0).await;
    let page = with_rows(&app, "/ui/", &cookie).await;
    assert_eq!(
        select_texts(
            &page,
            &format!("{} .chip[data-chip=\"context\"]", row_sel(&a))
        ),
        ["Context 41%"]
    );
}

#[tokio::test]
async fn handoff_chip_states() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    enable(&app).await;
    context_at(&app, &a, 72.4).await;
    app.state
        .handoff
        .request(a.session.id, HandoffTrigger::Context, HandoffBy::Axle, None)
        .await
        .unwrap()
        .unwrap();
    let page = with_rows(&app, "/ui/", &cookie).await;
    assert_eq!(
        select_texts(&page, &format!("{} .agent-handoff-why", row_sel(&a))),
        ["context 72%"]
    );
    let h = app
        .state
        .handoff
        .save(a.session.id, "## Goal")
        .await
        .unwrap()
        .unwrap()
        .0;
    let page = with_rows(&app, "/ui/", &cookie).await;
    assert_eq!(
        select_texts(&page, &format!("{} .agent-handoff", row_sel(&a))),
        ["Handoff: saved"]
    );
    let view = format!("{} a.agent-handoff-view", row_sel(&a));
    assert_eq!(select_texts(&page, &view), ["View handoff"]);
    assert_eq!(
        attr_of(&page, &view, "href"),
        [format!("/ui/handoffs/{}", h.id)]
    );
    let h = app.state.store.get_handoff(h.id).await.unwrap().unwrap();
    move_to(
        &app,
        &h,
        axle::store::HandoffChange {
            reset_mode: Some(axle::domain::ResetMode::Driver),
            driver: Some(axle::domain::PaneDriver::Herdr),
            ..axle::store::HandoffChange::to(HandoffState::Resetting, app.clock.now())
        },
    )
    .await;
    let page = with_rows(&app, "/ui/", &cookie).await;
    assert_eq!(
        select_texts(&page, &format!("{} .agent-handoff", row_sel(&a))),
        ["Handoff: saved — clearing"]
    );
}

#[tokio::test]
async fn loaded_chip_and_card() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let h = saved(&app, &a, "## Goal").await;
    app.clock.advance(time::Duration::seconds(5));
    let b = app.agent(INFRA, "mac", "claude-code").await;
    assert_eq!(a.agent.id, b.agent.id);
    app.state
        .store
        .consume_handoff(h.id, b.session.id, app.clock.now())
        .await
        .unwrap()
        .unwrap();
    let page = with_rows(&app, "/ui/", &cookie).await;
    assert_eq!(
        select_texts(&page, &format!("{} .agent-handoff", row_sel(&b))),
        ["Handoff: loaded"]
    );
    // Nothing to cancel; a new handoff can be asked for.
    assert_eq!(
        select_texts(&page, &format!("{} button[data-dialog-open]", row_sel(&b))),
        ["Hand off"]
    );
    // No continue prompt can reach it (no wake channel): the human says anything.
    assert_eq!(
        select_texts(&page, "[data-need=\"handoff-loaded\"] .card-title"),
        ["Handoff loaded — say anything to continue in claude-code on mac"]
    );
    let full = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(
        attr_of(
            &full,
            "[data-need=\"handoff-loaded\"] a.handoff-view",
            "href"
        ),
        [format!("/ui/handoffs/{}", h.id)]
    );
    // It started work: the card leaves.
    app.clock.advance(time::Duration::seconds(5));
    app.state
        .store
        .touch_tool_call(b.session.id, app.clock.now())
        .await
        .unwrap();
    let page = with_rows(&app, "/ui/", &cookie).await;
    assert!(select_texts(&page, "[data-need=\"handoff-loaded\"]").is_empty());
}

#[tokio::test]
async fn task_page_hand_off_button() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let t = app.task(&a, "Ship it", None).await;
    app.claim(&a, t.id).await;
    let path = format!("/ui/tasks/{}", t.id);
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(
        actions(&page, ".owner-handoff"),
        [format!("/ui/sessions/{}/handoff", a.session.id)]
    );
    // The opener names the act; its confirm dialog says what happens.
    assert_eq!(
        select_texts(&page, ".owner-handoff button[data-dialog-open]"),
        ["Hand off…"]
    );
    assert_eq!(
        select_texts(&page, ".owner-handoff dialog .dialog-consequence"),
        ["Axle asks the agent to write a session handoff; it then continues in a fresh session."]
    );
    let h = app
        .state
        .handoff
        .request(a.session.id, HandoffTrigger::Human, HandoffBy::Human, None)
        .await
        .unwrap()
        .unwrap();
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, ".owner-handoff .agent-handoff"),
        ["Handoff: asked"]
    );
    assert_eq!(
        actions(&page, ".owner-handoff"),
        [format!("/ui/handoffs/{}/cancel", h.id)]
    );
    // A stale owner session offers nothing.
    app.state.handoff.cancel(h.id, "test").await.unwrap();
    app.clock.advance(time::Duration::minutes(5));
    let page = app.get(&path, Some(&cookie)).await;
    assert!(actions(&page, ".owner-handoff").is_empty());
}

#[tokio::test]
async fn handed_off_event_line() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let t = app.task(&a, "Ship it", None).await;
    app.claim(&a, t.id).await;
    let h = saved(&app, &a, "## Goal").await;
    app.clock.advance(time::Duration::seconds(5));
    let b = app.agent(INFRA, "mac", "claude-code").await;
    app.state
        .store
        .consume_handoff(h.id, b.session.id, app.clock.now())
        .await
        .unwrap()
        .unwrap();
    // The held task follows to the new session, with its `handed_off` event.
    app.state
        .store
        .rekey_session(
            a.session.id,
            b.session.id,
            h.id,
            HandoffTrigger::Human,
            app.clock.now(),
        )
        .await
        .unwrap()
        .unwrap();
    let page = app.get(&format!("/ui/tasks/{}", t.id), Some(&cookie)).await;
    assert!(
        select_texts(&page, ".events .event-kind").contains(&"handed off".to_string()),
        "{}",
        page.body
    );
    assert_eq!(
        select_texts(&page, ".events a.event-link"),
        ["View handoff"]
    );
    assert_eq!(
        attr_of(&page, ".events a.event-link", "href"),
        [format!("/ui/handoffs/{}", h.id)]
    );
}

#[tokio::test]
async fn handoff_page_renders_markdown_framed() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let h = saved(&app, &a, "## Goal\n\nShip **it** <script>alert(1)</script>").await;
    let page = app
        .get(&format!("/ui/handoffs/{}", h.id), Some(&cookie))
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(select_texts(&page, ".handoff-body h4"), ["Goal"]);
    assert_eq!(select_texts(&page, ".handoff-body strong"), ["it"]);
    assert!(select_texts(&page, ".handoff-body script").is_empty());
    assert!(
        select_texts(&page, ".handoff-body")[0].contains("<script>"),
        "{}",
        page.body
    );
    assert!(
        select_texts(&page, ".peer-frame")
            .iter()
            .any(|t| t.contains("Agent-written")),
        "{}",
        page.body
    );
    assert_eq!(
        select_texts(&page, ".handoff-line .handoff-line-text"),
        ["Handoff asked by you", "Handoff saved by claude-code@mac"]
    );
    // Live: it can be cancelled from here.
    assert_eq!(
        actions(&page, ".handoff-actions"),
        [format!("/ui/handoffs/{}/cancel", h.id)]
    );
    // A live refresh waits while the Cancel handoff confirmation is open (static/app.js
    // keys on data-keep-drafts) and catches up on axl:refresh.
    assert_eq!(
        page.attrs("#handoff-live[data-keep-drafts]", "hx-trigger")
            .len(),
        1,
        "{}",
        page.body
    );
    assert!(page.attrs("#handoff-live", "hx-trigger")[0].contains("axl:refresh"));
    assert_eq!(
        select_texts(
            &page,
            "#handoff-live dialog[data-kind=confirm] .dialog-title"
        ),
        ["Cancel this handoff?"]
    );
    let missing = app
        .get(
            &format!("/ui/handoffs/{}", axle::domain::HandoffId::new()),
            Some(&cookie),
        )
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

/// One line per step the spec names, from the handoff's row, on its page.
#[tokio::test]
async fn handoff_history_lines() {
    let app = app().await;
    let cookie = app.login().await;
    let lines = |page: &Page| select_texts(page, ".handoff-line .handoff-line-text");

    // In place by herdr, then loaded in a fresh session.
    let a = app.agent(INFRA, "mac", "claude-code").await;
    enable(&app).await;
    context_at(&app, &a, 72.4).await;
    let h = app
        .state
        .handoff
        .request(a.session.id, HandoffTrigger::Context, HandoffBy::Axle, None)
        .await
        .unwrap()
        .unwrap();
    app.state
        .handoff
        .save(a.session.id, "## Goal")
        .await
        .unwrap()
        .unwrap();
    let h = app.state.store.get_handoff(h.id).await.unwrap().unwrap();
    move_to(
        &app,
        &h,
        axle::store::HandoffChange {
            reset_mode: Some(axle::domain::ResetMode::Driver),
            driver: Some(axle::domain::PaneDriver::Herdr),
            ..axle::store::HandoffChange::to(HandoffState::Resetting, app.clock.now())
        },
    )
    .await;
    let b = app.agent(INFRA, "mac", "claude-code").await;
    app.state
        .store
        .consume_handoff(h.id, b.session.id, app.clock.now())
        .await
        .unwrap()
        .unwrap();
    let page = app
        .get(&format!("/ui/handoffs/{}", h.id), Some(&cookie))
        .await;
    assert_eq!(
        lines(&page),
        [
            "Handoff asked (context 72%)",
            "Handoff saved by claude-code@mac",
            "Cleared in place by herdr",
            "Handed off: continued in a fresh session",
        ]
    );

    // The pane did not hold the session: the human types /clear.
    let c = app.agent(INFRA, "linux", "claude-code").await;
    let h = saved(&app, &c, "## Goal").await;
    move_to(
        &app,
        &h,
        axle::store::HandoffChange {
            reset_mode: Some(axle::domain::ResetMode::Human),
            detail: Some("herdr pane did not hold this session"),
            ..axle::store::HandoffChange::to(HandoffState::AwaitingClear, app.clock.now())
        },
    )
    .await;
    let page = app
        .get(&format!("/ui/handoffs/{}", h.id), Some(&cookie))
        .await;
    assert_eq!(
        lines(&page).last().map(String::as_str),
        Some("Waiting for you to type /clear (herdr pane did not hold this session)")
    );
    app.state
        .handoff
        .on_pre_compact(c.session.id)
        .await
        .unwrap();
    let page = app
        .get(&format!("/ui/handoffs/{}", h.id), Some(&cookie))
        .await;
    assert_eq!(
        lines(&page).last().map(String::as_str),
        Some("Handoff cancelled: compacted before the clear")
    );

    // Never saved.
    let d = app.agent(INFRA, "win", "codex").await;
    let h = app
        .state
        .handoff
        .request(d.session.id, HandoffTrigger::Human, HandoffBy::Human, None)
        .await
        .unwrap()
        .unwrap();
    move_to(
        &app,
        &h,
        axle::store::HandoffChange {
            detail: Some("Not saved"),
            ..axle::store::HandoffChange::to(HandoffState::Expired, app.clock.now())
        },
    )
    .await;
    let page = app
        .get(&format!("/ui/handoffs/{}", h.id), Some(&cookie))
        .await;
    assert_eq!(
        lines(&page),
        ["Handoff asked by you", "Handoff expired: not saved"]
    );
}

/// The handoff page re-renders in place: it is a live region on its own `handoff-<id>`
/// frame, which every change of that handoff sends.
#[tokio::test]
async fn handoff_page_refreshes_on_change() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let h = saved(&app, &a, "## Goal").await;
    let path = format!("/ui/handoffs/{}", h.id);
    let page = app.get(&path, Some(&cookie)).await;
    let live = format!("#handoff-live[hx-get=\"{path}\"]");
    let trigger = attr_of(&page, &live, "hx-trigger");
    assert_eq!(trigger.len(), 1, "{}", page.body);
    assert!(
        trigger[0].contains(&format!("sse:handoff-{}", h.id)),
        "{trigger:?}"
    );

    let mut stream = open_live(&app, &cookie).await;
    app.state.handoff.cancel(h.id, "test").await.unwrap();
    assert!(
        wait_for_event(
            &mut stream,
            &format!("handoff-{}", h.id),
            std::time::Duration::from_secs(2)
        )
        .await
        .is_some()
    );
}

/// A reset cancelled before the clear was confirmed does not read as cleared.
#[tokio::test]
async fn cancelled_reset_is_not_a_clear() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let h = saved(&app, &a, "## Goal").await;
    move_to(
        &app,
        &h,
        axle::store::HandoffChange {
            reset_mode: Some(axle::domain::ResetMode::Driver),
            driver: Some(axle::domain::PaneDriver::Herdr),
            ..axle::store::HandoffChange::to(HandoffState::Resetting, app.clock.now())
        },
    )
    .await;
    app.state
        .handoff
        .cancel(h.id, "Cancelled by the owner")
        .await
        .unwrap()
        .unwrap();
    let page = app
        .get(&format!("/ui/handoffs/{}", h.id), Some(&cookie))
        .await;
    assert_eq!(
        select_texts(&page, ".handoff-line .handoff-line-text"),
        [
            "Handoff asked by you",
            "Handoff saved by claude-code@mac",
            "Asked herdr to clear it in place",
            "Handoff cancelled: cancelled by the owner",
        ]
    );
}

/// Newer handoffs of sibling sessions (one agent identity) never hide a session's live one.
#[tokio::test]
async fn live_handoff_not_hidden_by_siblings() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let t = app.task(&a, "Ship it", None).await;
    app.claim(&a, t.id).await;
    let h = app
        .state
        .handoff
        .request(a.session.id, HandoffTrigger::Human, HandoffBy::Human, None)
        .await
        .unwrap()
        .unwrap();
    for _ in 0..12 {
        app.clock.advance(time::Duration::seconds(1));
        let sib = app.agent(INFRA, "mac", "claude-code").await;
        assert_eq!(sib.agent.id, a.agent.id);
        let other = app
            .state
            .handoff
            .request(
                sib.session.id,
                HandoffTrigger::Human,
                HandoffBy::Human,
                None,
            )
            .await
            .unwrap()
            .unwrap();
        app.state.handoff.cancel(other.id, "test").await.unwrap();
    }
    let page = app.get(&format!("/ui/tasks/{}", t.id), Some(&cookie)).await;
    assert_eq!(
        actions(&page, ".owner-handoff"),
        [format!("/ui/handoffs/{}/cancel", h.id)]
    );
}

/// An outdated handoff says why it was cancelled; the one asked again in its place says so.
#[tokio::test]
async fn outdated_and_asked_again_lines() {
    use axle::service::handoff::text;
    let app = app().await;
    let cookie = app.login().await;
    let lines = |page: &Page| select_texts(page, ".handoff-line .handoff-line-text");
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let h = saved(&app, &a, "## Goal").await;
    move_to(
        &app,
        &h,
        axle::store::HandoffChange {
            detail: Some(text::OUTDATED),
            ..axle::store::HandoffChange::to(HandoffState::Cancelled, app.clock.now())
        },
    )
    .await;
    let page = app
        .get(&format!("/ui/handoffs/{}", h.id), Some(&cookie))
        .await;
    assert_eq!(
        lines(&page).last().map(String::as_str),
        Some("Handoff cancelled: outdated: the session kept working")
    );

    app.clock.advance(time::Duration::seconds(5));
    let again = app
        .state
        .store
        .create_handoff(&axle::store::NewHandoff {
            session: a.session.id,
            agent: a.agent.id,
            project: a.project.as_ref().unwrap().id,
            trigger: HandoffTrigger::Human,
            by: HandoffBy::Human,
            origin: None,
            task: None,
            context_percent: None,
            detail: Some(text::REASKED.to_string()),
            now: app.clock.now(),
        })
        .await
        .unwrap()
        .unwrap();
    let page = app
        .get(&format!("/ui/handoffs/{}", again.id), Some(&cookie))
        .await;
    assert_eq!(
        lines(&page),
        [
            "Handoff asked by you",
            "Asked again: the last handoff was outdated"
        ]
    );
    // Saved and waiting for the clear: the detail is not the reason it waits.
    app.clock.advance(time::Duration::seconds(5));
    app.state
        .handoff
        .save(a.session.id, "## Goal")
        .await
        .unwrap()
        .unwrap();
    let again = app
        .state
        .store
        .get_handoff(again.id)
        .await
        .unwrap()
        .unwrap();
    app.clock.advance(time::Duration::seconds(5));
    move_to(
        &app,
        &again,
        axle::store::HandoffChange {
            reset_mode: Some(axle::domain::ResetMode::Human),
            ..axle::store::HandoffChange::to(HandoffState::AwaitingClear, app.clock.now())
        },
    )
    .await;
    let page = app
        .get(&format!("/ui/handoffs/{}", again.id), Some(&cookie))
        .await;
    assert_eq!(
        lines(&page),
        [
            "Handoff asked by you",
            "Asked again: the last handoff was outdated",
            "Handoff saved by claude-code@mac",
            "Waiting for you to type /clear"
        ]
    );
}

#[tokio::test]
async fn agent_started_handoff_lines() {
    use axle::domain::HandoffOrigin;
    let app = app().await;
    let cookie = app.login().await;
    let line = |id| format!("/ui/handoffs/{id}");
    // At the user's request.
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let (h, _) = app
        .state
        .handoff
        .save_as(a.session.id, "## Goal", Some(HandoffOrigin::User))
        .await
        .unwrap()
        .unwrap();
    let page = app.get(&line(h.id), Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, ".handoff-line .handoff-line-text"),
        [
            "Handoff started by claude-code@mac at your request",
            "Handoff saved by claude-code@mac"
        ]
    );
    // Its context was full.
    enable(&app).await;
    let b = app.agent(INFRA, "linux", "claude-code").await;
    context_at(&app, &b, 83.2).await;
    let (h, _) = app
        .state
        .handoff
        .save_as(b.session.id, "## Goal", Some(HandoffOrigin::Context))
        .await
        .unwrap()
        .unwrap();
    let page = app.get(&line(h.id), Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, ".handoff-line .handoff-line-text"),
        [
            "Handoff started by claude-code@linux: its context was full (83%)",
            "Handoff saved by claude-code@linux"
        ]
    );
}
