//! Every MCP tool declares all four annotation hints (`readOnlyHint`, `destructiveHint`,
//! `idempotentHint`, `openWorldHint`) as explicit booleans, and the classification is pinned:
//! a new tool without hints, or a tool whose hints change, fails here until this table (and
//! the table in `docs/mcp-tools.md`) is updated with it.

use std::collections::BTreeMap;

use axle::mcp::AxleMcp;
use serde_json::Value;

/// (read_only, destructive, idempotent, open_world)
type Hints = (bool, bool, bool, bool);

/// Each tool's hints.
const EXPECTED: &[(&str, Hints)] = &[
    ("whoami", (true, false, true, false)),
    ("settings_get", (true, false, true, false)),
    ("skill_get", (true, false, true, false)),
    // Replaces the machine's earlier answer about the same plugin; the same answer again
    // changes nothing but its time.
    ("plugin_answer", (false, false, true, false)),
    ("project_list", (true, false, true, false)),
    ("agent_list", (true, false, true, false)),
    ("send_message", (false, false, false, false)),
    // Records read receipts (`read_at`), which the UI's unread counts show; a repeat
    // changes nothing (the receipt is set only while unset).
    ("fetch_inbox", (false, false, true, false)),
    ("ack_messages", (false, false, true, false)),
    ("search_messages", (true, false, true, false)),
    ("task_create", (false, false, false, false)),
    ("task_request", (false, false, false, false)),
    ("task_list", (true, false, true, false)),
    ("task_get", (true, false, true, false)),
    ("delegation_list", (true, false, true, false)),
    ("delegation_get", (true, false, true, false)),
    ("run_context", (true, false, true, false)),
    // Posts a GitHub reply and can resolve a review thread.
    ("pr_thread_reply", (false, true, false, false)),
    ("session_handoff", (false, false, false, false)),
    ("task_claim", (false, false, false, false)),
    ("task_post", (false, false, false, false)),
    // Can cancel a task (`related` kind `duplicate`), remove links and replace the title,
    // body and declared paths: not only additive.
    ("task_update", (false, true, false, false)),
    // A resubmission archives the plan under review (acks it for the human) and replaces it.
    ("task_propose_plan", (false, true, false, false)),
    // Each call moves the lease deadline to now + TTL and appends a `Renewed` event.
    ("task_renew", (false, false, false, false)),
    ("task_release", (false, false, false, false)),
    ("task_complete", (false, false, false, false)),
    ("knowledge_post", (false, false, false, false)),
    ("knowledge_list", (true, false, true, false)),
    ("knowledge_get", (true, false, true, false)),
    // Without `capabilities` it only reads; with them it replaces the whole profile, and the
    // same list again changes nothing.
    ("capability_profile", (false, true, true, false)),
    // Deprecated aliases: the same hints as their new names (`aliases_are_pinned`).
    ("finding_post", (false, false, false, false)),
    ("finding_list", (true, false, true, false)),
];

/// The deprecated names, listed for one release, and the tools they stand for.
const ALIASES: &[(&str, &str)] = &[
    ("finding_post", "knowledge_post"),
    ("finding_list", "knowledge_list"),
];

const READ_ONLY: &[&str] = &[
    "agent_list",
    "delegation_get",
    "delegation_list",
    "finding_list",
    "knowledge_get",
    "knowledge_list",
    "project_list",
    "run_context",
    "search_messages",
    "settings_get",
    "skill_get",
    "task_get",
    "task_list",
    "whoami",
];

/// The tools as `tools/list` serves them (the same router `/mcp` and the bridge use), as JSON.
fn listed() -> BTreeMap<String, Value> {
    AxleMcp::tool_definitions()
        .into_iter()
        .map(|t| {
            (
                t.name.to_string(),
                serde_json::to_value(&t).expect("a tool serializes"),
            )
        })
        .collect()
}

#[test]
fn every_tool_declares_all_four_hints() {
    for (name, tool) in listed() {
        let annotations = tool
            .get("annotations")
            .unwrap_or_else(|| panic!("{name} has no annotations"));
        for hint in [
            "readOnlyHint",
            "destructiveHint",
            "idempotentHint",
            "openWorldHint",
        ] {
            assert!(
                annotations.get(hint).is_some_and(Value::is_boolean),
                "{name}: {hint} is not a boolean: {annotations}"
            );
        }
    }
}

#[test]
fn hints_match_the_pinned_table() {
    let listed = listed();
    let want: BTreeMap<&str, _> = EXPECTED.iter().copied().collect();
    let names: Vec<&str> = listed.keys().map(String::as_str).collect();
    let pinned: Vec<&str> = want.keys().copied().collect();
    assert_eq!(
        names, pinned,
        "the tool set changed: pin the new tool's hints"
    );
    for (name, tool) in &listed {
        let a = &tool["annotations"];
        let got = (
            a["readOnlyHint"].as_bool(),
            a["destructiveHint"].as_bool(),
            a["idempotentHint"].as_bool(),
            a["openWorldHint"].as_bool(),
        );
        let (r, d, i, o) = want[name.as_str()];
        assert_eq!(got, (Some(r), Some(d), Some(i), Some(o)), "{name}");
    }
}

#[test]
fn read_only_set_is_pinned() {
    let read_only: Vec<String> = listed()
        .into_iter()
        .filter(|(_, t)| t["annotations"]["readOnlyHint"] == Value::Bool(true))
        .map(|(name, _)| name)
        .collect();
    assert_eq!(read_only, READ_ONLY);
    // Read-only tools are idempotent and never destructive.
    for name in READ_ONLY {
        let (_, (r, d, i, _)) = EXPECTED.iter().find(|(n, _)| n == name).unwrap();
        assert!(*r && !*d && *i, "{name}");
    }
}

#[test]
fn no_tool_reaches_an_open_world() {
    for (name, tool) in listed() {
        assert_eq!(
            tool["annotations"]["openWorldHint"],
            Value::Bool(false),
            "{name}"
        );
    }
}

/// Exactly `finding_post` and `finding_list` are listed as deprecated, each with a one-line
/// description naming its new tool, and the new tool's annotations and parameters (the
/// calls themselves: `knowledge_tools::deprecated_aliases_answer_as_their_new_names`).
#[test]
fn aliases_are_pinned() {
    let listed = listed();
    let deprecated: Vec<&str> = listed
        .iter()
        .filter(|(_, t)| {
            t["description"]
                .as_str()
                .is_some_and(|d| d.contains("Deprecated"))
        })
        .map(|(n, _)| n.as_str())
        .collect();
    assert_eq!(deprecated, ["finding_list", "finding_post"]);
    for (old, new) in ALIASES {
        let (o, n) = (&listed[*old], &listed[*new]);
        assert!(
            o["description"].as_str().unwrap().ends_with(&format!(
                "Deprecated: use `{new}`. Removed in the next release."
            )),
            "{old}: {}",
            o["description"]
        );
        assert_eq!(o["annotations"], n["annotations"], "{old}");
        assert_eq!(o["inputSchema"], n["inputSchema"], "{old}");
    }
}
