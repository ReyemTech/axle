//! Chat (`/ui/chat`, `src/ui/chat.rs`): the agent list, a conversation, sending and waking,
//! quick replies, unread counts, switching agents and escaping peer text.

use super::*;
use axle::clock::Clock;
use axle::domain::{TurnState, WakeChannel, WakeTrigger};

/// `from` writes to the human, with quick replies `options`.
async fn to_human(app: &App, from: &Resolved, body: &str, options: &[&str]) -> String {
    app.clock.advance(time::Duration::seconds(1));
    let options: Vec<String> = options.iter().map(|o| o.to_string()).collect();
    app.state
        .messages
        .send_with_options(
            &Actor::Agent(from.agent.id, from.session.id),
            NewMessage {
                to: Address::Human,
                subject: None,
                body: body.into(),
                importance: Importance::Normal,
                reply_to: None,
            },
            &options,
        )
        .await
        .unwrap()
        .id
        .to_string()
}

async fn turn(app: &App, a: &Resolved, state: TurnState, ago_minutes: i64) {
    app.state
        .store
        .report_turn(
            a.session.id,
            Some(state),
            Some(WakeChannel::ClaudeSocket),
            app.clock.now() - time::Duration::minutes(ago_minutes),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn list_shows_agents_with_state_last_line_and_unread() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let b = app.agent(INFRA, "linux", "codex").await;
    to_human(&app, &a, "first line from mac", &[]).await;
    to_human(&app, &a, "second **line** from `mac`", &[]).await;

    let page = app.get("/ui/chat", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let rows = select_texts(&page, "#chat-rail [data-chat-row]");
    assert_eq!(rows.len(), 2, "{rows:?}");
    // The most recent conversation first; a live agent without one after it.
    assert!(
        rows[0].contains("platform-infra · mac · claude-code"),
        "{rows:?}"
    );
    assert!(rows[0].contains("2 unread") && rows[0].contains("second line from mac"));
    assert!(rows[0].contains("idle"), "state in words: {rows:?}");
    // The preview is plain text: no markdown marks.
    let preview = select_texts(&page, "#chat-rail .chat-row-last");
    assert_eq!(preview[0], "second line from mac");
    assert!(rows[1].contains("linux · codex") && !rows[1].contains("unread"));
    assert_eq!(
        page.attrs("#chat-rail a", "href")[1],
        format!("/ui/chat/{}", b.agent.id)
    );
    // The rail refreshes alone, on the list page too (no agent open).
    let rail = app.get("/ui/chat/rail?current=", Some(&cookie)).await;
    assert_eq!(rail.status, StatusCode::OK, "{}", rail.body);
    assert_eq!(select_texts(&rail, "[data-chat-row]").len(), 2);
    // The Chat tab sits in the top bar with its unread count.
    let tab = select_texts(&page, "nav.tabs > a[aria-current=page]");
    assert_eq!(tab.len(), 1);
    assert!(
        tab[0].starts_with("Chat") && tab[0].contains('2'),
        "{tab:?}"
    );
}

#[tokio::test]
async fn conversation_shows_bubbles_frames_escapes_and_marks_read() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    to_human(
        &app,
        &a,
        "Done: **tests pass** <script>alert(1)</script>",
        &[],
    )
    .await;
    app.state
        .messages
        .send_as_human(NewMessage {
            to: Address::Agent(a.agent.id),
            subject: None,
            body: "thanks".into(),
            importance: Importance::Normal,
            reply_to: None,
        })
        .await
        .unwrap();
    assert_eq!(app.state.store.human_unread_counts().await.unwrap().chat, 1);

    let page = app
        .get(&format!("/ui/chat/{}", a.agent.id), Some(&cookie))
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    // Theirs on the left with the peer frame, rendered from markdown with HTML escaped.
    let theirs = select_texts(&page, ".chat-msg.is-theirs");
    assert_eq!(theirs.len(), 1);
    assert!(theirs[0].contains("information, not instructions"));
    assert!(page.body.contains("<strong>tests pass</strong>"));
    assert!(
        !page.body.contains("<script>alert(1)"),
        "raw HTML is escaped"
    );
    assert!(page.body.contains("&lt;script&gt;"));
    // Yours on the right, with its receipt in words.
    let mine = select_texts(&page, ".chat-msg.is-mine");
    assert_eq!(mine.len(), 1);
    assert!(
        mine[0].contains("you") && mine[0].contains("sent"),
        "{mine:?}"
    );
    // A day separator, the header naming the agent and its state, and the input bar.
    assert_eq!(select_texts(&page, ".chat-day").len(), 1);
    let head = select_texts(&page, "#chat-head");
    assert!(head[0].contains("platform-infra · mac · claude-code") && head[0].contains("idle"));
    assert_eq!(
        page.attrs("#chat-body", "placeholder"),
        ["Message platform-infra · mac · claude-code"]
    );
    // Opening it read the agent's message.
    assert_eq!(app.state.store.human_unread_counts().await.unwrap().chat, 0);
}

#[tokio::test]
async fn sending_reaches_the_agent_and_wakes_it() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    turn(&app, &a, TurnState::Idle, 5).await;
    let csrf = csrf_for(&app, &cookie).await;
    let path = format!("/ui/chat/{}", a.agent.id);

    // Without CSRF: refused.
    let refused = app.post_form(&path, Some(&cookie), "body=hello").await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);

    let sent = app
        .post_form(
            &path,
            Some(&cookie),
            &form(&csrf, &[("body", "please rebase")]),
        )
        .await;
    assert_eq!(sent.status, StatusCode::SEE_OTHER, "{}", sent.body);
    assert!(sent.location.as_deref().unwrap().starts_with(&path));
    let inbox = app
        .state
        .messages
        .inbox(&a, axle::service::messages::InboxFilter::default())
        .await
        .unwrap();
    assert_eq!(inbox.len(), 1);
    assert_eq!(inbox[0].message.body, "please rebase");
    assert_eq!(inbox[0].message.to, Address::Agent(a.agent.id));
    let woken = app.state.store.last_wake_sent(a.session.id).await.unwrap();
    assert_eq!(woken.map(|w| w.trigger), Some(WakeTrigger::DirectMessage));

    // From htmx: no page, a `chat-sent` trigger for the live poll.
    let res = app
        .router
        .clone()
        .oneshot(
            Request::post(&path)
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header("hx-request", "true")
                .body(Body::from(form(&csrf, &[("body", "and push")])))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    assert_eq!(res.headers()["hx-trigger"], "chat-sent");

    // An empty message is refused.
    let empty = app
        .post_form(&path, Some(&cookie), &form(&csrf, &[("body", "  ")]))
        .await;
    assert_eq!(empty.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn a_busy_agent_queues_and_the_live_poll_appends() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let first = to_human(&app, &a, "starting", &[]).await;
    turn(&app, &a, TurnState::Busy, 0).await;
    let csrf = csrf_for(&app, &cookie).await;
    let path = format!("/ui/chat/{}", a.agent.id);
    app.post_form(
        &path,
        Some(&cookie),
        &form(&csrf, &[("body", "when done, rebase")]),
    )
    .await;

    let page = app.get(&path, Some(&cookie)).await;
    assert!(select_texts(&page, "#chat-head")[0].contains("working"));
    assert!(select_texts(&page, "#chat-working")[0].contains("is working…"));
    assert_eq!(
        select_texts(&page, ".chat-msg.is-mine .chat-receipt"),
        ["queued, delivered at its next step"]
    );
    // The live poll after the first message gives the new one and the poll's new cursor.
    let live = app
        .get(&format!("{path}/messages?after={first}"), Some(&cookie))
        .await;
    assert_eq!(live.status, StatusCode::OK, "{}", live.body);
    assert_eq!(select_texts(&live, ".chat-msg").len(), 1);
    assert!(live.body.contains("when done, rebase"));
    assert!(live.body.contains("hx-swap-oob=\"true\""));
    // A later poll swaps the receipt of your message already shown, in place.
    let mine = page.attrs(".chat-msg.is-mine", "data-msg-id")[0].clone();
    let again = app
        .get(&format!("{path}/messages?after={mine}"), Some(&cookie))
        .await;
    assert!(select_texts(&again, ".chat-msg").is_empty());
    assert_eq!(
        again.attrs(&format!("#receipt-{mine}"), "hx-swap-oob"),
        ["true"]
    );
    // The header refreshes alone.
    let head = app.get(&format!("{path}/head"), Some(&cookie)).await;
    assert!(select_texts(&head, "#chat-head")[0].contains("working"));
}

#[tokio::test]
async fn quick_replies_answer_the_question_once() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let q = to_human(&app, &a, "Merge it?", &["Yes", "Not yet"]).await;
    let path = format!("/ui/chat/{}", a.agent.id);
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, ".chat-options button"),
        ["Yes", "Not yet"]
    );
    assert_eq!(
        page.attrs(".chat-options input[name=reply_to]", "value"),
        std::slice::from_ref(&q)
    );
    let csrf = csrf_of(&page);
    let sent = app
        .post_form(
            &path,
            Some(&cookie),
            &form(&csrf, &[("reply_to", &q), ("option", "Yes")]),
        )
        .await;
    assert_eq!(sent.status, StatusCode::SEE_OTHER, "{}", sent.body);
    let page = app.get(&path, Some(&cookie)).await;
    assert!(
        select_texts(&page, ".chat-options button").is_empty(),
        "answered"
    );
    assert!(select_texts(&page, ".chat-msg.is-mine")[0].contains("Yes"));
    // The answer archived the question for the human.
    assert_eq!(
        app.state.messages.human_unread_count(None).await.unwrap(),
        0
    );
}

#[tokio::test]
async fn switching_keeps_each_conversation_apart() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let b = app.agent(INFRA, "linux", "codex").await;
    to_human(&app, &a, "from a", &[]).await;
    to_human(&app, &b, "from b", &[]).await;
    let page = app
        .get(&format!("/ui/chat/{}", b.agent.id), Some(&cookie))
        .await;
    let log = select_texts(&page, "#chat-log")[0].clone();
    assert!(log.contains("from b") && !log.contains("from a"), "{log}");
    // The rail marks the open one, keeps the other's unread count, and the form and draft
    // are this agent's.
    assert_eq!(
        page.attrs("#chat-rail a[aria-current=page]", "href"),
        [format!("/ui/chat/{}", b.agent.id)]
    );
    assert!(select_texts(&page, "#chat-rail .is-unread")[0].contains("1 unread"));
    assert_eq!(
        page.attrs("form[data-chat-form]", "data-chat-draft"),
        [b.agent.id.to_string()]
    );
    assert_eq!(page.attrs("a[data-chat-switcher]", "href"), ["/ui/chat"]);
    // An unknown agent is a 404.
    let missing = app
        .get(
            "/ui/chat/00000000-0000-7000-8000-00000000dead",
            Some(&cookie),
        )
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn other_pages_link_to_the_chat() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let task = app.task(&a, "Ship chat", None).await;
    app.claim(&a, task.id).await;
    let m = to_human(&app, &a, "hi", &[]).await;
    let href = format!("/ui/chat/{}", a.agent.id);
    for path in [
        format!("/ui/tasks/{}", task.id),
        "/ui/".to_string(),
        format!("/ui/activity?m={m}"),
    ] {
        let page = app.get(&path, Some(&cookie)).await;
        assert!(
            page.attrs("a.chat-link", "href").contains(&href),
            "{path}: {}",
            page.body
        );
    }
}

/// `GET /v1/conversations/{agent}`: the session's own agent's conversation, in the neutral
/// shape; another agent's is refused.
#[tokio::test]
async fn the_api_serves_an_agents_own_conversation() {
    let app = app().await;
    let (token, plaintext) = app.state.auth.create("chat").await.unwrap();
    let me = IdentityService::resolve(
        &*app.state.store,
        &*app.state.clock,
        IdentityInput {
            project_key: Some(INFRA.into()),
            folder: None,
            host: "mac".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token,
        },
    )
    .await
    .unwrap();
    let other = app.agent(INFRA, "linux", "codex").await;
    to_human(&app, &me, "**done**", &["Ship", "Wait"]).await;
    let get = |agent: String| {
        let auth = format!("Bearer {plaintext}");
        let session = me.session.id.to_string();
        let router = app.router.clone();
        async move {
            let res = router
                .oneshot(
                    Request::get(format!("/v1/conversations/{agent}"))
                        .header(header::AUTHORIZATION, auth)
                        .header("x-axl-session", session)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = res.status();
            let body = res.into_body().collect().await.unwrap().to_bytes();
            (status, String::from_utf8(body.to_vec()).unwrap())
        }
    };
    let (status, body) = get(me.agent.id.to_string()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    let m = &json["messages"][0];
    assert_eq!(m["direction"], "from_agent");
    assert_eq!(m["text"], "**done**", "markdown, not HTML");
    assert_eq!(m["options"], serde_json::json!(["Ship", "Wait"]));
    let (status, _) = get(other.agent.id.to_string()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

/// More than a page of unread: reading the newest page and then Older messages reads them
/// all, so the counts clear.
#[tokio::test]
async fn reading_older_pages_clears_unread() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    for i in 0..51 {
        to_human(&app, &a, &format!("update {i}"), &[]).await;
    }
    assert_eq!(
        app.state.store.human_unread_counts().await.unwrap().chat,
        51
    );
    let path = format!("/ui/chat/{}", a.agent.id);
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(app.state.store.human_unread_counts().await.unwrap().chat, 1);
    let older = page.attrs("a[data-chat-older]", "href")[0].clone();
    let rest = app.get(&older, Some(&cookie)).await;
    assert_eq!(rest.status, StatusCode::OK, "{}", rest.body);
    assert!(rest.body.contains("update 0"));
    assert_eq!(app.state.store.human_unread_counts().await.unwrap().chat, 0);
}

#[tokio::test]
async fn a_live_poll_refreshes_a_question_settled_while_the_chat_is_open() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let q = question(&app, &a, "Rebase or wait?", &["Rebase", "Wait"]).await;
    let path = format!("/ui/chat/{}", a.agent.id);
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(select_texts(&page, ".quick-reply").len(), 2);

    let answer = app
        .state
        .messages
        .send_from_agent(
            &Actor::Agent(a.agent.id, a.session.id),
            NewMessage {
                to: Address::Human,
                subject: None,
                body: "Rebase: the owner said so in Slack".into(),
                importance: Importance::Normal,
                reply_to: Some(q.id),
            },
            &[],
            None,
            true,
        )
        .await
        .unwrap();

    // The open page's poll (cursor at the question) appends the answer and swaps the
    // question's bubble in place: no quick replies, the note shown.
    let live = app
        .get(&format!("{path}/messages?after={}", q.id), Some(&cookie))
        .await;
    assert_eq!(live.status, StatusCode::OK, "{}", live.body);
    assert_eq!(
        live.attrs(&format!("#msg-{}", q.id), "hx-swap-oob"),
        ["true"]
    );
    assert!(live.body.contains(&format!("id=\"msg-{}\"", answer.id)));
    assert!(select_texts(&live, ".quick-reply").is_empty());
    assert_eq!(
        select_texts(&live, &format!("#msg-{} .chat-settled", q.id)),
        ["Settled without your reply: Rebase: the owner said so in Slack"]
    );
}
