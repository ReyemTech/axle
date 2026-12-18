//! The bridge's model probes (`bridge::models`): Claude Code answers an `initialize` control
//! request with its models, and a missing or failing `claude` reports nothing.

use crate::common;

use std::path::PathBuf;
use std::time::Duration;

use axle::bridge::models::{find_claude, probe_claude};

/// A fresh directory under the target's temp dir.
fn scratch(name: &str) -> PathBuf {
    let base = std::env::var_os("CARGO_TARGET_TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join(format!("axl-models-{name}-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A fake `claude` that checks the request it is sent, answers it like Claude Code
/// 2.1.351 (a system line first), then waits to be killed.
const ANSWERS: &str = r#"#!/bin/sh
[ "$AXL_SESSION" = "off" ] || exit 3
[ "$1 $2 $3 $4 $5 $6" = "-p --input-format stream-json --output-format stream-json --verbose" ] || exit 4
read line
case "$line" in *'"subtype":"initialize"'*) ;; *) exit 5 ;; esac
echo '{"type":"system","subtype":"hook"}'
echo '{"type":"control_response","response":{"subtype":"success","request_id":"axl-models","response":{"models":[{"value":"default","resolvedModel":"claude-opus-5-5","displayName":"Default (recommended)"},{"value":"fable","resolvedModel":"claude-fable-5-2","displayName":"Fable","description":"For your toughest challenges"},{"value":"sonnet","resolvedModel":"claude-sonnet-5-5","displayName":"Sonnet"},{"value":"claude-fable-5-1","resolvedModel":"claude-fable-5-1","displayName":"Fable 5.1","overflow":true}]}}}'
sleep 30
"#;

#[tokio::test]
async fn claude_lists_its_aliases() {
    let dir = scratch("ok");
    let bin = common::fake_bin::fake_bin(&dir, "claude", ANSWERS);
    assert_eq!(
        find_claude(Some(dir.to_str().unwrap())).as_deref(),
        Some(bin.as_path())
    );
    let started = std::time::Instant::now();
    let models = probe_claude(&bin, Duration::from_secs(20))
        .await
        .expect("models");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "it does not wait for exit"
    );
    let got: Vec<_> = models
        .iter()
        .map(|m| (m.id.as_str(), m.resolved.as_deref(), m.is_default))
        .collect();
    assert_eq!(
        got,
        [
            ("default", Some("claude-opus-5-5"), true),
            ("fable", Some("claude-fable-5-2"), false),
            ("sonnet", Some("claude-sonnet-5-5"), false),
        ]
    );
    // Best of these: fable (the highest line reported).
    let d = axle::settings::Effective::defaults();
    assert_eq!(
        d.planning_model("claude-code", &models).as_deref(),
        Some("fable")
    );
}

#[tokio::test]
async fn a_missing_or_failing_claude_reports_nothing() {
    let dir = scratch("bad");
    assert!(find_claude(Some(dir.to_str().unwrap())).is_none());
    assert!(
        probe_claude(&dir.join("claude"), Duration::from_secs(5))
            .await
            .is_none()
    );
    let fails = common::fake_bin::fake_bin(&dir, "claude", "#!/bin/sh\necho 'not json'\nexit 1\n");
    assert!(probe_claude(&fails, Duration::from_secs(5)).await.is_none());
    // One that never answers is given up at the timeout.
    let silent = common::fake_bin::fake_bin(&scratch("silent"), "claude", "#!/bin/sh\nsleep 30\n");
    let started = std::time::Instant::now();
    assert!(
        probe_claude(&silent, Duration::from_millis(300))
            .await
            .is_none()
    );
    assert!(started.elapsed() < Duration::from_secs(5));
}
