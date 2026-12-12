//! Picker searches (`Store::agent_options`, `Store::task_options`) on both backends: the
//! text match, the project filter, the ranking (prefix, then recent activity) and the limit.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::domain::{ProjectId, SessionId, TaskId, short_id};
use axle::service::tasks::{Caller, NewTask, TaskService};
use axle::store::{OPTION_LIMIT_MAX, OptionSearch, Store};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-11 9:00 UTC);

fn search(project: Option<ProjectId>, text: &str, limit: u32) -> OptionSearch {
    OptionSearch {
        project,
        text: Some(text.into()),
        limit,
    }
}

store_matrix!(agent_options_match_rank_and_limit, |store: Arc<
    dyn Store,
>| async move {
    let infra = store
        .upsert_project("github.com/acme/infra", "Infra", T0)
        .await
        .unwrap();
    let web = store
        .upsert_project("github.com/acme/web", "Web 50%", T0)
        .await
        .unwrap();
    let old = store
        .upsert_agent(Some(infra.id), "mac-studio", "claude-code", T0)
        .await
        .unwrap();
    let busy = store
        .upsert_agent(Some(web.id), "mbp", "codex", T0 + Duration::seconds(1))
        .await
        .unwrap();
    let idle = store
        .upsert_agent(None, "studio-2", "opencode", T0 + Duration::seconds(2))
        .await
        .unwrap();
    // `busy` called a tool last; `old` before it; `idle` never had a session.
    let token = common::token(&*store).await;
    for (agent, at) in [(old.id, 10), (busy.id, 20)] {
        let s = SessionId::new();
        store.create_session(s, agent, token, T0).await.unwrap();
        store
            .touch_tool_call(s, T0 + Duration::minutes(at))
            .await
            .unwrap();
    }
    let ids = |found: &[axle::store::AgentMatch]| -> Vec<_> {
        found.iter().map(|m| m.agent.id).collect()
    };

    // No text: every agent, most recently active first, never-active last.
    let all = store
        .agent_options(&OptionSearch {
            limit: 10,
            ..OptionSearch::default()
        })
        .await
        .unwrap();
    assert_eq!(ids(&all), [busy.id, old.id, idle.id]);
    assert_eq!(all[0].last_active_at, Some(T0 + Duration::minutes(20)));
    assert_eq!(all[2].last_active_at, None);

    // "studio" is inside `old`'s host and starts `idle`'s: the prefix match ranks first
    // though `old` was active more recently.
    let found = store
        .agent_options(&search(None, "STUDIO", 10))
        .await
        .unwrap();
    assert_eq!(ids(&found), [idle.id, old.id]);

    // The home project's name or key matches too; `%` is literal.
    let found = store.agent_options(&search(None, "50%", 10)).await.unwrap();
    assert_eq!(ids(&found), [busy.id]);
    assert!(
        store
            .agent_options(&search(None, "5_%", 10))
            .await
            .unwrap()
            .is_empty()
    );
    let found = store
        .agent_options(&search(None, "acme/infra", 10))
        .await
        .unwrap();
    assert_eq!(ids(&found), [old.id]);

    // The project filter, and the limit.
    let found = store
        .agent_options(&OptionSearch {
            project: Some(infra.id),
            text: None,
            limit: 10,
        })
        .await
        .unwrap();
    assert_eq!(ids(&found), [old.id]);
    let found = store
        .agent_options(&OptionSearch {
            limit: 1,
            ..OptionSearch::default()
        })
        .await
        .unwrap();
    assert_eq!(ids(&found), [busy.id]);
});

store_matrix!(task_options_match_rank_and_limit, |store: Arc<
    dyn Store,
>| async move {
    let clock = Arc::new(TestClock::new(T0));
    let svc = TaskService::new(
        store.clone(),
        clock.clone(),
        Duration::minutes(15),
        Duration::hours(2),
        Duration::seconds(90),
    );
    let infra = store
        .upsert_project("github.com/acme/infra", "Infra", T0)
        .await
        .unwrap();
    let web = store
        .upsert_project("github.com/acme/web", "Web", T0)
        .await
        .unwrap();
    let mut made = Vec::new();
    for (project, title, extra) in [
        (infra.id, "Fix the deploy", vec![]),
        (infra.id, "Deploy the docs", vec![]),
        (web.id, "Web: redeploy on push", vec![infra.id]),
        (web.id, "Unrelated 100% work", vec![]),
    ] {
        clock.advance(Duration::minutes(1));
        let t = svc
            .create(
                Caller::Human,
                NewTask {
                    project_id: project,
                    title: title.into(),
                    body: "body".into(),
                    extra_projects: extra,
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        made.push(t.id);
    }
    let [fix, docs, redeploy, unrelated]: [TaskId; 4] = made.try_into().unwrap();
    let ids =
        |found: &[axle::store::TaskMatch]| -> Vec<TaskId> { found.iter().map(|m| m.id).collect() };

    // No text: newest update first.
    let all = store
        .task_options(&OptionSearch {
            limit: 10,
            ..OptionSearch::default()
        })
        .await
        .unwrap();
    assert_eq!(ids(&all), [unrelated, redeploy, docs, fix]);
    assert_eq!(all[3].title, "Fix the deploy");
    assert_eq!(all[3].project_id, infra.id);

    // "deploy": the title that starts with it first, then the newest substrings.
    let found = store
        .task_options(&search(None, "deploy", 10))
        .await
        .unwrap();
    assert_eq!(ids(&found), [docs, redeploy, fix]);

    // A project matches its own tasks and those spanning it.
    let found = store
        .task_options(&search(Some(infra.id), "deploy", 10))
        .await
        .unwrap();
    assert_eq!(ids(&found), [docs, redeploy, fix]);
    let found = store
        .task_options(&search(Some(web.id), "deploy", 10))
        .await
        .unwrap();
    assert_eq!(ids(&found), [redeploy]);

    // A short id, with or without its prefix; `%` is literal.
    let short = short_id(fix);
    for text in [
        short.clone(),
        short[4..].to_uppercase(),
        short[..8].to_string(),
    ] {
        let found = store.task_options(&search(None, &text, 10)).await.unwrap();
        assert_eq!(ids(&found)[0], fix, "{text}");
    }
    let found = store.task_options(&search(None, "100%", 10)).await.unwrap();
    assert_eq!(ids(&found), [unrelated]);
    assert!(
        store
            .task_options(&search(None, "1_0%", 10))
            .await
            .unwrap()
            .is_empty()
    );

    // The limit, capped.
    let found = store.task_options(&search(None, "", 2)).await.unwrap();
    assert_eq!(ids(&found), [unrelated, redeploy]);
    for i in 0..OPTION_LIMIT_MAX {
        svc.create(
            Caller::Human,
            NewTask {
                project_id: web.id,
                title: format!("filler {i}"),
                body: "body".into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    }
    let found = store
        .task_options(&search(None, "", OPTION_LIMIT_MAX + 10))
        .await
        .unwrap();
    assert_eq!(found.len(), OPTION_LIMIT_MAX as usize);
});
