//! The session prune (`Store::prune_idle_sessions`): dead, empty sessions (one-shot runs such
//! as `codex review`) are hidden from session lists, then deleted.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::domain::{SessionId, TokenId};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, NewTask, TaskService};
use axle::store::{IDLE_SESSION_HIDE, IDLE_SESSION_PURGE, SessionPrune, Store};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-11 9:00 UTC);

async fn session_as(
    store: &Arc<dyn Store>,
    clock: &TestClock,
    token: TokenId,
    id: SessionId,
) -> Resolved {
    IdentityService::resolve(
        &**store,
        clock,
        IdentityInput {
            project_key: Some("github.com/reyemtech/axle".into()),
            folder: None,
            host: "MacMini".into(),
            harness: "codex".into(),
            session: id,
            token,
        },
    )
    .await
    .unwrap()
}

/// The prune at `now`, with the production thresholds.
async fn prune(store: &Arc<dyn Store>, now: OffsetDateTime) -> SessionPrune {
    store
        .prune_idle_sessions(now - IDLE_SESSION_HIDE, now - IDLE_SESSION_PURGE, now)
        .await
        .unwrap()
}

async fn listed(store: &Arc<dyn Store>) -> Vec<SessionId> {
    store
        .list_sessions(None)
        .await
        .unwrap()
        .into_iter()
        .map(|(_, s)| s.id)
        .collect()
}

store_matrix!(dead_empty_sessions_are_hidden_then_purged, |store: Arc<
    dyn Store,
>| async move {
    let clock = Arc::new(TestClock::new(T0));
    let token = common::token(&*store).await;
    let session = |store: &Arc<dyn Store>, clock: &Arc<TestClock>| {
        let (store, clock) = (store.clone(), clock.clone());
        async move { session_as(&store, &clock, token, SessionId::new()).await }
    };
    // A one-shot run: registered, reported a tool, then went away.
    let oneshot = session(&store, &clock).await;
    store
        .record_session_tool(oneshot.session.id, "shell", T0)
        .await
        .unwrap();
    // A session that created a task: never pruned, however long it is dead.
    let worker = session(&store, &clock).await;
    let tasks = TaskService::new(
        store.clone(),
        clock.clone(),
        Duration::minutes(15),
        Duration::hours(2),
        Duration::seconds(90),
    );
    tasks
        .create(
            Caller::Agent(&worker),
            NewTask {
                project_id: worker.project.as_ref().unwrap().id,
                title: "real work".into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    // A live session: heartbeats until the end.
    let live = session(&store, &clock).await;
    // A sleeping one: dead long enough to hide, then back.
    let sleeper = session(&store, &clock).await;

    // Five hours dead: nothing is hidden yet.
    let at = T0 + Duration::hours(5);
    store.touch_heartbeat(live.session.id, at).await.unwrap();
    assert_eq!(prune(&store, at).await, SessionPrune::default());
    assert_eq!(listed(&store).await.len(), 4);

    // Seven hours: the empty dead ones are hidden from every list.
    let at = T0 + Duration::hours(7);
    store.touch_heartbeat(live.session.id, at).await.unwrap();
    assert_eq!(
        prune(&store, at).await,
        SessionPrune {
            hidden: 2,
            purged: 0
        }
    );
    let mut want = vec![worker.session.id, live.session.id];
    want.sort();
    let mut got = listed(&store).await;
    got.sort();
    assert_eq!(got, want);
    // Hidden, not gone: the session still resolves.
    assert!(
        store
            .get_session(oneshot.session.id)
            .await
            .unwrap()
            .is_some()
    );
    // A second round hides nothing new.
    assert_eq!(prune(&store, at).await, SessionPrune::default());

    // The sleeper heartbeats again: listed again, and its clock restarts.
    store
        .touch_heartbeat(sleeper.session.id, T0 + Duration::hours(8))
        .await
        .unwrap();
    assert!(listed(&store).await.contains(&sleeper.session.id));

    // Twenty-five hours: the hidden one-shot session is deleted with its bookkeeping; the
    // sleeper (heard from 17 h ago) is hidden again but kept.
    let at = T0 + Duration::hours(25);
    store.touch_heartbeat(live.session.id, at).await.unwrap();
    assert_eq!(
        prune(&store, at).await,
        SessionPrune {
            hidden: 1,
            purged: 1
        }
    );
    assert!(
        store
            .get_session(oneshot.session.id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .session_tools(&[oneshot.session.id])
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .get_session(sleeper.session.id)
            .await
            .unwrap()
            .is_some()
    );
    // The task's creator is never hidden or deleted.
    let at = T0 + Duration::days(3);
    store.touch_heartbeat(live.session.id, at).await.unwrap();
    prune(&store, at).await;
    assert!(
        store
            .get_session(worker.session.id)
            .await
            .unwrap()
            .is_some()
    );
    assert!(listed(&store).await.contains(&worker.session.id));
    assert!(
        store
            .get_session(sleeper.session.id)
            .await
            .unwrap()
            .is_none()
    );

    // A deleted session that comes back registers again under the same id.
    let back = session_as(&store, &TestClock::new(at), token, oneshot.session.id).await;
    assert_eq!(back.session.id, oneshot.session.id);
    assert!(listed(&store).await.contains(&oneshot.session.id));
});
