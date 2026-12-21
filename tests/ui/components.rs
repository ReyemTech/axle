//! The component library (spec §B.4): each component rendered on its own or through the
//! gallery (`AXL_UI_GALLERY`), and the rules every page must keep because it composes them:
//! one shell and top bar, a CSRF field in every POST form, no glyph without its word and no
//! unlabelled control.

use super::*;
use askama::Template;
use axle::ui::components::{Cell, Column, Composer, ConfirmDialog, DataTable, ProjectPicker};
use scraper::ElementRef;

fn fragment(html: &str) -> Html {
    Html::parse_fragment(html)
}

fn sel(css: &str) -> Selector {
    Selector::parse(css).unwrap()
}

fn texts(doc: &Html, css: &str) -> Vec<String> {
    doc.select(&sel(css))
        .map(|e| e.text().collect::<String>().trim().to_string())
        .collect()
}

async fn gallery(app: &App) -> Page {
    let cookie = app.login().await;
    let page = app.get("/ui/components", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    page
}

/// The Never Glyph Alone rule, mechanically: every state glyph has words beside it, in the
/// element that holds it.
fn assert_glyphs_have_words(doc: &Html, what: &str) {
    for glyph in doc.select(&sel(".aspect")) {
        let parent = ElementRef::wrap(glyph.parent().unwrap()).unwrap();
        let words: String = parent.text().collect::<String>().trim().to_string();
        assert!(
            !words.is_empty(),
            "{what}: a glyph without words: {}",
            parent.html()
        );
    }
}

/// Every control is labelled and every button says what it does.
fn assert_controls_labelled(doc: &Html, what: &str) {
    for c in doc.select(&sel(
        "select, textarea, input:not([type=hidden]):not([type=checkbox]):not([type=radio])",
    )) {
        let v = c.value();
        let labelled = v.attr("aria-label").is_some()
            || v.id().is_some_and(|id| {
                doc.select(&sel(&format!("label[for=\"{id}\"]")))
                    .next()
                    .is_some()
            })
            || c.ancestors()
                .any(|a| a.value().as_element().is_some_and(|e| e.name() == "label"));
        assert!(labelled, "{what}: an unlabelled control: {}", c.html());
    }
    for b in doc.select(&sel("button")) {
        let text: String = b.text().collect::<String>().trim().to_string();
        assert!(
            !text.is_empty() || b.value().attr("aria-label").is_some(),
            "{what}: a button without words: {}",
            b.html()
        );
    }
}

/// Every POST form carries the session's CSRF field (the login form has no session yet).
fn assert_post_forms_have_csrf(doc: &Html, what: &str) {
    for f in doc.select(&sel("form")) {
        let post = f
            .value()
            .attr("method")
            .is_some_and(|m| m.eq_ignore_ascii_case("post"));
        if !post || f.value().attr("action") == Some("/ui/login") {
            continue;
        }
        assert!(
            f.select(&sel("input[type=hidden][name=csrf]"))
                .next()
                .is_some(),
            "{what}: a POST form without the CSRF field: {}",
            f.value().attr("action").unwrap_or("")
        );
    }
}

#[tokio::test]
async fn the_gallery_is_off_unless_configured() {
    let app = app().await;
    let cookie = app.login().await;
    assert_eq!(
        app.get("/ui/components", Some(&cookie)).await.status,
        StatusCode::NOT_FOUND
    );
    let on = app_with(|c| c.ui_gallery = true).await;
    assert_eq!(
        on.get("/ui/components", None).await.status,
        StatusCode::SEE_OTHER,
        "signed in only"
    );
}

#[tokio::test]
async fn the_gallery_renders_every_component_and_keeps_the_rules() {
    let app = app_with(|c| c.ui_gallery = true).await;
    let page = gallery(&app).await;
    let doc = page.html();
    for group in [
        "logo", "pill", "state", "chip", "adopt", "picker", "scope", "table", "list", "card",
        "dialog", "form", "settings", "states", "flash", "composer",
    ] {
        assert!(
            doc.select(&sel(&format!("[data-gallery={group}]")))
                .next()
                .is_some(),
            "{group}"
        );
    }
    assert_glyphs_have_words(&doc, "gallery");
    assert_controls_labelled(&doc, "gallery");
    // The scope is one searchable picker: its Recent group (All, the recent project, the
    // current one) is what an empty field shows; no side-by-side project buttons.
    assert_eq!(
        select_texts(
            &page,
            "#gallery-scope select[data-picker] option[data-initial]"
        ),
        ["All projects", "acme › web-app", "acme › billing-api"]
    );
    assert!(select_texts(&page, "#gallery-scope button[name=project]").is_empty());
    assert_post_forms_have_csrf(&doc, "gallery");
    // The page is a shell page like any other: one top bar, its counts, one h1.
    assert_eq!(doc.select(&sel("header.topbar")).count(), 1);
    assert_eq!(texts(&doc, "h1"), ["Components"]);
}

#[tokio::test]
async fn pill_state_chip_and_flash_macros_render_their_words() {
    let app = app_with(|c| c.ui_gallery = true).await;
    let page = gallery(&app).await;
    let doc = page.html();
    let pill = doc
        .select(&sel("[data-gallery=pill] span.project"))
        .next()
        .unwrap();
    assert_eq!(pill.value().attr("data-line"), Some("1"));
    assert_eq!(pill.value().attr("title"), Some("github.com/acme/web-app"));
    assert_eq!(pill.text().collect::<String>(), "acme › web-app");
    // The org is its own, dimmer span.
    assert_eq!(
        pill.select(&sel(".project-org"))
            .map(|o| o.text().collect::<String>())
            .collect::<Vec<_>>(),
        ["acme"]
    );
    // A state mark is the glyph and then its word, never the glyph alone.
    assert!(
        page.body
            .contains(r#"<span class="aspect" data-aspect="open" aria-hidden="true"></span>open"#),
        "the state macro pairs the glyph with its word"
    );
    assert!(texts(&doc, "[data-gallery=chip] .chip").contains(&"CI failing".to_string()));
    let link = doc
        .select(&sel("[data-gallery=chip] a.chip"))
        .next()
        .unwrap();
    assert_eq!(link.value().attr("rel"), Some("noopener noreferrer"));
    assert_eq!(link.value().attr("target"), Some("_blank"));
    // Flashes: warn by default, ok for an action that went through.
    let tones: Vec<_> = doc
        .select(&sel("[data-gallery=flash] p.notice"))
        .map(|p| p.value().attr("data-tone").unwrap().to_string())
        .collect();
    assert_eq!(tones, ["warn", "ok"]);
    // Empty states name the next action when there is one.
    assert!(
        doc.select(&sel("[data-gallery=states] p.empty a[href='/ui/connect']"))
            .next()
            .is_some()
    );
    assert_eq!(
        texts(&doc, "[data-gallery=states] p.error[role=alert]"),
        ["GitHub could not merge this PR."]
    );
    // The adopt notice keeps its words and its POST, CSRF included.
    let adopt = doc
        .select(&sel("[data-component=adopt-notice]"))
        .next()
        .unwrap();
    let words = adopt.text().collect::<String>();
    assert!(words.contains("Git remote found"), "{words}");
    assert!(words.contains("this one merges into it"), "{words}");
    let form = adopt.select(&sel("form[method=post]")).next().unwrap();
    assert_eq!(form.value().attr("action"), Some("/ui/projects/p1/adopt"));
    assert!(form.select(&sel("input[name=csrf]")).next().is_some());
    assert_eq!(
        texts(&doc, "[data-component=adopt-notice] button"),
        ["Move tasks and history to it"]
    );
    // An action form always carries the CSRF field.
    for f in doc.select(&sel("[data-component=action-form]")) {
        assert!(f.select(&sel("input[name=csrf]")).next().is_some());
    }
}

/// A chip with a tip is focusable and described by a tip on the page that holds the words;
/// a chip without one is neither, and no chip keeps a `title` (hover only).
#[tokio::test]
async fn chips_with_tips_are_focusable_and_described() {
    let app = app_with(|c| c.ui_gallery = true).await;
    let page = gallery(&app).await;
    let doc = page.html();
    let tipped = "[data-gallery-tips] .chip";
    assert_eq!(
        page.attrs(tipped, "tabindex"),
        ["0", "0"],
        "span chips with a tip take focus"
    );
    assert_eq!(
        page.tips(tipped),
        [
            "Waits for axl-0000005e to be merged",
            "Merged into its stack parent's branch"
        ]
    );
    // The chip's own words stay its name: the tip sits beside it, hidden from the name.
    assert_eq!(
        texts(&doc, tipped),
        ["Blocked by axl-0000005e", "follows its stack"]
    );
    assert_eq!(
        page.attrs("[data-gallery-tips] .tip", "aria-hidden"),
        ["true", "true"]
    );
    // A link chip is focusable already: described, no tabindex.
    let link = "[data-gallery=chip] a.chip[data-chip=ci-ok]";
    assert_eq!(page.tips(link), ["Open the PR's checks"]);
    assert!(page.attrs(link, "tabindex").is_empty());
    // No tip, no tab stop.
    assert!(
        page.attrs("[data-gallery=chip] .chip[data-chip=ci-danger]", "tabindex")
            .is_empty()
    );
    assert!(
        page.attrs(".chip", "title").is_empty(),
        "chips keep no title"
    );
    // Every tip id is unique on the page.
    let ids = page.attrs(".tip", "id");
    let unique: std::collections::BTreeSet<_> = ids.iter().collect();
    assert_eq!(unique.len(), ids.len(), "{ids:?}");
}

#[test]
fn project_picker_offers_all_as_empty_and_round_trips_the_choice() {
    let picker = ProjectPicker::new("p", "project", "Project")
        .with_all("All projects")
        .option("id-1", Some("github.com/acme/a"), "a", false)
        .option("id-2", Some("github.com/acme/b"), "b", true)
        .autosubmit();
    let doc = fragment(&picker.render().unwrap());
    let select = doc.select(&sel("select#p[name=project]")).next().unwrap();
    assert_eq!(
        select.value().attr("data-component"),
        Some("project-picker")
    );
    assert!(select.value().attr("data-autosubmit").is_some());
    assert_eq!(texts(&doc, "label[for=p]"), ["Project"]);
    let all = doc.select(&sel("option")).next().unwrap();
    assert_eq!(all.value().attr("value"), Some(""));
    assert!(all.value().attr("selected").is_none());
    assert_eq!(texts(&doc, "option[selected]"), ["acme › b"]);
    assert!(
        select.value().attr("data-picker").is_some(),
        "the searchable picker"
    );
    assert_eq!(
        select.value().attr("data-picker-src"),
        Some("/ui/options/projects?q=")
    );
    for o in doc.select(&sel("option:not([value=''])")) {
        assert!(
            o.value().attr("title").is_some(),
            "every project option has its key"
        );
    }
    // Nothing chosen: "All projects" is.
    let none = ProjectPicker::new("p", "project", "Project")
        .with_all("All projects")
        .option("id-1", Some("k"), "a", false);
    let doc = fragment(&none.render().unwrap());
    assert_eq!(texts(&doc, "option[selected]"), ["All projects"]);
    // A hidden label stays for assistive tech; a required picker says so.
    let hidden = ProjectPicker::new("q", "project", "Lead project")
        .hidden_label()
        .required()
        .option("id-1", None, "a <b>", false);
    let html = hidden.render().unwrap();
    assert!(
        html.contains(
            r#"<label id="q-label" class="visually-hidden" for="q">Lead project</label>"#
        ),
        "{html}"
    );
    assert!(html.contains(" required"));
    assert!(
        html.contains("a &#60;b&#62;") || html.contains("a &lt;b&gt;"),
        "{html}"
    );
}

#[test]
fn confirm_dialog_names_its_consequence_and_marks_danger() {
    let d = ConfirmDialog::new(
        "cancel-1",
        "Cancel task…",
        "Cancel this task?",
        "It moves to Cancelled.",
        "/ui/tasks/1/cancel",
        "Cancel task",
        "tok",
    )
    .danger();
    let doc = fragment(&d.render().unwrap());
    let opener = doc.select(&sel("button[data-dialog-open]")).next().unwrap();
    assert_eq!(opener.value().attr("data-dialog-open"), Some("cancel-1"));
    assert_eq!(opener.value().attr("class"), Some("danger"));
    assert_eq!(
        texts(&doc, "dialog#cancel-1 .dialog-consequence"),
        ["It moves to Cancelled."]
    );
    assert_eq!(
        texts(&doc, "dialog form button[type=submit].danger"),
        ["Cancel task"]
    );
    assert_eq!(
        doc.select(&sel("dialog form[method=post] input[name=csrf][value=tok]"))
            .count(),
        1
    );
    let plain = ConfirmDialog::new(
        "r",
        "Release…",
        "Release?",
        "It reopens.",
        "/x",
        "Release",
        "t",
    );
    let doc = fragment(&plain.render().unwrap());
    assert!(doc.select(&sel(".danger")).next().is_none());
}

#[test]
fn data_table_and_composer_escape_and_label() {
    let table = DataTable::new(
        "Repos",
        vec![Column::text("Repo"), Column::num("PRs")],
        "No repos.",
    )
    .row(vec![Cell::link("<script>", "/ui/projects"), Cell::new(3)]);
    let html = table.render().unwrap();
    assert!(!html.contains("<script>"), "{html}");
    let doc = fragment(&html);
    assert_eq!(texts(&doc, "caption"), ["Repos"]);
    assert_eq!(texts(&doc, "td.num"), ["3"]);
    let empty = DataTable::new("Repos", vec![Column::text("Repo")], "No repos.");
    assert_eq!(
        texts(&fragment(&empty.render().unwrap()), "p.empty"),
        ["No repos."]
    );

    let composer = Composer::new("c", "/ui/messages", "tok", "Reply to codex", "Send reply")
        .hidden("reply_to", "m1")
        .quick_replies(vec!["yes".into()])
        .with_importance();
    let doc = fragment(&composer.render().unwrap());
    assert_controls_labelled(&doc, "composer");
    assert_post_forms_have_csrf(&doc, "composer");
    assert_eq!(texts(&doc, "button.quick-reply[name=option]"), ["yes"]);
    assert_eq!(texts(&doc, "label[for=c]"), ["Reply to codex"]);
}

/// Every page renders through the one shell: one top bar with its pulse and the wake-ups
/// switch (Engine and Metrics included), the current tab marked, and the page's rules kept.
#[tokio::test]
async fn every_page_renders_through_the_shell() {
    let app = app().await;
    let infra = app.agent(INFRA, "mbp", "claude-code").await;
    let task = app.task(&infra, "Ship the shell", None).await;
    let cookie = app.login().await;
    for (path, current) in [
        ("/ui/".to_string(), "Home"),
        ("/ui/board".to_string(), "Board"),
        ("/ui/needs".to_string(), "Needs you"),
        ("/ui/usage".to_string(), "Usage"),
        ("/ui/metrics".to_string(), "Metrics"),
        ("/ui/engine".to_string(), "Engine"),
        ("/ui/activity".to_string(), "Activity"),
        ("/ui/chat".to_string(), "Chat"),
        ("/ui/projects".to_string(), "Projects"),
        ("/ui/fleet".to_string(), "Fleet"),
        ("/ui/tokens".to_string(), "Tokens"),
        ("/ui/settings".to_string(), "Settings"),
        (format!("/ui/tasks/{}", task.id), "Board"),
        ("/ui/connect".to_string(), "Approve a"),
    ] {
        let page = app.get(&path, Some(&cookie)).await;
        assert_eq!(page.status, StatusCode::OK, "{path}: {}", page.body);
        let doc = page.html();
        assert_eq!(doc.select(&sel("header.topbar")).count(), 1, "{path}");
        assert_eq!(
            select_texts(&page, "nav.tabs a[aria-current=page]")
                .iter()
                .map(|t| t.split_whitespace().take(2).collect::<Vec<_>>().join(" "))
                .collect::<Vec<_>>(),
            [current.to_string()],
            "{path}"
        );
        assert!(
            select_texts(&page, "#pulse .pulse-item")
                .iter()
                .any(|t| t.ends_with("live")),
            "{path}: the pulse counts"
        );
        assert!(
            doc.select(&sel(".wake > button[data-dialog-open]"))
                .next()
                .is_some(),
            "{path}: the Wake-ups toggle"
        );
        assert!(
            doc.select(&sel("html[data-theme]")).next().is_some(),
            "{path}: the owner's theme"
        );
        assert_glyphs_have_words(&doc, &path);
        assert_post_forms_have_csrf(&doc, &path);
    }
    // Signed out, the bare variant: no bar.
    let login = app.get("/ui/login", None).await;
    assert!(login.html().select(&sel("header.topbar")).next().is_none());
}
