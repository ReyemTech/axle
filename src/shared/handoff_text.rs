//! The exact texts of a session handoff (spec "Compose", "Save", "Inject, re-key,
//! continue"). Every text Axle types or sends is fixed here; none carries peer text except
//! the task id and the agent and host labels.

use crate::domain::{HandoffTrigger, PaneDriver};

/// Whether subagents of `harness` keep running through a `/clear` and hand back to the fresh
/// session (Claude Code), so a handoff need not wait for them. Shared: the bridge's pane
/// driver reads it too.
pub fn harness_subagents_survive_clear(harness: &str) -> bool {
    harness == "claude-code"
}

/// What the agent is asked to do (the `<why>` is per trigger). `subagents_survive_clear`
/// (Claude Code) asks it to list its running subagents instead of waiting for them: they
/// keep running through the reset and hand back to the fresh session.
pub fn compose_text(
    trigger: HandoffTrigger,
    percent: Option<f64>,
    task: Option<&str>,
    subagents_survive_clear: bool,
) -> String {
    let why = match (trigger, percent, task) {
        (HandoffTrigger::Context, Some(p), _) => format!("your context is {}% full", p.round()),
        (HandoffTrigger::Context, None, _) => "your context is filling".to_string(),
        (HandoffTrigger::TaskDone, _, Some(t)) => {
            format!("you finished `{t}` and the next task should start clean")
        }
        (HandoffTrigger::TaskDone, _, None) => {
            "you finished your task and the next task should start clean".to_string()
        }
        (HandoffTrigger::Human, _, _) => "the owner asked for a handoff".to_string(),
    };
    let (wait, in_flight) = if subagents_survive_clear {
        (
            "If a build, test run or background shell you started yourself is still running, \
             wait for it to finish first. Do not wait for your subagents: they keep running and \
             report to the fresh session, so list each running one under In flight (subagents) \
             (what it is doing, its worktree and branch) so the next session expects its \
             hand-back.",
            " In flight (subagents);",
        )
    } else {
        (
            "If a build, test run, background shell or subagent of yours is still running, \
             wait for it to finish first.",
            "",
        )
    };
    format!(
        "Axle: {why}, so this session will continue in a fresh one. Write a handoff now, as \
         you would for a colleague who starts cold. {wait} Pull live facts \
         (`git status -sb`, `git log --oneline -5`) rather than memory. Use these sections, \
         skipping only empty ones: Goal; Decisions made (and why); Files touched; Git / branch \
         state;{in_flight} Done so far; Next steps; Open questions; Resume commands. Then call \
         the axle `session_handoff` tool with `action: \"save\"` and the markdown as `body`, \
         and end your turn. Do not start new work."
    )
}

/// The answer to a save when a driver will reset the session (A).
pub const SAVED_DRIVER: &str = "Saved. Axle will clear this session and continue in a fresh \
                                one with this handoff. End your turn now.";

/// The answer to a save when the human resets the session (C).
pub const SAVED_HUMAN: &str = "Saved. End your turn with one line for the human: `Handoff \
                               ready — type /clear to continue in a fresh session.` Axle \
                               loads the handoff in the new session.";

/// The refusal of a save Axle did not ask for, given no `reason`.
pub const NOT_REQUESTED: &str = "No handoff was requested for this session. If your user \
                                 asked for one, save with `reason: \"user\"`; if your context \
                                 is full, with `reason: \"context\"`.";

/// The refusal of a `context` start the project's settings do not allow.
pub const CONTEXT_DISABLED: &str = "This project does not let agents start a handoff for a \
                                    full context (handoff.enabled and handoff.on_context). Keep \
                                    working.";

/// The refusal of a `context` start below the floor.
pub fn context_low(percent: f64) -> String {
    format!(
        "Your context was {}% full at your last stop; keep working.",
        percent.round()
    )
}

/// Why a saved handoff was cancelled when its session kept working after the save.
pub const OUTDATED: &str = "Outdated: the session kept working";

/// The detail of a handoff asked again because the last one was outdated.
pub const REASKED: &str = "Asked again: the last handoff was outdated";

/// Why a handoff not yet saved was cancelled when its session was cleared.
pub const CLEARED_UNSAVED: &str = "Cleared before the handoff was saved";

/// The first prompt of the fresh session.
pub const CONTINUE: &str =
    "Axle: you are continuing from the session handoff above. Start with its Next steps.";

/// What a pane driver types right after `/clear` for a harness that starts no turn by itself
/// after a clear: Codex fires its SessionStart hook (which loads the handoff) only with the
/// next prompt, so without one the fresh session waits for the human.
pub const CLEAR_FOLLOW_UP: &str = "Axle: continue from the session handoff. Start with its \
                                   Next steps.";

/// Whether a pane driver types [`CLEAR_FOLLOW_UP`] after `/clear` for `harness`.
pub fn clear_follow_up(harness: &str) -> Option<&'static str> {
    (harness == "codex").then_some(CLEAR_FOLLOW_UP)
}

/// The line that ends a handoff body cut for injection.
pub const CONTINUES: &str =
    "The handoff continues: call `session_handoff` with `action: \"read\"` for the full text.";

/// `body` as SessionStart injects it: whole when it fits in `max` bytes, else cut at the last
/// line boundary that fits, with the [`CONTINUES`] line. Returns the text and whether it was
/// cut.
pub fn inject_body(body: &str, max: usize) -> (String, bool) {
    if body.len() <= max {
        return (body.to_string(), false);
    }
    let mut end = max;
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    let cut = match body[..end].rfind('\n') {
        Some(nl) => &body[..nl],
        None => &body[..end],
    };
    (format!("{}\n\n{CONTINUES}", cut.trim_end()), true)
}

/// The Needs you card while the human is asked to type `/clear`.
pub fn needs_you_ready(agent: &str, host: &str, pane: Option<(PaneDriver, &str)>) -> String {
    match pane {
        Some((driver, pane)) => {
            format!("Handoff ready — type /clear in {agent} on {host}, {driver} pane {pane}")
        }
        None => format!("Handoff ready — type /clear in {agent} on {host}"),
    }
}

/// The Needs you card when a loaded handoff got no continue prompt.
pub fn needs_you_loaded(agent: &str, host: &str) -> String {
    format!("Handoff loaded — say anything to continue in {agent} on {host}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inject_body_cuts_at_a_line() {
        assert_eq!(inject_body("a\nb", 10), ("a\nb".to_string(), false));
        let (cut, truncated) = inject_body("line one\nline two\nline three", 20);
        assert!(truncated);
        assert_eq!(cut, format!("line one\nline two\n\n{CONTINUES}"));
        // No newline in reach: cut at a character boundary.
        let (cut, truncated) = inject_body("ééééé", 3);
        assert!(truncated);
        assert_eq!(cut, format!("é\n\n{CONTINUES}"));
    }

    #[test]
    fn texts_exact() {
        let tail = ", so this session will continue in a fresh one. Write a handoff now, as you \
                    would for a colleague who starts cold. If a build, test run, background \
                    shell or subagent of yours is still running, wait for it to finish first. \
                    Pull live facts (`git status -sb`, `git log --oneline -5`) rather than \
                    memory. Use these sections, skipping only empty ones: Goal; Decisions made \
                    (and why); Files touched; Git / branch state; Done so far; Next steps; Open \
                    questions; Resume commands. Then call the axle `session_handoff` tool with \
                    `action: \"save\"` and the markdown as `body`, and end your turn. Do not \
                    start new work.";
        assert_eq!(
            compose_text(HandoffTrigger::Context, Some(72.4), None, false),
            format!("Axle: your context is 72% full{tail}")
        );
        assert_eq!(
            compose_text(HandoffTrigger::TaskDone, None, Some("axl-1234abcd"), false),
            format!("Axle: you finished `axl-1234abcd` and the next task should start clean{tail}")
        );
        assert_eq!(
            compose_text(HandoffTrigger::Human, Some(50.0), None, false),
            format!("Axle: the owner asked for a handoff{tail}")
        );
        let claude = "Axle: your context is 72% full, so this session will continue in a fresh \
                      one. Write a handoff now, as you would for a colleague who starts cold. If \
                      a build, test run or background shell you started yourself is still \
                      running, wait for it to finish first. Do not wait for your subagents: they \
                      keep running and report to the fresh session, so list each running one \
                      under In flight (subagents) (what it is doing, its worktree and branch) so \
                      the next session expects its hand-back. Pull live facts (`git status -sb`, \
                      `git log --oneline -5`) rather than memory. Use these sections, skipping \
                      only empty ones: Goal; Decisions made (and why); Files touched; Git / \
                      branch state; In flight (subagents); Done so far; Next steps; Open \
                      questions; Resume commands. Then call the axle `session_handoff` tool with \
                      `action: \"save\"` and the markdown as `body`, and end your turn. Do not \
                      start new work.";
        assert_eq!(
            compose_text(HandoffTrigger::Context, Some(72.4), None, true),
            claude
        );
        assert_eq!(
            SAVED_DRIVER,
            "Saved. Axle will clear this session and continue in a fresh one with this \
             handoff. End your turn now."
        );
        assert_eq!(
            SAVED_HUMAN,
            "Saved. End your turn with one line for the human: `Handoff ready — type /clear to \
             continue in a fresh session.` Axle loads the handoff in the new session."
        );
        assert_eq!(
            NOT_REQUESTED,
            "No handoff was requested for this session. If your user asked for one, save with \
             `reason: \"user\"`; if your context is full, with `reason: \"context\"`."
        );
        assert_eq!(
            context_low(30.4),
            "Your context was 30% full at your last stop; keep working."
        );
        assert_eq!(
            CONTINUE,
            "Axle: you are continuing from the session handoff above. Start with its Next steps."
        );
        assert_eq!(
            needs_you_ready("claude-code", "MacMini", Some((PaneDriver::Herdr, "w1:p3"))),
            "Handoff ready — type /clear in claude-code on MacMini, herdr pane w1:p3"
        );
        assert_eq!(
            needs_you_ready("codex", "linux", None),
            "Handoff ready — type /clear in codex on linux"
        );
    }
}
