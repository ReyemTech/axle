//! Stack upkeep the projector does around a snapshot, before it writes the PR row (it needs
//! the row's previous head and base): the restack note after a parent was force-pushed, and
//! the note when the forge retargeted a stacked PR itself after its parent merged. Also the
//! restack guidance both notes and the `stack_retarget` effect give, from the merge method
//! of the merged parent chain.

use std::collections::HashSet;

use super::model::{CrState, MergeMethod, PrSnapshot};
use crate::domain::PrState;
use crate::service::delivery::github::RestackMarker;
use crate::store::InFlight;

/// The open PRs stacked on `parent` (on its head branch `parent_ref`), and theirs, in
/// `rows`.
pub fn stack_descendants<'a>(
    rows: &'a [InFlight],
    parent: &InFlight,
    parent_ref: &str,
) -> Vec<&'a InFlight> {
    let mut descendants = Vec::new();
    let mut seen_refs = HashSet::from([parent_ref.to_string()]);
    let mut seen_urls = HashSet::new();
    let mut bases = vec![parent_ref.to_string()];
    while let Some(base) = bases.pop() {
        if !seen_refs.insert(base.clone()) && base != parent_ref {
            continue;
        }
        for child in rows.iter().filter(|row| {
            row.pr.url != parent.pr.url
                && row.pr.repo == parent.pr.repo
                && row.pr.state == PrState::Open
                && row.pr.base_ref.as_deref() == Some(base.as_str())
        }) {
            if !seen_urls.insert(child.pr.url.clone()) {
                continue;
            }
            descendants.push(child);
            if let Some(head_ref) = child.pr.head_ref.as_deref()
                && !seen_refs.contains(head_ref)
            {
                bases.push(head_ref.to_string());
            }
        }
    }
    descendants
}

/// The PR numbers from `parent` down to `leaf`.
pub fn stack_chain(
    rows: &[InFlight],
    parent: &InFlight,
    parent_ref: &str,
    leaf: &InFlight,
) -> Vec<i64> {
    let mut chain = parent.pr.number.into_iter().collect::<Vec<_>>();
    let Some(leaf_number) = leaf.pr.number else {
        return chain;
    };
    let mut path = Vec::new();
    let mut current = leaf;
    let mut seen = HashSet::new();
    loop {
        let Some(base_ref) = current.pr.base_ref.as_deref() else {
            return chain;
        };
        path.push(current);
        if base_ref == parent_ref {
            break;
        }
        if !seen.insert(base_ref.to_string()) {
            return chain;
        }
        let Some(next) = rows.iter().find(|row| {
            row.pr.url != current.pr.url
                && row.pr.repo == parent.pr.repo
                && row.pr.state == PrState::Open
                && row.pr.head_ref.as_deref() == Some(base_ref)
        }) else {
            return chain;
        };
        current = next;
    }
    path.reverse();
    chain.extend(path.iter().filter_map(|row| row.pr.number));
    if chain.last() != Some(&leaf_number) {
        chain.push(leaf_number);
    }
    chain
}

/// The head branches of `chain` above the rewritten parent (`chain[0]`), from its
/// immediate child up to the leaf: the branches the leaf's owner restacks and pushes.
pub fn chain_branches(rows: &[InFlight], parent: &InFlight, chain: &[i64]) -> Vec<String> {
    chain
        .iter()
        .skip(1)
        .filter_map(|number| {
            rows.iter()
                .find(|row| {
                    row.pr.repo == parent.pr.repo
                        && row.pr.state == PrState::Open
                        && row.pr.number == Some(*number)
                })
                .and_then(|row| row.pr.head_ref.clone())
        })
        .collect()
}

/// The leaves among `children` (no other child is stacked on them).
pub fn leaves<'a>(children: &[&'a InFlight]) -> Vec<&'a InFlight> {
    children
        .iter()
        .copied()
        .filter(|child| {
            !children.iter().any(|candidate| {
                candidate.pr.url != child.pr.url
                    && child
                        .pr
                        .head_ref
                        .as_deref()
                        .is_some_and(|head_ref| candidate.pr.base_ref.as_deref() == Some(head_ref))
            })
        })
        .collect()
}

/// The restack markers of the children of `chain` (`chain[0]` is the rewritten parent).
pub(crate) fn markers(
    rows: &[InFlight],
    children: &[&InFlight],
    chain: &[i64],
    rewritten: (i64, &str),
    new_tips: &dyn Fn(i64) -> Option<String>,
) -> Vec<RestackMarker> {
    let covered: HashSet<i64> = chain.iter().skip(1).copied().collect();
    children
        .iter()
        .filter(|child| child.pr.number.is_some_and(|n| covered.contains(&n)))
        .filter_map(|child| {
            let child_number = child.pr.number?;
            let immediate = rows.iter().find(|c| {
                c.pr.repo == child.pr.repo
                    && c.pr.state == PrState::Open
                    && c.pr.head_ref.as_deref() == child.pr.base_ref.as_deref()
            })?;
            let parent_number = immediate.pr.number?;
            let old_tip = immediate.pr.head_sha.clone()?;
            Some(RestackMarker {
                task_id: child.task.id,
                child_number,
                parent_number,
                parent_ref: immediate.pr.head_ref.clone()?,
                new_parent_tip: new_tips(parent_number).unwrap_or_else(|| old_tip.clone()),
                old_parent_tip: old_tip,
                rewrite_parent_number: rewritten.0,
                rewrite_parent_tip: rewritten.1.to_string(),
            })
        })
        .collect()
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
