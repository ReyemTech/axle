//! Machine names on the tokens page: which host each token reports, the warning when two
//! tokens report one host, and renaming a machine (CSRF-checked).

use super::*;

#[tokio::test]
async fn tokens_page_warns_when_two_tokens_share_a_host_and_renames_one() {
    let app = app().await;
    let cookie = app.login().await;
    // Two machines both called "Mac" (one token each).
    let first = app.agent(WEB_APP, "Mac", "claude-code").await;
    let second = app.agent(WEB_APP, "Mac", "codex").await;

    let page = app.get("/ui/tokens", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    let text = page.text();
    assert!(text.contains("Same host name:"), "{text}");
    assert!(text.contains("also reports the host Mac"), "{text}");
    assert!(text.contains("Rename host"), "{text}");

    // Without the CSRF token the rename is refused.
    let id = second.session.token_id;
    let path = format!("/ui/tokens/{id}/rename-host");
    let refused = app.post_form(&path, Some(&cookie), "host=MacMini").await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);

    let csrf = csrf_of(&page);
    let done = app
        .post_form(&path, Some(&cookie), &form(&csrf, &[("host", "MacMini")]))
        .await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    let renamed = app
        .state
        .store
        .get_agent(second.agent.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(renamed.host, "MacMini");
    let untouched = app
        .state
        .store
        .get_agent(first.agent.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(untouched.host, "Mac");

    let after = app.get("/ui/tokens", Some(&cookie)).await;
    assert!(
        !after.text().contains("Same host name:"),
        "{}",
        after.text()
    );

    // A name the other machine uses is refused, with the reason.
    let clash = app
        .post_form(&path, Some(&cookie), &form(&csrf, &[("host", "Mac")]))
        .await;
    assert_eq!(clash.status, StatusCode::CONFLICT, "{}", clash.body);
    assert!(clash.text().contains("already uses the host name Mac"));
}

#[tokio::test]
async fn scope_id_field_says_where_scope_ids_come_from() {
    let (app, store) = app_pausing().await;
    let cookie = app.login().await;
    let agent = app.agent(WEB_APP, "Mac", "claude-code").await;
    // SQLite holds one scope, so report a second grant for the token to show its controls.
    store.add_token_scope(axle::domain::ScopeInfo {
        id: axle::domain::ScopeId::new(),
        name: "staging".into(),
        state: axle::domain::ScopeState::Active,
        created_at: time::macros::datetime!(2026-11-27 9:00 UTC),
    });

    let page = app.get("/ui/tokens", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    let id = agent.session.token_id;
    let html = page.html();
    let input = Selector::parse(&format!("#grant-scope-{id}")).unwrap();
    let input = html.select(&input).next().expect("the Scope ID field");
    let hint_id = format!("grant-scope-hint-{id}");
    assert_eq!(
        input.value().attr("aria-describedby"),
        Some(hint_id.as_str())
    );
    let hint = Selector::parse(&format!("#{hint_id}")).unwrap();
    let hint: String = html
        .select(&hint)
        .next()
        .expect("the hint")
        .text()
        .collect();
    assert!(hint.contains("axl scope list"), "{hint}");
    assert!(
        hint.contains("a token that already has that scope"),
        "{hint}"
    );
}

/// The pending list refreshes live; its refresh waits while a Revoke confirmation is open
/// (static/app.js keys on data-keep-drafts) and catches up on axl:refresh.
#[tokio::test]
async fn pending_list_holds_refresh_while_a_revoke_is_confirmed() {
    let app = app().await;
    let cookie = app.login().await;
    let page = app.get("/ui/tokens", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    let trigger = page.attrs("#pending[data-keep-drafts]", "hx-trigger");
    assert_eq!(trigger.len(), 1, "{}", page.body);
    assert!(trigger[0].contains("every 30s"), "{}", trigger[0]);
    assert!(trigger[0].contains("axl:refresh"), "{}", trigger[0]);
}
