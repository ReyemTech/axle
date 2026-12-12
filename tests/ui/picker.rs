//! The searchable picker (`picker::select`, `static/picker.js`): the macro renders a labelled
//! native select that works without JavaScript, and every page loads the script that
//! enhances it.

use super::*;

fn sel(css: &str) -> Selector {
    Selector::parse(css).unwrap()
}

fn option_pairs(doc: &Html, css: &str) -> Vec<(String, String, bool)> {
    doc.select(&sel(css))
        .map(|o| {
            (
                o.value().attr("value").unwrap_or_default().to_string(),
                o.text().collect::<String>(),
                o.value().attr("selected").is_some(),
            )
        })
        .collect()
}

#[tokio::test]
async fn the_usage_agent_filter_is_a_multiple_picker_over_a_native_select() {
    let app = app().await;
    let a = app.agent(INFRA, "mbp", "claude-code").await;
    app.agent(INFRA, "studio", "codex").await;
    let cookie = app.login().await;
    let page = app
        .get(&format!("/ui/usage?agent={}", a.agent.id), Some(&cookie))
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let doc = page.html();

    let select = doc
        .select(&sel("select#usage-agent"))
        .next()
        .expect("the agent select");
    let v = select.value();
    assert_eq!(v.attr("name"), Some("agent"));
    assert!(v.attr("data-picker").is_some(), "enhanced by picker.js");
    assert_eq!(
        v.attr("data-picker-placeholder"),
        Some("All agents; type to add")
    );
    assert!(v.attr("multiple").is_some(), "several agents combine");
    assert_eq!(
        v.attr("data-picker-src"),
        Some("/ui/options/agents?project=&q="),
        "searches every agent on the server"
    );
    assert_eq!(
        page.attrs("label#usage-agent-label", "for"),
        ["usage-agent"],
        "a real label, for the select"
    );

    // Each agent under its project's optgroup, no "All" option (none selected is all); the
    // one in the query is selected.
    let opts = option_pairs(&doc, "select#usage-agent option");
    assert_eq!(
        opts.iter()
            .map(|(_, l, s)| (l.as_str(), *s))
            .collect::<Vec<_>>(),
        [("claude-code@mbp", true), ("codex@studio", false)]
    );
    assert_eq!(opts[0].0, a.agent.id.to_string());
    assert_eq!(
        page.attrs("select#usage-agent optgroup", "label").len(),
        1,
        "one project, one group"
    );
    assert_eq!(
        doc.select(&sel("select#usage-agent optgroup option"))
            .count(),
        2
    );
}

#[tokio::test]
async fn no_agent_in_the_query_selects_none_and_repeated_agents_select_each() {
    let app = app().await;
    let a = app.agent(INFRA, "mbp", "claude-code").await;
    let b = app.agent(INFRA, "studio", "codex").await;
    app.agent(INFRA, "ci", "opencode").await;
    let cookie = app.login().await;
    let page = app.get("/ui/usage", Some(&cookie)).await;
    let opts = option_pairs(&page.html(), "select#usage-agent option");
    assert_eq!(opts.len(), 3);
    assert!(opts.iter().all(|(_, _, s)| !s), "none selected is all");

    let page = app
        .get(
            &format!("/ui/usage?agent={}&agent={}", a.agent.id, b.agent.id),
            Some(&cookie),
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let mut chosen = page.attrs("select#usage-agent option[selected]", "value");
    chosen.sort();
    let mut want = vec![a.agent.id.to_string(), b.agent.id.to_string()];
    want.sort();
    assert_eq!(chosen, want, "both agents round-trip into the form");
}

#[tokio::test]
async fn the_usage_harness_filter_is_a_multiple_picker() {
    let app = app().await;
    app.agent(INFRA, "mbp", "claude-code").await;
    app.agent(INFRA, "studio", "codex").await;
    app.agent(INFRA, "ci", "opencode").await;
    let cookie = app.login().await;

    let page = app
        .get("/ui/usage?harness=codex&harness=opencode", Some(&cookie))
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let doc = page.html();
    let select = doc
        .select(&sel("select#usage-harness"))
        .next()
        .expect("the harness select");
    let v = select.value();
    assert_eq!(v.attr("name"), Some("harness"));
    assert!(v.attr("data-picker").is_some(), "enhanced by picker.js");
    assert!(v.attr("multiple").is_some(), "several harnesses combine");
    assert_eq!(
        page.attrs("label#usage-harness-label", "for"),
        ["usage-harness"]
    );
    assert_eq!(
        option_pairs(&doc, "select#usage-harness option"),
        [
            ("claude-code".into(), "claude-code".into(), false),
            ("codex".into(), "codex".into(), true),
            ("opencode".into(), "opencode".into(), true),
        ]
    );
    // The single form still selects one.
    let page = app.get("/ui/usage?harness=codex", Some(&cookie)).await;
    assert_eq!(
        page.attrs("select#usage-harness option[selected]", "value"),
        ["codex"]
    );
}

#[tokio::test]
async fn the_gallery_shows_multiple_and_server_search_pickers() {
    let app = app_with(|c| c.ui_gallery = true).await;
    let cookie = app.login().await;
    let page = app.get("/ui/components", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let doc = page.html();
    let many = doc
        .select(&sel(
            "[data-gallery=search-picker] select#gallery-pick-many",
        ))
        .next()
        .expect("the multiple picker");
    assert!(many.value().attr("multiple").is_some());
    assert!(many.value().attr("data-picker").is_some());
    assert_eq!(
        page.attrs("select#gallery-pick-many optgroup", "label"),
        ["web-app", "billing-api", "docs-site"]
    );
    assert_eq!(
        page.attrs("select#gallery-pick-many option[selected]", "value"),
        ["a1", "a3"],
        "several values selected"
    );
    assert_eq!(
        page.attrs("select#gallery-pick-search", "data-picker-src"),
        ["/ui/components/picker-search?q="]
    );

    // The search answers with option elements only, escaped.
    let found = app
        .get("/ui/components/picker-search?q=AcMe%2Fd", Some(&cookie))
        .await;
    assert_eq!(found.status, StatusCode::OK);
    assert_eq!(
        found.body,
        "<option value=\"acme/docs\">acme/docs</option>\
         <option value=\"acme/design-system\">acme/design-system</option>"
    );
    let off = app_with(|_| {}).await;
    let cookie = off.login().await;
    assert_eq!(
        off.get("/ui/components/picker-search?q=a", Some(&cookie))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn every_page_loads_picker_js_and_it_is_served_as_javascript() {
    let app = app().await;
    let cookie = app.login().await;
    let page = app.get("/ui/usage", Some(&cookie)).await;
    let srcs = page.attrs("head script[src]", "src");
    let picker = srcs
        .iter()
        .find(|s| s.starts_with("/ui/static/picker.") && s.ends_with(".js"))
        .unwrap_or_else(|| panic!("picker.js in the layout: {srcs:?}"));
    assert_eq!(picker, &axle::ui::assets::url("picker.js"));
    let deferred = page.attrs(&format!("head script[src=\"{picker}\"]"), "defer");
    assert_eq!(deferred.len(), 1, "deferred like the other scripts");

    let res = app
        .router
        .clone()
        .oneshot(Request::get(picker.as_str()).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers()[header::CONTENT_TYPE],
        "text/javascript; charset=utf-8"
    );
    assert_eq!(
        res.headers()[header::CACHE_CONTROL],
        axle::ui::assets::IMMUTABLE
    );
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let js = String::from_utf8(body.to_vec()).unwrap();
    assert!(js.contains("select[data-picker]"));
    assert!(js.contains("role: \"combobox\""));
}

/// The shipped script keeps two guards the browser check exercised (PR #303 review): server
/// hits are dropped as soon as the query changes and only the latest response for the
/// current text is used; keys during an IME composition are left to the IME.
#[test]
fn picker_js_drops_stale_server_hits_and_leaves_ime_keys_alone() {
    let js = include_str!("../../static/picker.js");
    let search = js
        .split("function search() {")
        .nth(1)
        .and_then(|rest| rest.split("function current(").next())
        .expect("search()");
    let cleared = search
        .find("hits = null;")
        .expect("hits cleared in search()");
    let fetched = search.find("fetch(").expect("fetch in search()");
    assert!(
        cleared < fetched,
        "hits cleared before the request goes out"
    );
    assert!(
        search.contains("var mine = ++seq;"),
        "each search is numbered"
    );
    assert_eq!(
        search.matches("if (!current(mine, q)) return;").count(),
        2,
        "success and failure both ignore a stale response"
    );
    assert!(js.contains("return mine === seq && !list.hidden && query.trim() === q;"));
    assert!(js.contains("if (e.isComposing || e.keyCode === 229) return;"));
    assert!(js.contains("if (e && e.isComposing) return;"));
    assert!(js.contains("addEventListener(\"compositionend\""));
}

#[tokio::test]
async fn the_usage_host_filter_is_a_multiple_picker() {
    let app = app().await;
    app.agent(INFRA, "mbp", "claude-code").await;
    app.agent(INFRA, "studio", "codex").await;
    let cookie = app.login().await;

    let page = app.get("/ui/usage?host=studio", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let doc = page.html();
    let select = doc
        .select(&sel("select#usage-host"))
        .next()
        .expect("the host select");
    let v = select.value();
    assert_eq!(v.attr("name"), Some("host"));
    assert!(v.attr("data-picker").is_some(), "enhanced by picker.js");
    assert_eq!(
        v.attr("data-picker-placeholder"),
        Some("All hosts; type to add")
    );
    assert!(v.attr("multiple").is_some(), "several hosts combine");
    assert_eq!(page.attrs("label#usage-host-label", "for"), ["usage-host"]);
    assert_eq!(
        option_pairs(&doc, "select#usage-host option"),
        [
            ("mbp".into(), "mbp".into(), false),
            ("studio".into(), "studio".into(), true),
        ]
    );

    // No host in the query selects none (all hosts); repeated hosts select each, and a host
    // no agent has is still offered, selected.
    let page = app.get("/ui/usage", Some(&cookie)).await;
    let opts = option_pairs(&page.html(), "select#usage-host option");
    assert!(opts.iter().all(|(_, _, s)| !s));
    let page = app.get("/ui/usage?host=gone&host=mbp", Some(&cookie)).await;
    let opts = option_pairs(&page.html(), "select#usage-host option[selected]");
    assert_eq!(
        opts,
        [
            ("gone".into(), "gone".into(), true),
            ("mbp".into(), "mbp".into(), true),
        ]
    );
}

#[tokio::test]
async fn the_new_message_recipient_is_a_required_picker_of_projects_then_agents() {
    let app = app().await;
    let a = app.agent(INFRA, "mbp", "claude-code").await;
    let pid = a.agent.project_id.unwrap();
    let cookie = app.login().await;

    let page = app
        .get(&format!("/ui/activity?project={pid}"), Some(&cookie))
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let doc = page.html();
    let select = doc
        .select(&sel("details.compose form select#compose-to"))
        .next()
        .expect("the recipient select");
    let v = select.value();
    assert_eq!(v.attr("name"), Some("to"));
    assert!(v.attr("data-picker").is_some(), "enhanced by picker.js");
    assert!(v.attr("required").is_some(), "a message needs a recipient");
    assert!(v.attr("multiple").is_none(), "one recipient");
    assert_eq!(
        v.attr("data-picker-placeholder"),
        Some("Search projects and agents")
    );
    assert_eq!(page.attrs("label#compose-to-label", "for"), ["compose-to"]);
    assert_eq!(
        page.attrs("select#compose-to optgroup", "label"),
        ["Everyone in a project", "An agent"]
    );
    // The scoped project is selected; the agent is offered by id.
    assert_eq!(
        option_pairs(
            &doc,
            "select#compose-to optgroup[label=\"Everyone in a project\"] option"
        ),
        [(format!("project:{pid}"), "acme/platform-infra".into(), true)]
    );
    let agents = option_pairs(
        &doc,
        "select#compose-to optgroup[label=\"An agent\"] option",
    );
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0].0, format!("agent:{}", a.agent.id));
    assert!(
        agents[0].1.starts_with("claude-code@mbp"),
        "{:?}",
        agents[0]
    );
    assert!(!agents[0].2);

    // Unscoped, nothing is selected, so the browser submits the first project as before.
    let page = app.get("/ui/activity", Some(&cookie)).await;
    assert!(
        page.attrs("select#compose-to option[selected]", "value")
            .is_empty()
    );
}
