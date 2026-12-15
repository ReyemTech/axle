//! Stack upkeep the projector does around a snapshot, before it writes the PR row (it needs
//! the row's previous head and base): the restack note after a parent was force-pushed, and
//! the note when the forge retargeted a stacked PR itself after its parent merged. Also the
//! restack guidance both notes and the `stack_retarget` effect give, from the merge method
//! of the merged parent chain.

use std::collections::HashSet;

use super::model::{CrState, MergeMethod, PrSnapshot};
use crate::domain::PrState;
use crate::store::InFlight;

/// The open PRs stacked directly on `parent` (based on its head branch `parent_ref`) in
/// `rows`. Only these are told when the parent is force-pushed; a PR stacked on one of them
/// is told once that one is pushed again, so the stack restacks bottom up and each owner
/// pushes only its own branch.
pub fn stack_children<'a>(
    rows: &'a [InFlight],
    parent: &InFlight,
    parent_ref: &str,
) -> Vec<&'a InFlight> {
    rows.iter()
        .filter(|row| {
            row.pr.url != parent.pr.url
                && row.pr.repo == parent.pr.repo
                && row.pr.state == PrState::Open
                && row.pr.base_ref.as_deref() == Some(parent_ref)
        })
        .collect()
}

/// Whether `row`'s task has an owner, or a PR stacked on it (within `depth` levels) has
/// one: someone who can carry an ownerless branch when its parent is restacked.
pub fn reaches_owner(rows: &[InFlight], row: &InFlight, depth: usize) -> bool {
    row.task.owner_session_id.is_some()
        || row.task.owner_agent_id.is_some()
        || (depth > 0
            && row.pr.head_ref.as_deref().is_some_and(|head_ref| {
                stack_children(rows, row, head_ref)
                    .into_iter()
                    .any(|c| reaches_owner(rows, c, depth - 1))
            }))
}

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

/// The `gh stack` restack command for a notified agent: check out `checkout` (its own PR
/// URL or branch), rebase from that branch to the top (`--upstack` starts at the checked-out
/// branch, so the parent below it is never rewritten), and push only `branches` with
/// `--force-with-lease` (never `gh stack push`, which pushes every branch in the stack,
/// the parent's included). `--upstack` may also rebase branches above the last of
/// `branches` in that clone; the command says to leave those unpushed, since their owners
/// get their own restack note once the pushed branch moves. Every argument is one shell
/// word ([`shell_word`]); callers defuse the result.
pub fn restack_command(checkout: &str, branches: &[&str]) -> String {
    let branches = if branches.is_empty() {
        vec!["<your-branch>".to_string()]
    } else {
        branches.iter().map(|b| shell_word(b)).collect()
    };
    format!(
        "`gh stack checkout {} && gh stack rebase --upstack && git push --force-with-lease origin {}` \
         (push only the branches named here: a branch above them that the rebase also moved \
         in this clone belongs to its own task, whose owner restacks it)",
        shell_word(checkout),
        branches.join(" ")
    )
}

/// The merged chain from `parent` (merged) down to the branch it all landed on: each next
/// one is the merged PR whose source branch the previous one targeted.
pub fn merged_chain<'a>(all: &'a [PrSnapshot], parent: &'a PrSnapshot) -> Vec<&'a PrSnapshot> {
    let mut chain = vec![parent];
    let mut seen = HashSet::from([parent.change.source_branch.clone()]);
    let mut base = parent.change.target_branch.clone();
    while let Some(next) = all.iter().find(|p| {
        p.change.state == CrState::Merged
            && p.change.source_branch == base
            && seen.insert(p.change.source_branch.clone())
    }) {
        chain.push(next);
        base.clone_from(&next.change.target_branch);
    }
    chain
}

/// What a stacked PR's owner should do once its merged parent chain landed on `base`: no
/// rebase when every parent was merged with a merge commit; otherwise restack onto `base`
/// from the immediate parent's head (named as squash- or rebase-merged when the forge said
/// so for one of them).
pub fn restack_guidance(
    chain: &[&PrSnapshot],
    base: &str,
    child_url: &str,
    child_ref: Option<&str>,
) -> String {
    let base = base.replace('`', "");
    let gh = restack_command(child_url, &child_ref.into_iter().collect::<Vec<_>>());
    let Some(immediate) = chain.first() else {
        return format!("Restack onto `origin/{base}` with {gh}.");
    };
    let methods: Vec<Option<MergeMethod>> = chain
        .iter()
        .map(|p| {
            p.change
                .merge_commit_sha
                .as_ref()
                .and(p.change.merge_method)
        })
        .collect();
    let verified = methods.iter().all(Option::is_some);
    if verified && methods.iter().all(|m| *m == Some(MergeMethod::MergeCommit)) {
        return "The parent chain was merged with merge commits; no rebase is needed.".into();
    }
    let lead = if verified {
        "At least one parent in the merged chain was squash- or rebase-merged. Restack "
    } else {
        "Restack "
    };
    format!(
        "{lead}onto `origin/{base}` with {gh}, or `git rebase --onto {} {}`.",
        shell_word(&format!("origin/{base}")),
        shell_word(&immediate.change.head_sha)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delivery::engine::review::tests::snapshot;

    fn merged(n: i64, source: &str, target: &str, m: Option<MergeMethod>) -> PrSnapshot {
        let mut s = snapshot(&format!("head{n}"));
        s.change.number = n;
        s.change.source_branch = source.into();
        s.change.target_branch = target.into();
        s.change.state = CrState::Merged;
        s.change.merge_commit_sha = Some(format!("m{n}"));
        s.change.merge_method = m;
        s
    }

    #[test]
    fn guidance_names_merge_commits_or_squash() {
        let a = merged(1, "a", "b", Some(MergeMethod::MergeCommit));
        let b = merged(2, "b", "main", Some(MergeMethod::MergeCommit));
        let all = vec![a.clone(), b.clone()];
        let chain = merged_chain(&all, &all[0]);
        assert_eq!(chain.len(), 2);
        assert!(
            restack_guidance(
                &chain,
                "main",
                "https://github.com/o/r/pull/9",
                Some("feat/c")
            )
            .contains("no rebase is needed")
        );
        let c = merged(2, "b", "main", Some(MergeMethod::Linear));
        let all = vec![a.clone(), c];
        let chain = merged_chain(&all, &all[0]);
        let g = restack_guidance(
            &chain,
            "main",
            "https://github.com/o/r/pull/9",
            Some("feat/c"),
        );
        assert!(g.starts_with("At least one parent"), "{g}");
        assert!(g.contains("git rebase --onto origin/main head1`"), "{g}");
        assert!(g.contains(
                "`gh stack checkout https://github.com/o/r/pull/9 && gh stack rebase --upstack && git push --force-with-lease origin feat/c`"
            ), "{g}");
        let d = merged(2, "b", "main", None);
        let all = vec![a, d];
        let chain = merged_chain(&all, &all[0]);
        assert!(
            restack_guidance(
                &chain,
                "main",
                "https://github.com/o/r/pull/9",
                Some("feat/c")
            )
            .starts_with("Restack onto `origin/main`")
        );
    }

    #[test]
    fn restack_commands_quote_branch_names_and_push_only_named_branches() {
        assert_eq!(shell_word("feat/axl-1-x"), "feat/axl-1-x");
        assert_eq!(
            shell_word("https://github.com/o/r/pull/9"),
            "https://github.com/o/r/pull/9"
        );
        assert_eq!(shell_word("<your-branch>"), "<your-branch>");
        assert_eq!(shell_word("feat/$(touch x);y"), "'feat/$(touch x);y'");
        assert_eq!(
            shell_word("<$(touch${IFS}/tmp/pwn)>"),
            "'<$(touch${IFS}/tmp/pwn)>'"
        );
        assert_eq!(shell_word("feat/a`x'y"), r"$'feat/a\x60x\'y'");
        assert_eq!(shell_word("it's"), r"'it'\''s'");
        let c = restack_command("feat/a;rm", &["feat/a;rm", "feat/b"]);
        assert!(
            c.starts_with(
                "`gh stack checkout 'feat/a;rm' && gh stack rebase --upstack && \
                 git push --force-with-lease origin 'feat/a;rm' feat/b`"
            ),
            "{c}"
        );
        assert!(!c.contains("gh stack push"), "{c}");
    }
}
