//! Release and deploy settings (`service::delivery::release_settings`): the sync never
//! writes values a later settings save replaced, and a save writes every changed field or
//! none.

use crate::common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::domain::{DeliveryStage, DeploySource, Project, ReleaseSource, SessionId, TaskStatus};
use axle::service::delivery::DeliveryService;
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, Completion, NewTask, TaskService};
use axle::settings::SettingScope;
use axle::store::Store;
use serde_json::json;
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2027-01-02 9:00 UTC);

async fn owner(store: &Arc<dyn Store>, clock: &TestClock) -> (Resolved, Project) {
    let owner = IdentityService::resolve(
        &**store,
        clock,
        IdentityInput {
            project_key: Some("github.com/acme/web".into()),
            host: "mac".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token: common::token(&**store).await,
            folder: None,
        },
    )
    .await
    .unwrap();
    let project = owner.project.clone().unwrap();
    (owner, project)
}

store_matrix!(
    a_sync_never_writes_stages_a_later_save_replaced,
    |store: Arc<dyn Store>| async move {
        use common::pausing_store::PausingStore;
        let ps = PausingStore::new(store);
        let store: Arc<dyn Store> = ps.clone();
        let clock = Arc::new(TestClock::new(T0));
        let tasks = TaskService::new(
            store.clone(),
            clock.clone(),
            Duration::minutes(15),
            Duration::hours(2),
            Duration::seconds(90),
        );
        let delivery = Arc::new(DeliveryService::new(store.clone(), clock.clone()));
        let (owner, project) = owner(&store, &clock).await;
        let all = [
            DeliveryStage::InPr,
            DeliveryStage::Merged,
            DeliveryStage::Released,
        ];
        delivery.set_stages(&project, all.to_vec()).await.unwrap();
        // A task delivering at In PR: stages of In PR alone would finish it.
        let t = tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: project.id,
                    title: "Ship it".into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        tasks.claim(&owner, t.id).await.unwrap();
        delivery
            .link_pr(
                Caller::Agent(&owner),
                t.id,
                "https://github.com/acme/web/pull/7",
            )
            .await
            .unwrap();
        tasks
            .complete(
                &owner,
                t.id,
                Completion {
                    summary: "shipped".into(),
                    ..Completion::default()
                },
            )
            .await
            .unwrap();
        let status = || async { store.get_task(t.id).await.unwrap().unwrap().status };
        assert_eq!(status().await, TaskStatus::Delivering);

        let scope = SettingScope::Project(project.id);
        axle::service::settings::set(
            &*store,
            clock.now(),
            scope,
            "delivery.stages",
            &json!(["in_pr"]),
        )
        .await
        .unwrap();
        // The sync saw In PR alone; the owner turns the stages back on before it writes.
        let mut paused = ps.pause_at("sync_project_delivery");
        let sync = tokio::spawn({
            let delivery = delivery.clone();
            async move { delivery.sync_release_settings().await }
        });
        paused.reached().await;
        axle::service::settings::set(
            &*store,
            clock.now(),
            scope,
            "delivery.stages",
            &json!(["in_pr", "merged", "released"]),
        )
        .await
        .unwrap();
        paused.resume();
        assert_eq!(
            sync.await.unwrap().unwrap(),
            0,
            "the stale write is refused"
        );
        assert_eq!(
            status().await,
            TaskStatus::Delivering,
            "nothing finished it"
        );
        let row = store
            .get_project_delivery(project.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.stages, all);
    }
);

store_matrix!(a_save_with_a_locked_field_writes_nothing, |store: Arc<
    dyn Store,
>| async move {
    let clock = Arc::new(TestClock::new(T0));
    let delivery = DeliveryService::new(store.clone(), clock.clone());
    let (_owner, project) = owner(&store, &clock).await;
    let file = "version = 1\nlock = [\"delivery.required_environment\"]\n";
    axle::service::config_files::apply(
        &*store,
        T0,
        &axle::service::config_files::FetchedFile {
            project: None,
            commit: "c1",
            blob_sha: "c1",
            text: file,
            trusted: true,
            fence: None,
        },
    )
    .await
    .unwrap();
    let refused = delivery
        .set_sources(
            &project,
            ReleaseSource::GithubTags,
            DeploySource::GithubDeployments,
            Some("v*"),
            "staging",
        )
        .await
        .unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("delivery.required_environment"),
        "{refused}"
    );
    assert!(
        store
            .list_settings(SettingScope::Project(project.id))
            .await
            .unwrap()
            .is_empty(),
        "the unlocked fields are not written either"
    );
    assert!(
        store
            .get_project_delivery(project.id)
            .await
            .unwrap()
            .is_none()
    );
});
