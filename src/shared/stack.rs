//! Stacking advice for overlapping tasks: the `task_claim` note (server) and the `axl guard`
//! warning (hook) share it.

/// Branch names never offered as a base to stack on: a default branch is where stacked work
/// lands, not a task's own work.
const TRUNKS: &[&str] = &["main", "master", "trunk", "develop", "HEAD"];

/// The literal placeholders a restack command may carry instead of a branch name, left
/// unquoted; anything else in angle brackets is a real (if odd) branch name and is quoted.
const PLACEHOLDERS: [&str; 2] = ["<your-branch>", "<child-branch>"];

/// `word` as one shell word for a copy-pasted command: left as is when it holds only
/// characters a shell never interprets (or is one of [`PLACEHOLDERS`]), otherwise quoted.
/// Branch names come from other tasks' PRs, and Git allows `;`, `$`, `(` and backticks in
/// them. A word with a backtick uses ANSI-C quoting (`$'…\x60…'`), so the name is kept
/// exactly while the Markdown code span around the command never sees a backtick.
pub fn shell_word(word: &str) -> String {
    let safe = !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._/-+@:%,=".contains(c));
    if safe || PLACEHOLDERS.contains(&word) {
        word.to_string()
    } else if word.contains('`') {
        let mut out = String::from("$'");
        for c in word.chars() {
            match c {
                '`' => out.push_str("\\x60"),
                '\'' => out.push_str("\\'"),
                '\\' => out.push_str("\\\\"),
                c => out.push(c),
            }
        }
        out.push('\'');
        out
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

/// Whether `b` may be named in stacking advice: a task branch (not a default branch) of at
/// most 255 ASCII letters, digits and `/ . _ - + @ # = , %`, shaped like a git branch name.
/// The name is peer-written (a workspace report or a PR's head), so anything else is left out
/// rather than quoted into advice.
pub fn stackable_branch(b: &str) -> bool {
    !b.is_empty()
        && b.len() <= 255
        && !TRUNKS.contains(&b)
        && b.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+@#=,%".contains(c))
        && !b.starts_with(['-', '/', '.'])
        && !b.ends_with(['/', '.'])
        && !b.contains("..")
        && !b.contains("//")
        && !b.ends_with(".lock")
}

/// One overlapping task, as stacking advice sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StackCandidate<'a> {
    pub short_id: &'a str,
    pub branch: Option<&'a str>,
    pub open_pr: Option<i64>,
}

/// The stacking advice for a set of overlapping tasks, or `None` when none of them has a
/// branch to stack on (the caller then advises coordinating or waiting). The base is the
/// newest open PR (the highest number) among the overlaps with a branch, else the first
/// overlap with a branch; the others with a branch are listed. One paragraph, shared by the
/// `task_claim` / `task_update` note and the `axl guard` warning.
pub fn stack_advice(candidates: &[StackCandidate<'_>]) -> Option<String> {
    let mut with: Vec<(StackCandidate<'_>, &str)> = candidates
        .iter()
        .filter_map(|c| c.branch.filter(|b| stackable_branch(b)).map(|b| (*c, b)))
        .collect();
    // The first of the highest PR numbers; an open PR beats none.
    let mut at = None;
    for (i, (c, _)) in with.iter().enumerate() {
        if at.is_none_or(|j: usize| c.open_pr > with[j].0.open_pr) {
            at = Some(i);
        }
    }
    let (base, branch) = with.remove(at?);
    let what = |c: &StackCandidate<'_>| match c.open_pr {
        Some(n) => format!("{}, PR #{n}", c.short_id),
        None => format!("{}, no PR yet", c.short_id),
    };
    let mut s = format!(
        "Stack on it rather than wait: start your branch from `{branch}` ({}) and open your \
         PR with base `{branch}`. Axle registers the GitHub stack when \
         `delivery.register_stacks` is on and no PR in the chain is a draft or shares a base \
         with another; otherwise run `gh stack init --base main <branches…> && gh stack \
         submit` yourself. After theirs merges, run `gh stack rebase --upstack` on your \
         branch and push only your branch with `git push --force-with-lease` (or \
         `git rebase --onto origin/main {}` before a fetch prunes \
         `origin/{branch}`).",
        what(&base),
        shell_word(&format!("origin/{branch}"))
    );
    if base.open_pr.is_none() {
        s.push_str(&format!(
            " If `origin/{branch}` does not exist yet, ask its holder to push it (task_post)."
        ));
    }
    if !with.is_empty() {
        let others: Vec<String> = with
            .iter()
            .map(|(c, b)| format!("`{b}` ({})", what(c)))
            .collect();
        s.push_str(&format!(" Also overlapping: {}.", others.join(", ")));
    }
    s.push_str(" Never merge their PR yourself; reservations warn, they never block.");
    Some(s)
}
