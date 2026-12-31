//! Store contract for the sealed Fleet credential vault.

use crate::common;
use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::domain::{
    EnrollmentId, EnrollmentKind, EnrollmentPurpose, FleetNodeId, FleetRunId, Priority, SessionId,
    TokenId,
};
use axle::service::identity::{IdentityInput, IdentityService};
use axle::service::tasks::{Caller, NewTask, TaskService};
use axle::store::{
    ClaimOffer, FleetCredentialBinding, FleetCredentialFetch, FleetCredentialWrite, FleetNode,
    HarnessOffer, HeartbeatReport, NewEnrollment, NewRun, NewToken, RunPurpose, Store,
};
use serde_json::json;
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-24 12:00 UTC);
const PROJECT: &str = "github.com/acme/fleet-credentials";

struct Env {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    tasks: TaskService,
}

impl Env {
    fn new(store: Arc<dyn Store>) -> Self {
        let clock = Arc::new(TestClock::new(T0));
        let tasks = TaskService::new(
            store.clone(),
            clock.clone(),
            Duration::minutes(15),
            Duration::hours(2),
            Duration::seconds(90),
        );
        Self {
            store,
            clock,
            tasks,
        }
    }

    async fn setup_run(&self) -> (FleetNode, axle::store::FleetRun) {
        let (node, run) = self.setup_queued("ok").await;
        let claimed = self
            .store
            .fleet_claim(
                node.id,
                &ClaimOffer {
                    harnesses: vec!["claude-code".into()],
                    token_id: TokenId::new(),
                    token_hash: format!("run-token-{}", uuid::Uuid::now_v7()),
                    now: self.clock.now(),
                    max_running: None,
                    held_autonomy: Vec::new(),
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(claimed.id, run.id);
        (node, claimed)
    }

    /// A queued run and an enrolled node offering Claude Code with `login`.
    async fn setup_queued(&self, login: &str) -> (FleetNode, axle::store::FleetRun) {
        let token = common::token(&*self.store).await;
        let resolved = IdentityService::resolve(
            &*self.store,
            &*self.clock,
            IdentityInput {
                project_key: Some(PROJECT.into()),
                folder: None,
                host: "owner".into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token,
            },
        )
        .await
        .unwrap();
        let task = self
            .tasks
            .create(
                Caller::Agent(&resolved),
                NewTask {
                    project_id: resolved.agent.project_id.unwrap(),
                    title: "run with vault credential".into(),
                    priority: Some(Priority::Normal),
                    requires_plan: Some(false),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        let run = self
            .store
            .fleet_queue_run(&NewRun {
                id: FleetRunId::new(),
                task: task.id,
                harness: "claude-code".into(),
                purpose: RunPurpose::Work,
                requested_by: "human".into(),
                reason: "test".into(),
                max_runtime_minutes: 10,
                max_retries: 0,
                require_node: None,
                require_labels: Vec::new(),
                now: self.clock.now(),
                max_live: None,
                unreserved_only: false,
            })
            .await
            .unwrap()
            .unwrap();

        let secret = format!("enroll-{}", uuid::Uuid::now_v7());
        self.store
            .insert_enrollment(&NewEnrollment {
                id: EnrollmentId::new(),
                kind: EnrollmentKind::Code,
                purpose: EnrollmentPurpose::Node,
                secret_hash: &secret,
                user_code_hash: None,
                label: "test node",
                host: "",
                requester_ip: None,
                now: self.clock.now(),
                expires_at: self.clock.now() + Duration::minutes(15),
            })
            .await
            .unwrap();
        let node_token = TokenId::new();
        let node_token_hash = format!("node-token-{}", uuid::Uuid::now_v7());
        self.store
            .consume_code(
                &secret,
                // A distinct host per call: enrolling the same host again removes its old node.
                &format!("node-{}", uuid::Uuid::now_v7()),
                self.clock.now(),
                &NewToken {
                    id: node_token,
                    hash: &node_token_hash,
                    purpose: EnrollmentPurpose::Node,
                },
            )
            .await
            .unwrap()
            .unwrap();
        let node = self
            .store
            .fleet_node_by_token(node_token)
            .await
            .unwrap()
            .unwrap();
        self.store
            .fleet_heartbeat(
                node.id,
                &HeartbeatReport {
                    harnesses: vec![HarnessOffer {
                        name: "claude-code".into(),
                        version: "1".into(),
                        login: login.into(),
                        account_ref: None,
                    }],
                    capacity: 1,
                    labels: vec![],
                    active: vec![],
                    version: "1".into(),
                    os: "linux".into(),
                    arch: "x86_64".into(),
                    permission_profile: "test".into(),
                    drain: None,
                    now: self.clock.now(),
                },
            )
            .await
            .unwrap()
            .unwrap();
        (node, run)
    }

    async fn write(&self, id: &str, version: i64, sealed: &[u8]) -> bool {
        self.store
            .fleet_put_credential(
                &FleetCredentialWrite {
                    id: id.into(),
                    provider: "anthropic".into(),
                    config_version: version,
                    status: "active".into(),
                    config: json!({}),
                    sealed: sealed.into(),
                    key_id: "test-key".into(),
                    created_at: self.clock.now(),
                    expires_at: None,
                },
                "owner",
                self.clock.now(),
            )
            .await
            .unwrap()
    }
}

store_matrix!(
    credential_versions_bindings_and_one_live_run_fetch,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        assert!(env.write("anthropic-primary", 1, b"sealed-v1").await);
        assert!(!env.write("anthropic-primary", 3, b"skips-version").await);
        assert_eq!(
            env.store.fleet_credentials().await.unwrap()[0].config_version,
            1
        );
        assert!(env.write("anthropic-primary", 2, b"sealed-v2").await);
        let metadata = env.store.fleet_credentials().await.unwrap();
        assert_eq!(metadata.len(), 1);
        assert_eq!(metadata[0].config_version, 2);
        assert_eq!(metadata[0].config, json!({}));
        assert!(!format!("{metadata:?}").contains("sealed-v2"));

        assert!(
            env.write("anthropic-secondary", 1, b"sealed-secondary-v1")
                .await
        );
        let binding = FleetCredentialBinding {
            credential_id: "anthropic-primary".into(),
            harness: "claude-code".into(),
            node_id: None,
        };
        let overlapping_binding = FleetCredentialBinding {
            credential_id: "anthropic-secondary".into(),
            harness: "claude-code".into(),
            node_id: None,
        };
        assert!(
            env.store
                .fleet_bind_credential(&binding, "owner", env.clock.now())
                .await
                .unwrap()
        );
        assert!(
            env.store
                .fleet_bind_credential(&overlapping_binding, "owner", env.clock.now())
                .await
                .unwrap()
        );
        assert_eq!(
            env.store
                .fleet_credential_bindings("anthropic-primary")
                .await
                .unwrap(),
            vec![binding.clone()]
        );
        assert!(
            env.store
                .fleet_bind_credential(&binding, "owner", env.clock.now())
                .await
                .unwrap()
        );
        assert!(
            env.store
                .fleet_unbind_credential(&binding, "owner", env.clock.now())
                .await
                .unwrap()
        );
        assert!(
            !env.store
                .fleet_unbind_credential(&binding, "owner", env.clock.now())
                .await
                .unwrap()
        );

        let (node, run) = env.setup_run().await;
        env.store
            .fleet_bind_credential(&binding, "owner", env.clock.now())
            .await
            .unwrap();
        let fetch = |epoch, now| FleetCredentialFetch {
            run: run.id,
            node: node.id,
            epoch,
            now,
        };
        assert!(
            env.store
                .fleet_fetch_run_credential(fetch(run.lease_epoch + 1, env.clock.now()))
                .await
                .unwrap()
                .is_none()
        );
        let opened = env
            .store
            .fleet_fetch_run_credential(fetch(run.lease_epoch, env.clock.now()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(opened.credential_id, "anthropic-primary");
        assert_eq!(opened.config_version, 2);
        assert_eq!(opened.sealed, b"sealed-v2");
        let (second_node, second_run) = env.setup_run().await;
        let selected_again = env
            .store
            .fleet_fetch_run_credential(FleetCredentialFetch {
                run: second_run.id,
                node: second_node.id,
                epoch: second_run.lease_epoch,
                now: env.clock.now(),
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(selected_again.credential_id, opened.credential_id);
        assert_eq!(selected_again.sealed, opened.sealed);
        assert!(env.write("anthropic-primary", 3, b"sealed-v3").await);
        let retry = env
            .store
            .fleet_fetch_run_credential(fetch(run.lease_epoch, env.clock.now()))
            .await
            .unwrap();
        assert_eq!(
            retry,
            Some(opened.clone()),
            "the same run, node and epoch retry returns the original credential snapshot"
        );
        assert!(
            env.store
                .fleet_fetch_run_credential(fetch(run.lease_epoch + 1, env.clock.now()))
                .await
                .unwrap()
                .is_none(),
            "a different epoch cannot retry a consumed fetch"
        );
        let wrong_node = FleetCredentialFetch {
            run: run.id,
            node: FleetNodeId::new(),
            epoch: run.lease_epoch,
            now: env.clock.now(),
        };
        assert!(
            env.store
                .fleet_fetch_run_credential(wrong_node)
                .await
                .unwrap()
                .is_none()
        );

        let audit = env.store.fleet_credential_audit().await.unwrap();
        assert_eq!(audit.len(), 9);
        assert!(audit.iter().all(|record| record.actor == "owner"));
        assert!(audit.iter().all(|record| record.at == env.clock.now()));
        let primary_create = audit
            .iter()
            .find(|record| record.action == "create" && record.credential_id == "anthropic-primary")
            .unwrap();
        assert_eq!(primary_create.provider, "anthropic");
        assert_eq!(primary_create.config_version, 1);
        assert_eq!(primary_create.harness, None);
        assert_eq!(primary_create.node_id, None);
        let mut primary_rotation_versions = audit
            .iter()
            .filter(|record| {
                record.action == "rotate" && record.credential_id == "anthropic-primary"
            })
            .map(|record| record.config_version)
            .collect::<Vec<_>>();
        primary_rotation_versions.sort_unstable();
        assert_eq!(primary_rotation_versions, [2, 3]);
        assert!(audit.iter().any(|record| {
            record.action == "create"
                && record.credential_id == "anthropic-secondary"
                && record.provider == "anthropic"
                && record.config_version == 1
        }));
        let primary_binding = audit
            .iter()
            .find(|record| record.action == "bind" && record.credential_id == "anthropic-primary")
            .unwrap();
        assert_eq!(primary_binding.harness.as_deref(), Some("claude-code"));
        assert_eq!(primary_binding.node_id, None);
        let primary_unbind = audit
            .iter()
            .find(|record| record.action == "unbind" && record.credential_id == "anthropic-primary")
            .unwrap();
        assert_eq!(primary_unbind.harness.as_deref(), Some("claude-code"));
        assert_eq!(primary_unbind.node_id, None);
        assert_eq!(
            audit
                .iter()
                .filter(|record| record.action == "bind")
                .count(),
            4
        );
        assert_eq!(
            audit
                .iter()
                .filter(|record| record.action == "unbind")
                .count(),
            1
        );
        assert!(!format!("{audit:?}").contains("sealed-v"));
    }
);

store_matrix!(
    a_signed_out_harness_claims_only_with_a_bound_vault_credential,
    |store: Arc<dyn Store>| async move {
        use axle::shared::fleet::{ClaimRequest, MIN_VERSIONS};
        let key = axle::delivery::seal::SecretKey::from_base64(
            "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=",
        )
        .unwrap();
        let env = Env::new(store.clone());
        let (node, run) = env.setup_queued("needs_login").await;
        let tasks = Arc::new(TaskService::new(
            store.clone(),
            env.clock.clone(),
            Duration::minutes(15),
            Duration::hours(2),
            Duration::seconds(90),
        ));
        let svc = axle::service::fleet::FleetService::new(
            store.clone(),
            env.clock.clone(),
            axle::events::EventBus::new(store.clone(), env.clock.clone()),
            tasks.clone(),
            None,
            Some(key.clone()),
        );
        let req = ClaimRequest {
            free: 1,
            harnesses: vec![HarnessOffer {
                name: "claude-code".into(),
                version: MIN_VERSIONS[0].1.into(),
                login: "needs_login".into(),
                account_ref: None,
            }],
        };
        assert!(svc.claim(&node, &req).await.unwrap().is_none());

        // A key bound to another node does not count for this one.
        assert!(env.write("anthropic-vault", 1, b"sealed").await);
        let (other, _) = env.setup_queued("ok").await;
        let elsewhere = FleetCredentialBinding {
            credential_id: "anthropic-vault".into(),
            harness: "claude-code".into(),
            node_id: Some(other.id),
        };
        assert!(
            store
                .fleet_bind_credential(&elsewhere, "owner", env.clock.now())
                .await
                .unwrap()
        );
        assert!(svc.claim(&node, &req).await.unwrap().is_none());

        let here = FleetCredentialBinding {
            node_id: Some(node.id),
            ..elsewhere
        };
        assert!(
            store
                .fleet_bind_credential(&here, "owner", env.clock.now())
                .await
                .unwrap()
        );
        // Without `AXL_SECRET_KEY` the server could not open the key: no claim.
        let keyless = axle::service::fleet::FleetService::new(
            store.clone(),
            env.clock.clone(),
            axle::events::EventBus::new(store.clone(), env.clock.clone()),
            tasks,
            None,
            None,
        );
        assert!(keyless.claim(&node, &req).await.unwrap().is_none());
        let claimed = svc
            .claim(&node, &req)
            .await
            .unwrap()
            .expect("vault-backed claim");
        assert_eq!(claimed.run, run.id.as_uuid());
    }
);
