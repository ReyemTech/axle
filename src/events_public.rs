//! The public event schema `axle.event/1` (`docs/http-api.md`): what an approved `event-sink`
//! receives. `Event` is not a stable API and some variants carry text, so sinks get a small
//! versioned mapping of six types: ids and states only, never a title, body, path, prompt,
//! address, agent or session. A new field or type is not a new version; removing or
//! renaming one is `axle.event/2`.

use serde_json::{Value, json};
use time::OffsetDateTime;

use crate::domain::{Address, ProjectId, short_id};
use crate::events::Event;
use crate::settings::SettingScope;

/// The schema name every payload carries.
pub const SCHEMA: &str = "axle.event/1";

/// Every public event type, in the order the docs list them.
pub const TYPES: &[&str] = &[
    "task.changed",
    "request.created",
    "request.decided",
    "message.created",
    "delivery.health_changed",
    "settings.changed",
];

/// The public type and `data` of `event`, when it is public and about `project`. Every
/// variant is classified here, with no wildcard arm, so a new one fails the build until
/// someone decides whether it may leave the server.
pub fn map(event: &Event, project: ProjectId) -> Option<(&'static str, Value)> {
    match event {
        Event::TaskChanged {
            id,
            project_id,
            status,
            kind,
            audience: _,
        } => (*project_id == project).then(|| {
            (
                "task.changed",
                json!({ "task": short_id(*id), "status": state(status), "kind": state(kind) }),
            )
        }),
        Event::RequestCreated {
            request,
            project_id,
            state: s,
        } => (*project_id == project).then(|| {
            (
                "request.created",
                json!({ "task": short_id(*request), "state": state(s) }),
            )
        }),
        Event::RequestDecided {
            request,
            project_id,
            approved,
        } => (*project_id == project).then(|| {
            (
                "request.decided",
                json!({ "task": short_id(*request), "approved": approved }),
            )
        }),
        Event::MessageCreated { id, to, project_id } => {
            (*project_id == Some(project)).then(|| {
                let to_kind = match to {
                    Address::Project(_) => "project",
                    Address::Human => "human",
                    // A session and a task thread both reach agents.
                    Address::Agent(_) | Address::Session(_) | Address::Task(_) => "agent",
                };
                (
                    "message.created",
                    json!({ "message": id.to_string(), "to_kind": to_kind }),
                )
            })
        }
        // `scope` is `token` or a project id; only a project's own health is sent.
        Event::DeliveryHealthChanged { scope, state: s } => (scope.parse::<ProjectId>().ok()
            == Some(project))
        .then(|| ("delivery.health_changed", json!({ "state": s }))),
        Event::SettingsChanged { scope, key } => {
            matches!(SettingScope::from_db(scope), Ok(SettingScope::Project(p)) if p == project)
                .then(|| ("settings.changed", json!({ "key": key })))
        }
        Event::HumanArchived { .. }
        | Event::EnrollmentChanged { .. }
        | Event::WakeRequested { .. }
        | Event::AutonomyWakeRequested { .. }
        | Event::WakeCancelled { .. }
        | Event::WakeResult { .. }
        | Event::ProjectMerged { .. }
        | Event::HandoffChanged { .. }
        | Event::ResetRequested { .. }
        | Event::EngineActivity { .. }
        | Event::EngineCandidates { .. }
        | Event::EngineNudge { .. }
        | Event::WakeSettled { .. }
        | Event::ProjectsChanged { .. }
        | Event::AutonomyStatusChanged { .. }
        | Event::QueueRanked { .. }
        | Event::FleetHint { .. }
        | Event::Lagged { .. } => None,
    }
}

/// A state enum as its serde name (`review`, `queued`, …).
fn state<T: serde::Serialize>(v: &T) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

/// The event's public id: `evt_` and 32 hex digits of SHA-256(`scope:seq`). Stable across
/// retries (it is also `X-Axle-Delivery`), and it does not expose the server-wide outbox
/// counter.
pub fn event_id(scope: &str, seq: i64) -> String {
    let hex = crate::service::registry::sha256_hex(format!("{scope}:{seq}").as_bytes());
    format!("evt_{}", &hex[..32])
}

/// The full `axle.event/1` payload of one outbox row, or `None` when it is internal, about
/// another project, or unreadable.
pub fn public_event(
    kind: &str,
    payload: Value,
    project: ProjectId,
    project_key: &str,
    id: &str,
    occurred_at: OffsetDateTime,
) -> Option<Value> {
    let event = Event::from_outbox(kind, payload).ok()?;
    public_json(&event, project, project_key, id, occurred_at)
}

/// The project an event is about, for a reader of every project's events (the operator
/// stream): the one [`map`] is then asked about.
pub fn project_of(event: &Event) -> Option<ProjectId> {
    match event {
        Event::DeliveryHealthChanged { scope, .. } => scope.parse().ok(),
        _ => event.project_id(),
    }
}

/// [`public_event`] for an event already read back.
pub fn public_json(
    event: &Event,
    project: ProjectId,
    project_key: &str,
    id: &str,
    occurred_at: OffsetDateTime,
) -> Option<Value> {
    let (ty, data) = map(event, project)?;
    let at = occurred_at
        .replace_nanosecond(0)
        .ok()?
        .format(&time::format_description::well_known::Rfc3339)
        .ok()?;
    Some(json!({
        "schema": SCHEMA,
        "id": id,
        "type": ty,
        "occurred_at": at,
        "project": project_key,
        "data": data,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{
        AgentId, EnrollmentId, EnrollmentStatus, HandoffId, HandoffState, MessageId, PaneDriver,
        RequestState, SessionId, TaskEventKind, TaskId, TaskStatus, WakeOutcome, WakeTrigger,
    };

    const SENTINEL: &str = "SENTINEL-do-not-leak";

    fn every_variant(project: ProjectId, task: TaskId) -> Vec<Event> {
        let session = SessionId::new();
        vec![
            Event::MessageCreated {
                id: MessageId::new(),
                to: Address::Agent(AgentId::new()),
                project_id: Some(project),
            },
            Event::TaskChanged {
                id: task,
                project_id: project,
                status: TaskStatus::Review,
                kind: TaskEventKind::Review,
                audience: Some(crate::events::TaskAudience {
                    owner_agent_id: Some(AgentId::new()),
                    creator_agent_id: None,
                    extra_projects: vec![ProjectId::new()],
                }),
            },
            Event::HumanArchived {
                archived: vec![MessageId::new()],
            },
            Event::EnrollmentChanged {
                id: EnrollmentId::new(),
                status: EnrollmentStatus::Approved,
            },
            Event::WakeRequested {
                session,
                task: Some(task),
                trigger: WakeTrigger::HumanPost,
                text: SENTINEL.into(),
                steer_ok: true,
                id: Some("wake-1".into()),
                model: None,
            },
            Event::AutonomyWakeRequested {
                session,
                task: Some(task),
                trigger: WakeTrigger::AutonomyPickup,
                text: SENTINEL.into(),
                steer_ok: false,
                id: None,
                model: None,
            },
            Event::WakeCancelled {
                session,
                id: "wake-3".into(),
            },
            Event::WakeResult {
                session,
                task: Some(task),
                outcome: WakeOutcome::Delivered,
            },
            Event::RequestCreated {
                request: task,
                project_id: project,
                state: RequestState::Queued,
            },
            Event::RequestDecided {
                request: task,
                project_id: project,
                approved: true,
            },
            Event::ProjectMerged {
                from: ProjectId::new(),
                into: project,
            },
            Event::DeliveryHealthChanged {
                scope: project.to_string(),
                state: "ok".into(),
            },
            Event::HandoffChanged {
                session,
                handoff: HandoffId::new(),
                project_id: project,
                state: HandoffState::Requested,
            },
            Event::ResetRequested {
                session,
                handoff: HandoffId::new(),
                driver: PaneDriver::Tmux,
                expect: Some(SENTINEL.into()),
                id: "reset-1".into(),
            },
            Event::EngineActivity {
                enqueued: 1,
                finished: 0,
                failed: 0,
            },
            Event::settings_changed(SettingScope::Project(project), "work.autonomy"),
            Event::EngineNudge {
                repo: SENTINEL.into(),
            },
            Event::WakeSettled {
                session,
                ended_at: time::macros::datetime!(2026-12-10 12:00 UTC),
            },
            Event::ProjectsChanged { changed: 3 },
            Event::AutonomyStatusChanged {
                snapshot_at: time::macros::datetime!(2026-12-10 12:00 UTC),
            },
            Event::QueueRanked { ranked: task },
            Event::FleetHint {
                fleet_hint: SENTINEL.into(),
                node: None,
                run: None,
                task: None,
                drain: None,
            },
            Event::Lagged { dropped: 1 },
        ]
    }

    #[test]
    fn every_variant_is_mapped_or_internal() {
        let (project, task) = (ProjectId::new(), TaskId::new());
        let mapped: Vec<&str> = every_variant(project, task)
            .iter()
            .filter_map(|e| map(e, project).map(|(t, _)| t))
            .collect();
        let mut want = TYPES.to_vec();
        let mut got = mapped.clone();
        want.sort_unstable();
        got.sort_unstable();
        assert_eq!(got, want, "exactly the six public types, once each");
    }

    #[test]
    fn each_type_has_exactly_its_fields() {
        let (project, task) = (ProjectId::new(), TaskId::new());
        let short = short_id(task);
        let by_type: std::collections::HashMap<&str, Value> = every_variant(project, task)
            .iter()
            .filter_map(|e| map(e, project))
            .collect();
        assert_eq!(
            by_type["task.changed"],
            json!({"task": short, "status": "review", "kind": "review"})
        );
        assert_eq!(
            by_type["request.created"],
            json!({"task": short, "state": "queued"})
        );
        assert_eq!(
            by_type["request.decided"],
            json!({"task": short, "approved": true})
        );
        let msg = by_type["message.created"].as_object().unwrap();
        assert_eq!(
            msg.keys().map(String::as_str).collect::<Vec<_>>(),
            ["message", "to_kind"]
        );
        assert_eq!(msg["to_kind"], "agent");
        assert_eq!(by_type["delivery.health_changed"], json!({"state": "ok"}));
        assert_eq!(by_type["settings.changed"], json!({"key": "work.autonomy"}));
    }

    #[test]
    fn no_text_leaves() {
        let (project, task) = (ProjectId::new(), TaskId::new());
        for e in every_variant(project, task) {
            let kind = e.name();
            if kind == "Lagged" {
                continue; // never stored in the outbox
            }
            let payload = serde_json::to_value(&e).unwrap();
            if let Some(out) =
                public_event(kind, payload, project, "github.com/acme/web", "evt_x", T0)
            {
                let text = out.to_string();
                assert!(!text.contains(SENTINEL), "{kind}: {text}");
                // No audience, agent or session id either.
                assert!(!text.contains("owner_agent_id"), "{text}");
                assert!(!text.contains(&project.to_string()), "{text}");
            }
        }
    }

    const T0: OffsetDateTime = time::macros::datetime!(2026-12-22 08:00:00.123 UTC);

    #[test]
    fn the_envelope_is_the_documented_one() {
        let (project, task) = (ProjectId::new(), TaskId::new());
        let e = Event::RequestDecided {
            request: task,
            project_id: project,
            approved: false,
        };
        let out = public_event(
            e.name(),
            serde_json::to_value(&e).unwrap(),
            project,
            "github.com/acme/web",
            "evt_1",
            T0,
        )
        .unwrap();
        assert_eq!(
            out,
            json!({"schema": "axle.event/1", "id": "evt_1", "type": "request.decided",
                   "occurred_at": "2026-12-22T08:00:00Z", "project": "github.com/acme/web",
                   "data": {"task": short_id(task), "approved": false}})
        );
    }

    #[test]
    fn other_project_is_not_mapped() {
        let (project, task) = (ProjectId::new(), TaskId::new());
        let other = ProjectId::new();
        assert!(
            every_variant(project, task)
                .iter()
                .all(|e| map(e, other).is_none())
        );
    }

    #[test]
    fn user_scope_setting_and_token_health_are_not_mapped() {
        let project = ProjectId::new();
        let user = Event::settings_changed(SettingScope::User, "work.autonomy");
        let token = Event::DeliveryHealthChanged {
            scope: "token".into(),
            state: "failing".into(),
        };
        let no_project = Event::MessageCreated {
            id: MessageId::new(),
            to: Address::Human,
            project_id: None,
        };
        for e in [user, token, no_project] {
            assert!(map(&e, project).is_none(), "{e:?}");
        }
    }

    #[test]
    fn event_id_is_stable_and_differs_by_scope() {
        let a = event_id("scope-a", 7);
        assert_eq!(a, event_id("scope-a", 7));
        assert_ne!(a, event_id("scope-b", 7));
        assert_ne!(a, event_id("scope-a", 8));
        assert!(a.starts_with("evt_") && a.len() == 36, "{a}");
    }
}
