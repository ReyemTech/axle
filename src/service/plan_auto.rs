//! Automatic approval of low-risk plans (`work.plan_auto_approve`).
//!
//! Every submitted plan is checked; a planner may add a one-line `auto_reason` (checked
//! like the rest of the plan). Axle checks every gate itself from durable data, never from
//! the planner's word, and the schema and settings gates read only the declared paths, never
//! the plan's wording. The task must be the owner's or filed by an agent whose home project
//! is the task's. An eligible submission gets one `plan_auto` row in the shared effects
//! queue, keyed to the exact plan message, due when its veto window ends. The decision
//! re-reads every gate, and the store approves only while the job's lease, the task's
//! version, its declared paths and the owner's open mail are what was checked.
//! `TaskService::tick_plan_auto` runs the due jobs (at startup, every 15 seconds and in
//! `AppState::tick_once`).

use serde::{Deserialize, Serialize};
use time::{Duration, OffsetDateTime};

use crate::delivery::engine::risk_tiers::{RiskTiers, Tier, TierGlob};
use crate::domain::{Actor, Message, MessageKind, SessionId, Task, TaskId, TaskSize};
use crate::service::specs::Spec;
use crate::settings::PlanAutoPolicy;

/// The effects-queue kind of a plan decision.
pub const KIND: &str = "plan_auto";
/// The longest `auto_reason`, in characters.
pub const MAX_REASON: usize = 240;
/// Decision attempts before a job is left dead (the plan stays for manual review).
pub const MAX_ATTEMPTS: i64 = 5;
/// How long one worker holds a claimed decision before another may recover it.
pub const LEASE: Duration = Duration::seconds(60);
/// How often the ticker looks for due decisions.
pub const TICK: std::time::Duration = std::time::Duration::from_secs(15);
/// The most decisions one pass takes.
pub const BATCH: u32 = 100;
/// The `last_error_class` of a job the owner stopped.
pub const STOPPED: &str = "stopped";

/// Paths no risk tier can make low risk: the schema and the settings registry. Only declared
/// paths decide these gates; plan wording never does.
const FORBIDDEN: &[(&str, &str)] = &[
    ("migrations/**", "migration"),
    ("src/settings.rs", "setting"),
];

/// Wording that asks the owner for a decision (matched lowercased).
const DECISION_WORDS: &[&str] = &[
    "please choose",
    "please decide",
    "which do you",
    "which one",
    "need your approval",
    "need your decision",
    "your call",
    "let me know",
];

/// The job a `plan_auto` row's `payload_ref` holds: whose submission it decides, the mode it
/// was armed under and its original deadline (retries move `next_attempt_at`, never this).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Job {
    pub task: TaskId,
    pub session: SessionId,
    pub mode: String,
    #[serde(with = "time::serde::rfc3339")]
    pub due: OffsetDateTime,
}

/// One gate that failed: a stable code and the owner-facing reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Failure {
    pub code: &'static str,
    pub detail: String,
}

/// What the gates decided, with the evidence the audit records.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default)]
pub struct Verdict {
    pub failures: Vec<Failure>,
    /// Each declared path and the low rule (or "default tier") that covers it.
    pub matched: Vec<(String, String)>,
}

impl Verdict {
    pub fn eligible(&self) -> bool {
        self.failures.is_empty()
    }

    /// The failures, one per line, for the owner.
    pub fn reasons(&self) -> Vec<String> {
        self.failures.iter().map(|f| f.detail.clone()).collect()
    }

    /// The codes, comma-joined: a stopped job's `last_error_class`.
    pub fn codes(&self) -> String {
        let mut codes: Vec<&str> = self.failures.iter().map(|f| f.code).collect();
        codes.dedup();
        codes.join(",")
    }
}

/// Everything the gates read. Gathered fresh for each check.
pub struct Input<'a> {
    pub task: &'a Task,
    /// The task came from an import (an external reference other than an owner schedule).
    pub imported: bool,
    pub plan: &'a str,
    /// The plan's explicit or inferred options.
    pub options: &'a [String],
    pub specs: &'a [Spec],
    /// The planner's optional `auto_reason`; `None` when it gave none.
    pub reason: Option<&'a str>,
    /// The task was created by an agent whose home project is the task's project.
    pub creator_home: bool,
    /// Open questions to the owner on this task (see [`is_question`]).
    pub open_questions: usize,
    /// The task's declared paths (normalised).
    pub declared: &'a [String],
    pub tiers: &'a RiskTiers,
    pub plan_low: &'a [String],
    /// The plan carries a reprioritize `order`.
    pub order: bool,
}

fn fail(code: &'static str, detail: impl Into<String>) -> Failure {
    Failure {
        code,
        detail: detail.into(),
    }
}

/// `auto_reason`: one nonblank line of at most [`MAX_REASON`] characters, no control or
/// invisible characters. The trimmed reason, or why not.
pub fn check_reason(reason: &str) -> Result<&str, &'static str> {
    let r = reason.trim();
    if r.is_empty() {
        return Err("auto_reason is blank");
    }
    if r.chars().count() > MAX_REASON {
        return Err("auto_reason is longer than 240 characters");
    }
    if r.chars().any(|c| {
        c.is_control()
            || matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2064}' | '\u{feff}')
    }) {
        return Err("auto_reason must be one line without control or invisible characters");
    }
    Ok(r)
}

/// Whether an open message to the owner asks them something: it offers quick replies, asks a
/// question or uses decision wording. Plans and Axle's own notes are not questions.
pub fn is_question(m: &Message) -> bool {
    if m.kind == MessageKind::Plan || !matches!(m.from, Actor::Agent(..)) {
        return false;
    }
    let body = m.body.to_lowercase();
    !m.options.is_empty() || body.contains('?') || DECISION_WORDS.iter().any(|w| body.contains(w))
}

/// The veto delay of `policy`, or `None` when automatic approval is off.
pub fn delay(policy: PlanAutoPolicy) -> Option<Duration> {
    policy
        .delay_seconds()
        .map(|s| Duration::seconds(i64::try_from(s).unwrap_or(i64::MAX)))
}

fn has_wild(g: &str) -> bool {
    g.contains(['*', '?', '[', '{'])
}

/// The segments of `g` before its first wildcard segment.
fn literal_prefix(g: &str) -> String {
    g.split('/')
        .take_while(|seg| !has_wild(seg))
        .collect::<Vec<_>>()
        .join("/")
}

/// A literal file name: no wildcard, and its last segment has an extension. A literal path
/// without one may be a directory and names everything beneath it.
/// A leading dot (`.github`, `.cargo`) or a trailing one names a directory, not an extension.
fn is_file(p: &str) -> bool {
    !has_wild(p)
        && p.rsplit('/')
            .next()
            .is_some_and(|last| last.rfind('.').is_some_and(|i| i > 0 && i + 1 < last.len()))
}

fn under(path: &str, dir: &str) -> bool {
    path == dir
        || path
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Whether declared directory or wildcard `p` may hold a file high glob `h` names: `h` has a
/// fixed prefix and overlaps `p` (`src/http/**` meets `src/**`), or a segment of `p` itself
/// matches `h`'s name pattern (`src/auth/**` meets `**/auth*/**`). A basename-only glob such
/// as `**/*secret*` would overlap every directory; the auto-merge gate checks each real file.
fn dir_meets_high(p: &str, h: &str) -> bool {
    if !literal_prefix(h).is_empty() {
        return crate::store::globs_overlap(p, h)
            || crate::store::globs_overlap(&format!("{p}/**"), h);
    }
    let name = h.strip_suffix("/**").unwrap_or(h);
    let glob = TierGlob::new(name);
    let mut ancestor = String::new();
    let tree = p.strip_suffix("/**").unwrap_or(p);
    tree.split('/').any(|seg| {
        if !ancestor.is_empty() {
            ancestor.push('/');
        }
        ancestor.push_str(seg);
        // A trailing `/**` names only what lies below, the part the auto-merge gate checks;
        // any other wildcard segment (`[a]uth`, `*.md`, a middle `**`) may itself be a
        // matching name, so compare it as a pattern, failing closed when unsure.
        if has_wild(seg) {
            crate::store::globs_overlap(&ancestor, name)
        } else {
            glob.is_match(&ancestor)
        }
    })
}

/// Whether low rule `low` provably covers every file declared path `p` can name: they are
/// equal, `low` is a directory (`dir` or `dir/**`) holding `p`'s literal part, or `p` is a
/// literal file name `low` matches. Anything else is ambiguous and stays manual.
fn covers(low: &str, p: &str) -> bool {
    if low == p {
        return true;
    }
    let dir = if !has_wild(low) {
        Some(low)
    } else {
        low.strip_suffix("/**").filter(|d| !has_wild(d))
    };
    let literal = if has_wild(p) {
        literal_prefix(p)
    } else {
        p.to_string()
    };
    if let Some(dir) = dir
        && !literal.is_empty()
        && under(&literal, dir)
    {
        return true;
    }
    // A literal declaration also names everything beneath it; only a file name (its last
    // segment has an extension) is safe to test against a wildcard rule.
    is_file(p) && TierGlob::new(low).is_match(p)
}

/// The audit's one-line why of an eligible plan with no planner reason: the first three
/// declared paths and their low rules, e.g. `Touches only docs/cli.md (docs/**)`.
pub fn summary(matched: &[(String, String)]) -> String {
    let mut s = matched
        .iter()
        .take(3)
        .map(|(p, r)| format!("{p} ({r})"))
        .collect::<Vec<_>>()
        .join(", ");
    if matched.len() > 3 {
        s.push_str(&format!(" and {} more", matched.len() - 3));
    }
    format!("Touches only {s}")
}

/// Every gate, in a stable order. A planner's vote alone never passes them.
pub fn evaluate(i: &Input<'_>) -> Verdict {
    let mut v = Verdict::default();
    let t = i.task;
    if i.order {
        v.failures
            .push(fail("order", "A reorder always needs the owner."));
    }
    if let Some(r) = i.reason
        && let Err(why) = check_reason(r)
    {
        v.failures.push(fail(
            "reason",
            format!("The planner's reason is invalid: {why}."),
        ));
    }
    let own = t.created_by == Actor::Human || i.creator_home;
    if !own
        || i.imported
        || t.request_depth > 0
        || t.origin_task_id.is_some()
        || !t.request_chain.is_empty()
        || t.request_dedupe_key.is_some()
    {
        v.failures.push(fail(
            "not_owner_task",
            "The task was not filed by the owner or by an agent in its own project (peer request, \
             import or another project's agent).",
        ));
    }
    if !matches!(t.size, TaskSize::Xs | TaskSize::S) {
        v.failures
            .push(fail("size", "The task is not sized XS or S."));
    }
    if !i.options.is_empty() {
        v.failures.push(fail(
            "options",
            "The plan offers options for the owner to choose from.",
        ));
    }
    if i.open_questions > 0 {
        v.failures.push(fail(
            "open_question",
            "The task has an open question for the owner.",
        ));
    }
    let mut migration = false;
    let mut setting = false;
    if i.declared.is_empty() {
        v.failures.push(fail(
            "no_paths",
            "The task declares no paths, so its scope cannot be checked.",
        ));
    }
    if let Some(why) = i.tiers.broken() {
        v.failures.push(fail(
            "tiers_broken",
            format!("The risk tiers cannot be read: {why}."),
        ));
    }
    let lows: Vec<&str> = i
        .tiers
        .low_globs()
        .chain(i.plan_low.iter().map(String::as_str))
        .collect();
    for p in i.declared {
        for (glob, what) in FORBIDDEN {
            if crate::store::globs_overlap(p, glob) {
                if *what == "migration" {
                    migration = true;
                } else {
                    setting = true;
                }
            }
        }
        // A file name must match a high glob, or sit above a glob that names its inside (a
        // dotted directory); anything broader meets one by prefix or segment (`dir_meets_high`).
        let dotted_directory =
            is_file(p) && lows.iter().any(|low| low.strip_suffix("/**") == Some(p));
        let high = |h: &&str| {
            if is_file(p) && !dotted_directory {
                TierGlob::new(h).is_match(p) || under(&literal_prefix(h), p)
            } else {
                dir_meets_high(p, h)
            }
        };
        if let Some(h) = i.tiers.high_globs().find(high) {
            v.failures.push(fail(
                "path_high",
                format!("Declared path {p} may touch high-risk files ({h})."),
            ));
            continue;
        }
        match lows.iter().find(|l| covers(l, p)) {
            Some(l) => v.matched.push((p.clone(), (*l).to_string())),
            None if i.tiers.default_tier() == Tier::Low => {
                // Nothing proves a dotted name (`vendor.v1`) is a file, so check it as a
                // directory too, as a wildcard path is.
                if let Some(h) = i.tiers.high_globs().find(|h| dir_meets_high(p, h)) {
                    v.failures.push(fail(
                        "path_high",
                        format!("Declared path {p} may touch high-risk files ({h})."),
                    ));
                    continue;
                }
                v.matched.push((p.clone(), "default tier".to_string()));
            }
            None => v.failures.push(fail(
                "path_not_low",
                format!("Declared path {p} has no low-risk rule and the default tier is high."),
            )),
        }
    }
    if migration {
        v.failures.push(fail(
            "migration",
            "The plan may include a migration, contract or rebuild step.",
        ));
    }
    if setting {
        v.failures
            .push(fail("setting", "The plan may add a setting."));
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner_task() -> Task {
        use crate::domain::*;
        let now = time::OffsetDateTime::UNIX_EPOCH;
        Task {
            id: TaskId::new(),
            project_id: ProjectId::new(),
            parent_id: None,
            title: "Tidy".into(),
            body: String::new(),
            status: TaskStatus::Planning,
            owner_session_id: None,
            owner_agent_id: None,
            lease_expires_at: None,
            lease_epoch: 0,
            lease_ttl: None,
            eligibility: Eligibility::default(),
            created_by: Actor::Human,
            created_at: now,
            updated_at: now,
            done_at: None,
            acked_at: None,
            version: 1,
            expected_prs: None,
            requires_plan: true,
            plan_state: PlanState::Submitted,
            block: None,
            delivery_stage: None,
            sanctioned: false,
            request_depth: 0,
            origin_task_id: None,
            request_chain: Vec::new(),
            request_dedupe_key: None,
            priority: Priority::Normal,
            size: TaskSize::S,
            requirements: TaskRequirements::default(),
            rank: None,
            plan_only: false,
            docs: Vec::new(),
        }
    }

    fn verdict_for(tiers: &RiskTiers, declared: &[&str]) -> Verdict {
        let task = owner_task();
        let declared: Vec<String> = declared.iter().map(|d| d.to_string()).collect();
        evaluate(&Input {
            task: &task,
            imported: false,
            plan: "Tidy things.",
            options: &[],
            specs: &[],
            reason: Some("Small tidy-up."),
            creator_home: false,
            open_questions: 0,
            declared: &declared,
            tiers,
            plan_low: &[],
            order: false,
        })
    }

    #[test]
    fn default_low_tier_counts_for_plan_auto_approve() {
        let tiers = RiskTiers::new::<&str>(&[], &[], Tier::Low);
        let v = verdict_for(&tiers, &["src/lib.rs"]);
        assert!(v.eligible(), "{:?}", v.failures);
        assert_eq!(v.matched, [("src/lib.rs".into(), "default tier".into())]);
    }

    #[test]
    fn high_glob_still_blocks() {
        let tiers = RiskTiers::new(&["src/store/**"], &[], Tier::Low);
        for p in ["src/store/postgres/mod.rs", "src"] {
            let v = verdict_for(&tiers, &[p]);
            assert!(
                v.failures.iter().any(|f| f.code == "path_high"),
                "{p}: {v:?}"
            );
        }
    }

    #[test]
    fn dotted_name_under_default_low_may_be_a_directory() {
        for (high, p) in [
            ("vendor.v1/secrets/**", "vendor.v1"),
            ("**/*.v1/**", "vendor.v1"),
            ("src/**/secrets/**", "src/vendor.v1"),
        ] {
            let tiers = RiskTiers::new(&[high], &[], Tier::Low);
            let v = verdict_for(&tiers, &[p]);
            assert!(
                v.failures.iter().any(|f| f.code == "path_high"),
                "{high} {p}: {v:?}"
            );
        }
        // A basename-only glob does not name a dotted directory's inside.
        let tiers = RiskTiers::new(&["**/secrets/**"], &[], Tier::Low);
        assert!(verdict_for(&tiers, &["vendor.v1"]).eligible());
    }

    #[test]
    fn directories_meet_high_globs_by_prefix_or_segment() {
        let tiers = RiskTiers::new(&["**/*secret*"], &["tests/**"], Tier::High);
        let v = verdict_for(&tiers, &["tests/node_exec/**"]);
        assert!(v.eligible(), "{:?}", v.failures);
        // A wildcard segment is compared as a pattern; `node_*` cannot be proved apart from
        // `*secret*` (`node_secret` matches both), so it fails closed.
        let v = verdict_for(&tiers, &["tests/node_*/**"]);
        assert!(v.failures.iter().any(|f| f.code == "path_high"), "{v:?}");
        let tiers = RiskTiers::new(&["**/*.pem"], &["tests/**"], Tier::High);
        let v = verdict_for(&tiers, &["tests/*.rs"]);
        assert!(v.eligible(), "{:?}", v.failures);
        let tiers = RiskTiers::new(
            &["src/http/**", "**/auth*/**", "**/.env*", "**/*secret*"],
            &["src/**", "config/**"],
            Tier::High,
        );
        for p in [
            "src/**",
            "src/auth/**",
            "src/[a]uth/**",
            "src/**/auth/**",
            "src/**/foo/**",
            "src/au*/**",
            "config/.env.d/**",
            "src/secret_store.rs",
        ] {
            let v = verdict_for(&tiers, &[p]);
            assert!(
                v.failures.iter().any(|f| f.code == "path_high"),
                "{p}: {v:?}"
            );
        }
    }

    #[test]
    fn default_high_still_blocks() {
        let tiers = RiskTiers::new::<&str>(&[], &[], Tier::High);
        let v = verdict_for(&tiers, &["src/lib.rs"]);
        assert!(v.failures.iter().any(|f| f.code == "path_not_low"), "{v:?}");
    }

    #[test]
    fn coverage_needs_an_explicit_low_rule() {
        assert!(covers("docs/**", "docs/cli.md"));
        assert!(covers("docs/**", "docs/**"));
        assert!(covers("docs/**", "docs/a/*.md"));
        assert!(covers("docs", "docs/cli.md"));
        assert!(covers("docs/*.md", "docs/cli.md"));
        assert!(covers("docs/*.md", "docs/*.md"));
        // A literal directory may hold anything; a wildcard rule cannot prove it.
        assert!(!covers("docs/*.md", "docs"));
        assert!(!covers("docs/*.md", "docs/**"));
        assert!(!covers("docs/**", "doc*/x.md"));
        assert!(!covers("docs/**", "src/lib.rs"));
        assert!(!covers("**/*.md", "src"));
    }

    #[test]
    fn broad_declarations_never_reach_the_registry_or_schema() {
        use crate::delivery::engine::risk_tiers::{RiskTiers, Tier};
        let lows = ["src/**".to_string(), "**".to_string()];
        let tiers = RiskTiers::new::<&str>(&[], &[], Tier::Low);
        for declared in [
            "src/**",
            "src",
            "**",
            "src/*.rs",
            "*/settings.rs",
            "migrations",
        ] {
            let task = owner_task();
            let v = evaluate(&Input {
                task: &task,
                imported: false,
                plan: "Tidy things.",
                options: &[],
                specs: &[],
                reason: Some("Small tidy-up."),
                creator_home: false,
                open_questions: 0,
                declared: &[declared.to_string()],
                tiers: &tiers,
                plan_low: &lows,
                order: false,
            });
            assert!(
                v.failures
                    .iter()
                    .any(|f| f.code == "setting" || f.code == "migration"),
                "{declared}: {:?}",
                v.failures
            );
        }
    }

    #[test]
    fn literal_files_match_high_globs_exactly() {
        use crate::delivery::engine::risk_tiers::{RiskTiers, Tier};
        let tiers = RiskTiers::new(
            &["**/*secret*", "**/Cargo.toml", "**/migrations/**"],
            &["**/*.md", "src/**", "tests/**"],
            Tier::High,
        );
        let check = |declared: &str| {
            let task = owner_task();
            evaluate(&Input {
                task: &task,
                imported: false,
                plan: "No migration; no new query, setting or migration.",
                options: &[],
                specs: &[],
                reason: None,
                creator_home: false,
                open_questions: 0,
                declared: &[declared.to_string()],
                tiers: &tiers,
                plan_low: &[],
                order: false,
            })
        };
        for p in [
            "docs/web-ui.md",
            "src/service/velocity.rs",
            "src/ui/process_metrics.rs",
            "tests/ui/process_metrics.rs",
        ] {
            let v = check(p);
            assert!(v.eligible(), "{p}: {:?}", v.failures);
        }
        let v = check("src/secrets.rs");
        assert!(
            v.failures.iter().any(|f| f.code == "path_high"),
            "{:?}",
            v.failures
        );
        // A basename-only glob does not count against a directory; the auto-merge gate
        // classifies each real changed file. A wildcard segment may itself name a match.
        for (p, high) in [("src", false), ("tests/**", false), ("docs/*.md", true)] {
            let v = check(p);
            assert_eq!(
                v.failures.iter().any(|f| f.code == "path_high"),
                high,
                "{p}: {:?}",
                v.failures
            );
        }
        // A dotted directory still meets a high glob that names its inside.
        let dotted = RiskTiers::new(&["vendor.v1/secrets/**"], &["vendor.v1/**"], Tier::High);
        let task = owner_task();
        let v = evaluate(&Input {
            task: &task,
            imported: false,
            plan: "Tidy.",
            options: &[],
            specs: &[],
            reason: None,
            creator_home: false,
            open_questions: 0,
            declared: &["vendor.v1".to_string()],
            tiers: &dotted,
            plan_low: &[],
            order: false,
        });
        assert!(
            v.failures.iter().any(|f| f.code == "path_high"),
            "{:?}",
            v.failures
        );
        // A dot directory is a directory, but `**/workflows/**` meets it only by a segment.
        let workflows = RiskTiers::new(&["**/workflows/**"], &[".github/**"], Tier::High);
        for (declared, high) in [
            (".github", false),
            (".github/workflows/ci.yml", true),
            (".github/workflows", true),
            (".github/workflows/**", true),
        ] {
            let task = owner_task();
            let v = evaluate(&Input {
                task: &task,
                imported: false,
                plan: "Tidy.",
                options: &[],
                specs: &[],
                reason: None,
                creator_home: false,
                open_questions: 0,
                declared: &[declared.to_string()],
                tiers: &workflows,
                plan_low: &[],
                order: false,
            });
            assert_eq!(
                v.failures.iter().any(|f| f.code == "path_high"),
                high,
                "{declared}: {:?}",
                v.failures
            );
        }
        assert!(is_file("docs/web-ui.md") && is_file(".github/x.yml"));
        assert!(!is_file(".github") && !is_file(".cargo") && !is_file("docs.") && !is_file("docs"));
        assert!(!covers("**/*.yml", ".github"));
        let v = check("src/settings.rs");
        assert!(
            v.failures.iter().any(|f| f.code == "setting"),
            "{:?}",
            v.failures
        );
    }

    #[test]
    fn summary_names_three_paths_then_counts() {
        let m = |n: usize| -> Vec<(String, String)> {
            (0..n)
                .map(|i| (format!("docs/{i}.md"), "docs/**".to_string()))
                .collect()
        };
        assert_eq!(summary(&m(1)), "Touches only docs/0.md (docs/**)");
        assert_eq!(
            summary(&m(5)),
            "Touches only docs/0.md (docs/**), docs/1.md (docs/**), docs/2.md (docs/**) and 2 more"
        );
    }

    #[test]
    fn reasons_are_one_short_line() {
        assert_eq!(check_reason("  Fixes a typo. "), Ok("Fixes a typo."));
        assert!(check_reason("  ").is_err());
        assert!(check_reason("a\nb").is_err());
        assert!(check_reason("a\u{200b}b").is_err());
        assert!(check_reason(&"x".repeat(241)).is_err());
        assert!(check_reason(&"x".repeat(240)).is_ok());
    }

    #[test]
    fn an_order_always_needs_the_owner() {
        use crate::delivery::engine::risk_tiers::{RiskTiers, Tier};
        let tiers = RiskTiers::new::<&str>(&[], &[], Tier::Low);
        let task = owner_task();
        let v = evaluate(&Input {
            task: &task,
            imported: false,
            plan: "Reorder the queue.",
            options: &[],
            specs: &[],
            reason: None,
            creator_home: false,
            open_questions: 0,
            declared: &[],
            tiers: &tiers,
            plan_low: &[],
            order: true,
        });
        let f = v
            .failures
            .iter()
            .find(|f| f.code == "order")
            .expect("order gate");
        assert_eq!(f.detail, "A reorder always needs the owner.");
    }
}
