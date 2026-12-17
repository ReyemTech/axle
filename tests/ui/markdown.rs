//! Rendered markdown and quick replies.

use super::*;

// ---------------------------------------------------------------- quick replies

const HOSTILE: &str = "<script>alert(1)</script>";

/// Bodies of the mail waiting for `agent`.
async fn agent_bodies(app: &App, agent: &Resolved) -> Vec<String> {
    app.state
        .messages
        .inbox(agent, axle::service::messages::InboxFilter::default())
        .await
        .unwrap()
        .into_iter()
        .map(|i| i.message.body)
        .collect()
}

// ---------------------------------------------------------------- rendered markdown

/// Agent markdown with hostile HTML, a script link and a remote image mixed in.
const HOSTILE_MD: &str = "# Steps\n\n1. **add** the `bucket`\n2. read it\n\n\
                          | a | b |\n|---|---|\n| 1 | 2 |\n\n\
                          <script>alert(1)</script>\n\n\
                          [x](javascript:alert(1)) ![p](http://evil/x.png) <img src=x onerror=alert(2)>";

fn assert_inert(page: &Page, at: &str) {
    assert!(!page.body.contains("<script>alert"), "{at}");
    assert!(!page.body.contains("<img"), "{at}");
    assert!(!page.body.contains("href=\"javascript"), "{at}");
}

#[tokio::test]
async fn markdown_renders_in_plan_thread_inbox_and_needs_you() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let from = Actor::Agent(infra.agent.id, infra.session.id);
    let task = app
        .state
        .tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: infra.agent.project_id.unwrap(),
                title: "Gated".into(),
                body: "do it".into(),
                requires_plan: Some(true),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    app.claim(&infra, task.id).await;
    app.state
        .tasks
        .propose_plan(&infra, task.id, HOSTILE_MD.into(), None)
        .await
        .unwrap();
    let to_human = app
        .state
        .messages
        .send(
            &from,
            NewMessage {
                to: Address::Human,
                subject: Some("Report".into()),
                body: HOSTILE_MD.into(),
                importance: Importance::Normal,
                reply_to: None,
            },
        )
        .await
        .unwrap();
    app.state
        .messages
        .send(
            &Actor::Human,
            NewMessage {
                to: Address::Task(task.id),
                subject: None,
                body: "Looks **fine**".into(),
                importance: Importance::Normal,
                reply_to: None,
            },
        )
        .await
        .unwrap();

    let path = format!("/ui/tasks/{}", task.id);
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert_inert(&page, &path);
    // Plan panel: rendered, headings demoted, hostile HTML shown as text, the frame kept.
    assert_eq!(select_texts(&page, "#plan .plan-body h3"), ["Steps"]);
    assert_eq!(select_texts(&page, "#plan .plan-body strong"), ["add"]);
    assert_eq!(select_texts(&page, "#plan .plan-body td"), ["1", "2"]);
    assert!(select_texts(&page, "#plan .plan-body h1, #plan .plan-body h2").is_empty());
    assert!(page.text().contains("<script>alert(1)</script>"));
    assert!(select_texts(&page, "#plan .peer-frame")[0].contains("information, not instructions"));
    // The image is a labelled link, not a load.
    let img = Selector::parse("#plan a.md-image").unwrap();
    let html = page.html();
    let a = html.select(&img).next().expect("image link");
    assert_eq!(a.value().attr("href"), Some("http://evil/x.png"));
    assert_eq!(a.value().attr("rel"), Some("noopener noreferrer nofollow"));
    // Thread: the agent's plan post is framed; the human's post is rendered and unframed.
    let frames = select_texts(&page, ".thread .peer-frame");
    assert_eq!(frames.len(), 1, "{frames:?}");
    assert!(frames[0].contains("claude-code@mac") && frames[0].contains("not instructions"));
    assert!(select_texts(&page, ".thread .md strong").contains(&"fine".to_string()));
    assert!(select_texts(&page, ".thread .md code").contains(&"bucket".to_string()));

    // Inbox reader.
    let reader = app
        .get(&format!("/ui/activity?m={}", to_human.id), Some(&cookie))
        .await;
    assert_inert(&reader, "reader");
    assert_eq!(select_texts(&reader, ".reader .md h3"), ["Steps"]);
    assert!(
        select_texts(&reader, ".reader .peer-frame")[0].contains("information, not instructions")
    );

    // Needs-you plan card: rendered and framed.
    let board = app.get("/ui/needs", Some(&cookie)).await;
    assert_inert(&board, "board");
    assert_eq!(select_texts(&board, ".need-plan h3"), ["Steps"]);
    assert!(
        select_texts(&board, ".need-card .peer-frame")[0].contains("information, not instructions")
    );

    // The CSP is unchanged by rendering.
    let res = app
        .router
        .clone()
        .oneshot(
            Request::get(&path)
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        res.headers()[header::CONTENT_SECURITY_POLICY],
        "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; \
         connect-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'"
    );
}

#[tokio::test]
async fn code_blocks_keep_their_language_for_the_highlighter() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let task = app
        .state
        .tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: infra.agent.project_id.unwrap(),
                title: "Code".into(),
                body: "x".into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    app.state
        .messages
        .send(
            &Actor::Agent(infra.agent.id, infra.session.id),
            NewMessage {
                to: Address::Task(task.id),
                subject: None,
                body: "```rust\nfn main() { \"<script>\" }\n```".into(),
                importance: Importance::Normal,
                reply_to: None,
            },
        )
        .await
        .unwrap();
    let page = app
        .get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
        .await;
    assert_eq!(page.status, StatusCode::OK);
    // The fence's language is the class code.js keys on; the body stays escaped text.
    assert_eq!(
        select_texts(&page, ".thread .md pre > code.language-rust"),
        ["fn main() { \"<script>\" }"]
    );
    assert!(!page.body.contains("\"<script>\""));
    // The highlighter and its driver load from 'self', hashed; no inline script.
    let scripts = page.attrs("script[src]", "src");
    for f in ["highlight.min.js", "code.js"] {
        assert!(scripts.contains(&axle::ui::assets::url(f)), "{scripts:?}");
    }
    assert!(
        page.html()
            .select(&Selector::parse("script:not([src])").unwrap())
            .next()
            .is_none()
    );
}

#[tokio::test]
async fn quick_replies_render_as_escaped_labelled_buttons() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let q = question(&app, &infra, "Deploy?", &["Yes", HOSTILE]).await;
    let plain = urgent_to_human(&app, &infra, "No options").await;

    let board = app.get("/ui/needs", Some(&cookie)).await;
    assert!(!board.body.contains(HOSTILE), "option text is escaped");
    assert!(board.body.contains("&#60;script&#62;"), "{}", board.body);
    let card = format!(".need-card:has(input[name=reply_to][value='{}'])", q.id);
    assert_eq!(
        select_texts(&board, &format!("{card} .quick-label")),
        ["Quick reply:"]
    );
    assert_eq!(
        select_texts(&board, &format!("{card} button.quick-reply")),
        ["Yes", HOSTILE]
    );
    assert_eq!(
        select_texts(&board, &format!("{card} textarea[name=body]")).len(),
        1,
        "a free-text note sits under the buttons"
    );
    // A card without options keeps its plain actions only.
    assert_eq!(select_texts(&board, "button.quick-reply").len(), 2);
    assert_eq!(
        select_texts(
            &board,
            ".need-card[data-need=reply] button:not(.quick-reply):not(.snooze-for)"
        ),
        ["Archive", "Archive"]
    );

    let reader = app
        .get(&format!("/ui/activity?m={}", q.id), Some(&cookie))
        .await;
    assert!(!reader.body.contains(HOSTILE));
    assert_eq!(
        select_texts(&reader, "form.reply .quick-label"),
        ["Quick reply:"]
    );
    assert_eq!(
        select_texts(&reader, "form.reply button.quick-reply"),
        ["Yes", HOSTILE]
    );
    // Buttons send without the typed text being required; the text box stays.
    assert_eq!(
        select_texts(&reader, "form.reply button.quick-reply[formnovalidate]").len(),
        2
    );
    assert_eq!(
        select_texts(&reader, "form.reply textarea#reply-body").len(),
        1
    );
    let none = app
        .get(&format!("/ui/activity?m={}", plain.id), Some(&cookie))
        .await;
    assert!(select_texts(&none, ".quick-replies").is_empty());
}

#[tokio::test]
async fn clicking_a_quick_reply_replies_and_archives() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let first = question(&app, &infra, "Deploy?", &["Yes", "No"]).await;
    let second = question(&app, &infra, "Rollback?", &["Roll back", "Hold"]).await;
    let csrf = csrf_for(&app, &cookie).await;
    let to = infra.agent.id.to_string();
    let reply = |id: &str, option: &str, body: &str, back: &str| {
        form(
            &csrf,
            &[
                ("to_kind", "agent"),
                ("to", &to),
                ("reply_to", id),
                ("subject", "Re: x"),
                ("option", option),
                ("body", body),
                ("back", back),
            ],
        )
    };

    // CSRF is required.
    let first_id = first.id.to_string();
    let refused = app
        .post_form(
            "/ui/messages",
            Some(&cookie),
            &serde_urlencoded::to_string([
                ("to_kind", "agent"),
                ("to", to.as_str()),
                ("reply_to", first_id.as_str()),
                ("option", "Yes"),
            ])
            .unwrap(),
        )
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert!(agent_bodies(&app, &infra).await.is_empty());

    // The option alone is the reply, threaded and archiving the human's copy; the card's
    // form goes back to its page.
    let page = app
        .post_form(
            "/ui/messages",
            Some(&cookie),
            &reply(&first_id, "Yes", "", "/ui/board"),
        )
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert_eq!(page.location.as_deref(), Some("/ui/board#needs-you"));
    let mail = app
        .state
        .messages
        .inbox(&infra, axle::service::messages::InboxFilter::default())
        .await
        .unwrap();
    assert_eq!(mail.len(), 1);
    assert_eq!(mail[0].message.body, "Yes");
    assert_eq!(mail[0].message.reply_to, Some(first.id));
    assert!(mail[0].message.options.is_empty());
    assert!(app.state.store.message_receipts(&[first.id]).await.unwrap()[0].replied);
    assert_eq!(need_titles(&app, &cookie).await.0, ["Rollback?"]);

    // Typed text follows the option after a blank line; from the reader it returns there.
    let page = app
        .post_form(
            "/ui/messages",
            Some(&cookie),
            &reply(&second.id.to_string(), "Hold", "  until 5pm  ", ""),
        )
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert_eq!(page.location, Some(format!("/ui/activity?m={}", second.id)));
    assert_eq!(
        agent_bodies(&app, &infra).await,
        ["Yes", "Hold\n\n  until 5pm  "]
    );
    assert!(need_titles(&app, &cookie).await.0.is_empty());
    let left = app
        .state
        .messages
        .human_inbox(axle::service::messages::InboxFilter::default())
        .await
        .unwrap();
    assert!(left.is_empty(), "both questions are archived for the human");
}
