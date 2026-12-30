//! Declarative registry rules: the parser, the evaluator, the compiled-in `registry` rule and
//! its `axle.registry` handler, and repo-local rules in `.axle/config.toml`.

use crate::common;

use axle::clock::TestClock;
use axle::delivery::engine::decide::registry_rule::{
    Cmp, Condition, EXTENSION_KEY, RegistryRule, holds, parse_rule,
};
use axle::delivery::engine::decide::{
    Decision, DeliveryContext, Extensions, RuleContext, TaskLink, auto_merge, stack_order,
};
use axle::delivery::engine::model::PrSnapshot;
use axle::delivery::engine::registry::{ActionHandler, ActionTarget, HandlerOutcome, Rule};
use axle::delivery::engine::registry_handler::RegistryHandler;
use axle::delivery::engine::review::Codex;
use axle::delivery::github::client::GithubClient;
use axle::delivery::github::credentials::{SecretToken, StaticToken};
use axle::service::delivery::DeliveryService;
use axle::settings::{ConfigFile, parse_config};
use axle::store::{EngineMark, PrKey};
use common::github_stub::{GithubStub, StubResponse};
use serde_json::{Value, json};
use std::sync::Arc;
use time::macros::datetime;
use uuid::Uuid;

fn snapshot() -> PrSnapshot {
    serde_json::from_value(json!({
        "repo": {"forge":"github", "host":"github.com", "path":"acme/web"},
        "change": {
            "number":4, "state":"open", "draft":false, "title":"fix: endpoint",
            "author":{"login":"octo","bot":false}, "source_branch":"feature",
            "target_branch":"main", "default_branch":"main", "head_sha":"head1",
            "base_sha":"base", "mergeable":true, "merge_state":"clean",
            "commits":[], "commits_complete":true,
            "files":[
                {"path":"src/a.rs","additions":10,"deletions":2,"change":"modified"},
                {"path":"migrations/1.sql","additions":5,"deletions":0,"change":"added"}
            ],
            "files_complete":true,
            "patch_hash":null, "merge_commit_sha":null, "merged_at":null,
            "merge_method":null
        },
        "checks":{"rollup":"failing","complete":true,"items":[]},
        "reviews":{"items":[],"complete":true},
        "threads":{"items":[],"complete":true},
        "conversation":{"comments":[],"complete":true},
        "taken_at":"2026-12-15T10:00:00Z", "observed_with":"test",
        "extra": {"scan": {"denied": 2}, "lint": {"warnings": 0}}
    }))
    .unwrap()
}

fn cond(path: &str, cmp: Value) -> Condition {
    let fields = json!({
        "when": { path: cmp },
        "action": {"kind": "task.note", "body": "x"}
    });
    parse_rule(fields.as_object().unwrap()).unwrap().0.remove(0)
}

#[test]
fn each_comparison_holds_as_written() {
    let s = snapshot();
    let cases = [
        ("change.files", json!({"eq": 2}), true),
        ("change.files", json!({"ne": 2}), false),
        ("change.files", json!({"gt": 1}), true),
        ("change.additions", json!({"lt": 15}), false),
        ("change.deletions", json!({"lt": 3}), true),
        ("ci.state", json!({"in": ["failing", "pending"]}), true),
        ("ci.state", json!({"eq": "passing"}), false),
        ("change.title", json!({"matches": "fix:*"}), true),
        ("change.author", json!({"eq": "octo"}), true),
        ("change.draft", json!({"eq": false}), true),
        // A list holds when any element does; gt and lt compare its length.
        ("change.paths", json!({"matches": "migrations/**"}), true),
        ("change.paths", json!({"eq": "src/a.rs"}), true),
        ("change.paths", json!({"ne": "src/a.rs"}), false),
        ("change.paths", json!({"gt": 2}), false),
        ("extra.scan.denied", json!({"gt": 0}), true),
        ("extra.lint.warnings", json!({"eq": 0}), true),
    ];
    for (path, cmp, want) in cases {
        assert_eq!(holds(&s, &cond(path, cmp.clone())), want, "{path} {cmp}");
    }
    assert!(matches!(
        cond("change.files", json!({"gt": 1})).cmp,
        Cmp::Gt(n) if n == 1.0
    ));
}

#[test]
fn a_missing_fact_is_false_not_an_error() {
    let s = snapshot();
    for cmp in [
        json!({"eq": 1}),
        json!({"ne": 1}),
        json!({"gt": 0}),
        json!({"lt": 5}),
    ] {
        assert!(!holds(&s, &cond("extra.lint.errors", cmp.clone())), "{cmp}");
        assert!(!holds(&s, &cond("extra.gone.field", cmp)));
    }
    // A cut-short file list is not read at all.
    let mut cut = snapshot();
    cut.change.files_complete = false;
    assert!(!holds(&cut, &cond("change.files", json!({"gt": 0}))));
    assert!(!holds(&cut, &cond("change.paths", json!({"ne": "x"}))));
}

#[test]
fn the_parser_refuses_merge_approve_complete_and_unknown_fields() {
    let parse = |v: Value| parse_rule(v.as_object().unwrap());
    for kind in ["merge", "approve", "complete", "pr.merge", "task.complete"] {
        let err = parse(json!({
            "when": {"change.files": {"gt": 1}},
            "action": {"kind": kind}
        }))
        .unwrap_err();
        assert!(err.contains("can never"), "{kind}: {err}");
    }
    let err = parse(json!({
        "when": {"change.secret": {"eq": 1}},
        "action": {"kind": "pr.comment", "body": "x"}
    }))
    .unwrap_err();
    assert!(err.contains("unknown field"), "{err}");
    assert!(parse(json!({"when": {}, "action": {"kind": "pr.comment", "body": "x"}})).is_err());
    assert!(
        parse(json!({
            "when": {"change.files": {"gt": 1, "lt": 3}},
            "action": {"kind": "pr.comment", "body": "x"}
        }))
        .is_err()
    );
    assert!(
        parse(json!({
            "when": {"change.files": {"gt": 1}},
            "action": {"kind": "pr.label", "label": "a,b"}
        }))
        .is_err()
    );
}

#[test]
fn a_registry_index_with_a_bad_rule_is_refused_when_read() {
    let index = br#"version = 1
[[extension]]
name = "acme.gate"
version = "1"
kind = "rule"
when = { "change.nope" = { gt = 1 } }
action = { kind = "pr.comment", body = "hi" }
"#;
    let err = axle::service::registry::parse_index(index).unwrap_err();
    assert!(err.to_string().contains("unknown field"), "{err}");
    let ok = br#"version = 1
[[extension]]
name = "acme.gate"
version = "1"
kind = "rule"
permissions = ["pr.comment"]
when = { "change.files" = { gt = 1 } }
action = { kind = "pr.comment", body = "hi" }
"#;
    axle::service::registry::parse_index(ok).unwrap();
    // A rule must declare the write its action makes; a read permission is not enough.
    for permissions in [
        "",
        "permissions = [\"pr.read_meta\"]\n",
        "permissions = [\"task.note\"]\n",
    ] {
        let text = String::from_utf8(ok.to_vec())
            .unwrap()
            .replace("permissions = [\"pr.comment\"]\n", permissions);
        let err = axle::service::registry::parse_index(text.as_bytes()).unwrap_err();
        assert!(err.to_string().contains("needs permissions"), "{err}");
    }
}

#[test]
fn repo_local_rules_are_tier_two_and_never_reach_the_network() {
    let ok = r#"version = 1
[[extension]]
name = "local.big-pr-note"
kind = "rule"
permissions = ["pr.comment"]
when = { "change.files" = { gt = 40 } }
action = { kind = "pr.comment", body = "Large PR: consider splitting." }
"#;
    let parsed = parse_config(ConfigFile::Repo, ok).unwrap();
    assert_eq!(parsed.local_rules.len(), 1);
    assert_eq!(parsed.local_rules[0]["name"], "local.big-pr-note");
    assert!(
        parsed.local_rules[0]["checksum"]
            .as_str()
            .unwrap()
            .starts_with("sha256:")
    );

    let net = r#"version = 1
[[extension]]
name = "local.scan"
kind = "rule"
permissions = ["net:api.acme.dev"]
when = { "change.files" = { gt = 1 } }
action = { kind = "task.note", body = "x" }
"#;
    let err = parse_config(ConfigFile::Repo, net).unwrap_err().join("; ");
    assert!(err.contains("cannot declare net:"), "{err}");

    let fact = r#"version = 1
[[extension]]
name = "local.scan"
kind = "fact"
source = "https://api.acme.dev/facts"
"#;
    let err = parse_config(ConfigFile::Repo, fact).unwrap_err().join("; ");
    assert!(err.contains("only kind = \"rule\""), "{err}");

    let unpermitted = ok.replace("permissions = [\"pr.comment\"]\n", "");
    let err = parse_config(ConfigFile::Repo, &unpermitted)
        .unwrap_err()
        .join("; ");
    assert!(err.contains("needs permissions"), "{err}");

    let named = ok.replace("local.big-pr-note", "acme.big-pr-note");
    let err = parse_config(ConfigFile::Repo, &named)
        .unwrap_err()
        .join("; ");
    assert!(err.contains("local.<name>"), "{err}");

    // The workspace file has no repo-local extensions.
    assert!(parse_config(ConfigFile::Workspace, ok).is_err());
}

/// A repo file with one local rule, `enable` and `live` as given.
fn local_file(enable: &str, live: &str) -> String {
    format!(
        r#"version = 1
[extensions]
enable = [{enable}]
live = [{live}]

[[extension]]
name = "local.big-pr-note"
kind = "rule"
permissions = ["pr.comment"]
when = {{ "change.files" = {{ gt = 40 }} }}
action = {{ kind = "pr.comment", body = "Large PR: consider splitting." }}
"#
    )
}

#[test]
fn a_live_local_rule_must_be_enabled_and_declared() {
    let ok = parse_config(
        ConfigFile::Repo,
        &local_file("\"local.big-pr-note\"", "\"local.big-pr-note\""),
    )
    .unwrap();
    // The live rule's checksum is pinned in the reviewed `extensions` value.
    assert_eq!(
        ok.extensions["live_rules"]["local.big-pr-note"],
        ok.local_rules[0]["checksum"]
    );
    // No `live`, no pin: a file from before `live` keeps its reviewed value.
    let shadow = parse_config(ConfigFile::Repo, &local_file("\"local.big-pr-note\"", "")).unwrap();
    assert!(shadow.extensions.get("live_rules").is_none());

    let not_enabled = parse_config(ConfigFile::Repo, &local_file("", "\"local.big-pr-note\""))
        .unwrap_err()
        .join("; ");
    assert!(
        not_enabled.contains("must also be in extensions.enable"),
        "{not_enabled}"
    );

    for name in ["acme.lint", "local.undeclared"] {
        let quoted = format!("\"local.big-pr-note\", \"{name}\"");
        let err = parse_config(ConfigFile::Repo, &local_file(&quoted, &quoted))
            .unwrap_err()
            .join("; ");
        assert!(
            err.contains(&format!("{name} is not a local.* rule")),
            "{err}"
        );
    }
    // The workspace file declares no local rules, so nothing in it can go live.
    let err = parse_config(
        ConfigFile::Workspace,
        "version = 1\n[extensions]\nenable = [\"local.x\"]\nlive = [\"local.x\"]\n",
    )
    .unwrap_err()
    .join("; ");
    assert!(err.contains("local.x is not a local.* rule"), "{err}");
    // `live_rules` is Axle's own record, never the file's.
    let err = parse_config(
        ConfigFile::Repo,
        "version = 1\n[extensions]\nlive_rules = {}\n",
    )
    .unwrap_err()
    .join("; ");
    assert!(err.contains("only enable, disable and live"), "{err}");
}

fn context<'a>(delivery: &'a DeliveryContext, extensions: &'a Extensions) -> RuleContext<'a> {
    RuleContext {
        task: Some(TaskLink {
            task_id: Uuid::nil(),
            status: axle::domain::TaskStatus::Review,
            stage: None,
            completed_at: None,
            live_children: 0,
            specs_pending: None,
            expected_prs: None,
        }),
        review_max_rounds: 0,
        review_timeout: time::Duration::minutes(30),
        first_round_wait: time::Duration::minutes(15),
        review_blocking_severity: axle::domain::Severity::P2,
        can_write: true,
        reviewer: &Codex,
        auto_complete: false,
        retarget_stacked: false,
        register_stacks: false,
        stack: &[],
        parents: &[],
        unlinked_parents: &[],
        unread_bases: &[],
        siblings: &[],
        unlinked_siblings: &[],
        stack_members: &[],
        delivery,
        extensions,
        auto_merge: auto_merge::off(),
        stack_order: stack_order::none(),
    }
}

fn rule(name: &str, live: bool, when: Value, action: Value) -> Value {
    let word = action["kind"].clone();
    json!({"name": name, "version": "1", "checksum": "sha256:x", "live": live,
           "permissions": [word], "when": when, "action": action})
}

#[test]
fn the_registry_rule_acts_on_matches_and_is_satisfied_by_its_mark() {
    let delivery = DeliveryContext::default();
    let s = snapshot();
    let now = datetime!(2026-12-15 10:05 UTC);
    let none = Extensions::new();
    assert!(matches!(
        RegistryRule.decide(&s, &[], &context(&delivery, &none), now),
        Decision::Skip { .. }
    ));
    let mut ext = Extensions::new();
    ext.insert(
        EXTENSION_KEY.into(),
        json!([
            rule(
                "acme.big",
                true,
                json!({"change.files": {"gt": 1}}),
                json!({"kind": "pr.comment", "body": "big"})
            ),
            rule(
                "acme.small",
                false,
                json!({"change.files": {"lt": 1}}),
                json!({"kind": "pr.label", "label": "small"})
            ),
        ]),
    );
    let ctx = context(&delivery, &ext);
    let Decision::Act(action) = RegistryRule.decide(&s, &[], &ctx, now) else {
        panic!("expected an action");
    };
    let entries = action.kind.detail()["entries"].clone();
    assert_eq!(entries.as_array().unwrap().len(), 1, "{entries}");
    assert_eq!(entries[0]["name"], "acme.big");
    assert_eq!(entries[0]["mode"], "live");
    let mark = EngineMark {
        key: PrKey {
            forge: "github".into(),
            host: "github.com".into(),
            repo_path: "acme/web".into(),
            number: 4,
        },
        head_sha: "head1".into(),
        rule: "registry".into(),
        detail: json!({"key": action.idempotency_key}),
        created_at: now,
    };
    assert!(matches!(
        RegistryRule.decide(&s, &[mark], &ctx, now),
        Decision::Satisfied { .. }
    ));
}

struct Fx {
    store: Arc<dyn axle::store::Store>,
    _db: common::TempDb,
    clock: Arc<TestClock>,
    stub: GithubStub,
    handler: RegistryHandler,
    key: PrKey,
}

async fn fx() -> Fx {
    let (store, db) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    let clock = Arc::new(TestClock::new(datetime!(2026-12-15 10:00 UTC)));
    let client = Arc::new(GithubClient::new(
        stub.url.clone(),
        Arc::new(StaticToken(Some(SecretToken::new("merge-token".into())))),
        store.clone(),
        clock.clone(),
    ));
    let delivery = Arc::new(DeliveryService::new(store.clone(), clock.clone()));
    let handler = RegistryHandler::new(store.clone(), clock.clone(), client, delivery);
    Fx {
        store,
        _db: db,
        clock,
        stub,
        handler,
        key: PrKey {
            forge: "github".into(),
            host: "github.com".into(),
            repo_path: "acme/web".into(),
            number: 4,
        },
    }
}

fn action(entries: Value) -> axle::delivery::engine::decide::Action {
    axle::delivery::engine::decide::Action {
        rule: axle::delivery::engine::decide::RuleId("registry"),
        kind: axle::delivery::engine::decide::ActionKind::Custom {
            kind: "axle.registry".into(),
            payload: json!({ "entries": entries }),
        },
        idempotency_key: "registry:test".into(),
        reason: "test".into(),
    }
}

fn entry(name: &str, mode: &str, body: &str) -> Value {
    json!({"name": name, "version": "1", "mode": mode, "permissions": ["pr.comment"],
           "action": {"kind": "pr.comment", "body": body}})
}

#[tokio::test]
async fn an_action_the_approval_does_not_grant_is_not_sent() {
    let f = fx().await;
    let target = ActionTarget {
        key: &f.key,
        head_sha: "head1",
        task_id: None,
    };
    let mut e = entry("acme.a", "live", "hello");
    e["permissions"] = json!(["pr.read_meta"]);
    let out = f.handler.execute(&action(json!([e])), &target).await;
    let HandlerOutcome::Skipped { reason } = out else {
        panic!("expected a skip, got {out:?}");
    };
    assert!(reason.contains("does not grant pr.comment"), "{reason}");
    assert!(f.stub.requests().is_empty(), "{:?}", f.stub.requests());
}

#[tokio::test]
async fn a_label_axle_manages_is_not_added() {
    let f = fx().await;
    f.stub.get(
        "/repos/acme/web/labels/bug",
        vec![StubResponse::ok(json!({
            "name": "bug",
            "description": "Managed by Axle (delivery engine)."
        }))],
    );
    let target = ActionTarget {
        key: &f.key,
        head_sha: "head1",
        task_id: None,
    };
    let e = json!({"name": "acme.l", "version": "1", "mode": "live",
                   "permissions": ["pr.label"],
                   "action": {"kind": "pr.label", "label": "bug"}});
    f.handler.execute(&action(json!([e])), &target).await;
    let requests = f.stub.requests();
    assert!(requests.iter().all(|r| r.method == "GET"), "{requests:?}");
    assert_eq!(requests.len(), 1, "{requests:?}");
}

#[tokio::test]
async fn a_shadow_entry_writes_nothing() {
    let f = fx().await;
    let target = ActionTarget {
        key: &f.key,
        head_sha: "head1",
        task_id: None,
    };
    let out = f
        .handler
        .execute(
            &action(json!([entry("acme.a", "shadow", "hello")])),
            &target,
        )
        .await;
    assert!(matches!(out, HandlerOutcome::Skipped { .. }), "{out:?}");
    assert!(f.stub.requests().is_empty(), "{:?}", f.stub.requests());
}

#[tokio::test]
async fn one_entrys_failure_does_not_repeat_anothers_comment() {
    let f = fx().await;
    let _ = &f.store;
    f.stub.on(
        "POST",
        "/repos/acme/web/issues/4/comments",
        vec![
            StubResponse::json(201, json!({"id": 1})),
            StubResponse::status(422),
            StubResponse::json(201, json!({"id": 2})),
        ],
    );
    let target = ActionTarget {
        key: &f.key,
        head_sha: "head1",
        task_id: None,
    };
    let a = action(json!([
        entry("acme.a", "live", "from a"),
        entry("acme.b", "live", "from b"),
    ]));
    let out = f.handler.execute(&a, &target).await;
    assert!(matches!(out, HandlerOutcome::Failed { .. }), "{out:?}");
    // The retry is due after the backoff; it reads the comments for an earlier copy first.
    f.stub.get(
        "/repos/acme/web/issues/4/comments?per_page=100&page=1",
        vec![StubResponse::ok(json!([]))],
    );
    f.clock.advance(time::Duration::minutes(5));
    let out = f.handler.execute(&a, &target).await;
    assert_eq!(out, HandlerOutcome::Done);
    let posts: Vec<String> = f
        .stub
        .requests()
        .into_iter()
        .filter(|r| r.method == "POST")
        .map(|r| r.body)
        .collect();
    assert_eq!(posts.len(), 3, "{posts:?}");
    assert_eq!(posts.iter().filter(|b| b.contains("from a")).count(), 1);
    assert_eq!(posts.iter().filter(|b| b.contains("from b")).count(), 2);
}
