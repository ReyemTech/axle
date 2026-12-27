//! The session prune (`Store::prune_idle_sessions`): dead, empty sessions (one-shot runs such
//! as `codex review`) are hidden from session lists, then deleted.

use crate::common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::domain::{SessionId, TokenId};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, NewTask, TaskService};
use axle::store::{IDLE_SESSION_HIDE, IDLE_SESSION_PURGE, SessionPrune, SessionSkill, Store};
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

fn served(session: SessionId, name: &str, commit: &str, at: OffsetDateTime) -> SessionSkill {
    SessionSkill {
        session,
        source: "acme/skills".into(),
        name: name.into(),
        commit: commit.repeat(40),
        digest: format!("{commit}0123456789a"),
        served_at: at,
    }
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
    store
        .record_session_skill(&served(oneshot.session.id, "review", "a", T0))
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
            .session_skills(&[oneshot.session.id])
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

store_matrix!(
    a_machines_last_session_keeps_its_host_name_reserved,
    |store: Arc<dyn Store>| async move {
        let clock = Arc::new(TestClock::new(T0));
        let hosts = axle::service::hosts::HostService::new(store.clone(), clock.clone());
        let machine = common::token(&*store).await;
        let other = common::token(&*store).await;
        // The machine's only session: one `codex review`, dead and empty from the start.
        let only = session_as(&store, &clock, machine, SessionId::new()).await;
        assert!(hosts.check("MacMini", Some(other)).await.is_err());

        // Hidden after 6 h, and past the 24 h purge: still there, so the name stays reserved.
        for hours in [7, 25] {
            clock.advance(Duration::hours(hours) - (clock.now() - T0));
            let p = prune(&store, clock.now()).await;
            assert_eq!(p.purged, 0, "after {hours} h");
        }
        assert!(listed(&store).await.is_empty(), "hidden");
        assert!(store.get_session(only.session.id).await.unwrap().is_some());
        assert!(
            hosts.check("MacMini", Some(other)).await.is_err(),
            "still reserved inside 14 days"
        );
        clock.advance(Duration::days(13) - (clock.now() - T0));
        assert_eq!(prune(&store, clock.now()).await.purged, 0);
        assert!(hosts.check("MacMini", Some(other)).await.is_err());

        // Fourteen days after its last heartbeat the reservation ends, and so does the session.
        clock.advance(Duration::days(14) + Duration::hours(1) - (clock.now() - T0));
        assert!(hosts.check("MacMini", Some(other)).await.is_ok());
        assert_eq!(prune(&store, clock.now()).await.purged, 1);
        assert!(store.get_session(only.session.id).await.unwrap().is_none());
    }
);

// A session's served skills: one row per skill and commit, the first serve kept; read
// oldest first, per session.
store_matrix!(served_skills_are_recorded_once_per_commit, |store: Arc<
    dyn Store,
>| async move {
    let clock = TestClock::new(T0);
    let token = common::token(&*store).await;
    let a = session_as(&store, &clock, token, SessionId::new())
        .await
        .session
        .id;
    let b = session_as(&store, &clock, token, SessionId::new())
        .await
        .session
        .id;
    let later = T0 + Duration::minutes(1);
    for x in [
        served(a, "review", "a", T0),
        served(a, "review", "a", later),
        served(a, "lint", "a", later),
        served(a, "review", "b", later + Duration::minutes(1)),
        served(b, "review", "a", T0),
    ] {
        store.record_session_skill(&x).await.unwrap();
    }
    let got = store.session_skills(&[a]).await.unwrap();
    assert_eq!(
        got,
        vec![
            served(a, "review", "a", T0),
            served(a, "lint", "a", later),
            served(a, "review", "b", later + Duration::minutes(1)),
        ]
    );
    assert_eq!(store.session_skills(&[a, b]).await.unwrap().len(), 4);
    assert!(store.session_skills(&[]).await.unwrap().is_empty());
});
