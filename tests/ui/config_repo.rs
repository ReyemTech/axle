//! Settings › Config repo: the bound workspace config repo and its sync state.
use super::*;

#[tokio::test]
async fn config_repo_page_shows_the_binding_and_its_sync_state() {
    let app = app().await;
    let cookie = app.login().await;
    let text = app
        .get("/ui/settings/config-repo", Some(&cookie))
        .await
        .text();
    assert!(
        text.contains("No workspace config repo is bound."),
        "{text}"
    );
    let settings = app.get("/ui/settings", Some(&cookie)).await.text();
    assert!(settings.contains("Config repo"));

    let now = time::macros::datetime!(2026-12-21 9:00 UTC);
    app.state
        .store
        .put_config_binding(&axle::store::ConfigBindingWrite {
            repo_id: 7,
            repo: "acme/workspace".into(),
            branch: "main".into(),
            trust_merges: false,
            now,
        })
        .await
        .unwrap();
    app.state
        .store
        .claim_config_sync("t", now + time::Duration::minutes(2), now)
        .await
        .unwrap();
    app.state
        .store
        .finish_config_sync(
            "t",
            None,
            Some(&"a".repeat(40)),
            Some("axle.toml not found"),
            now,
        )
        .await
        .unwrap();
    let text = app
        .get("/ui/settings/config-repo", Some(&cookie))
        .await
        .text();
    assert!(text.contains("acme/workspace"), "{text}");
    assert!(text.contains("gated keys and locks wait for your approval"));
    assert!(text.contains("aaaaaaaaaaaa"));
    assert!(text.contains("Failed: axle.toml not found"));
    assert!(text.contains("0 changes"));
}
