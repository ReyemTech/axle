//! `stack_register`: an open PR whose base is another open PR's head branch, in a chain of
//! open PRs down to the default branch, is registered as a GitHub stack (spec
//! `docs/superpowers/specs/2026-12-13-engine-stacks-design.md`, phase 2).
//!
//! The rule reads the stack views the observer stored on the PR and on its parents
//! (`PrSnapshot::stack`) and never acts on one it has not read:
//!
//! 1. The parent is the top of an open stack the PR is not in: **add** the PR (and any
//!    parents above that stack's top) to it.
//! 2. No PR of the chain is in an open stack: **create** one, bottom to top, the PR on top.
//! 3. The PR is in an open stack right above its parent: satisfied.
//! 4. The PR is in an open stack but not right above its parent (it was retargeted, or is in
//!    another stack): **unstack** that stack first; a later pass then adds or creates.
//! 5. Siblings (two or more open PRs on the parent's branch) cannot share a linear stack:
//!    skipped until a coordinator orders them (`stack_order`, whose ordering task the skip
//!    names once it is asked).
//!
//! With `delivery.register_stacks` off it skips. Without a write credential it tells the
//! owner the `gh stack` commands instead. A PR whose parent merged and that GitHub (or
//! `stack_retarget`) moved onto the default branch has no open parent: it is left alone, and
//! a stack holding its merged parent stays as it is.

use super::{Action, ActionKind, Decision, RuleContext, RuleId, open_skip, pr_label};
use crate::delivery::engine::model::{CrState, PrSnapshot, StackMembership};
use crate::store::EngineMark;

pub struct StackRegister;

/// The open stack `s` is in, when its view was read and shows one.
fn open_membership(s: &PrSnapshot) -> Option<&StackMembership> {
    s.stack.as_ref()?.membership.as_ref().filter(|m| m.open)
}

fn list(prs: &[i64]) -> String {
    prs.iter()
        .map(|n| n.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// What a key carries of the stack state a decision was based on: when the membership the
/// PR's stack view shows was first read (`StackView::since`, ms). While the stack stays as
/// it is, every pass keeps the key (one note, one send, its retry policy); once it changes
/// (registered, then dissolved), the new state has a new key, so a chain can be registered,
/// added or unstacked again.
fn observed(s: &PrSnapshot) -> i64 {
    s.stack
        .as_ref()
        .map_or(0, |v| (v.since().unix_timestamp_nanos() / 1_000_000) as i64)
}

/// The skip for siblings on `branch`: `member` and the other open PRs targeting it, naming
/// the ordering task `stack_order` asked for that set, when there is one.
fn siblings_on(ctx: &RuleContext, branch: &str, member: i64) -> Option<String> {
    let mut on: Vec<i64> = ctx
        .siblings
        .iter()
        .filter(|p| p.change.target_branch == branch && p.change.number != member)
        .map(|p| p.change.number)
        .collect();
    if on.is_empty() {
        return None;
    }
    let unlinked: Vec<i64> = on
        .iter()
        .copied()
        .filter(|n| ctx.unlinked_siblings.contains(n))
        .collect();
    on.push(member);
    on.sort_unstable();
    on.dedup();
    if !unlinked.is_empty() {
        return Some(format!(
            "siblings {} on {branch}: {} not linked to a task, so Axle does not order them; \
             the owner decides",
            hashes(&on),
            if unlinked.len() == 1 {
                format!("#{} is", unlinked[0])
            } else {
                format!("{} are", hashes(&unlinked))
            }
        ));
    }
    let task = ctx
        .stack_order
        .sets
        .iter()
        .filter(|x| x.branch() == branch && x.numbers() == on)
        .find_map(|x| x.ask.as_ref())
        .map(|a| format!(" (ordering task {})", a.task))
        .unwrap_or_default();
    Some(format!(
        "siblings {} on {branch}: waiting for the order{task}",
        hashes(&on)
    ))
}

fn hashes(prs: &[i64]) -> String {
    prs.iter()
        .map(|n| format!("#{n}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The `gh stack` commands that register `branches` (bottom to top) on `trunk`, after
/// unstacking `unstack` first when given.
pub fn stack_command(trunk: &str, branches: &[&str], unstack: Option<i64>) -> String {
    let init = format!(
        "gh stack init --base {trunk} {} && gh stack submit",
        branches.join(" ")
    );
    match unstack {
        Some(n) => format!("gh stack unstack {n} && {init}"),
        None => init,
    }
}

/// What a decision on `s` adds when its direct base PR (`ctx.parents[0]`, on the branch `s`
/// targets) was found by its head branch alone, linked to no task; or, with no direct base,
/// why open PRs no task links on that branch were not taken (`ctx.unread_bases`).
pub(super) fn unlinked_base(s: &PrSnapshot, ctx: &RuleContext) -> Option<String> {
    match ctx
        .parents
        .first()
        .filter(|p| p.change.source_branch == s.change.target_branch)
    {
        Some(p) => ctx
            .unlinked_parents
            .contains(&p.change.number)
            .then(|| format!("base is #{} (not linked to a task)", p.change.number)),
        None => (!ctx.unread_bases.is_empty()).then(|| ctx.unread_bases.join("; ")),
    }
}

/// `d` with `note` after its reason, when there is one.
pub(super) fn noting(mut d: Decision, note: Option<String>) -> Decision {
    if let Some(note) = note {
        let reason = match &mut d {
            Decision::Act(a) => &mut a.reason,
            Decision::Skip { reason, .. } | Decision::Satisfied { reason, .. } => reason,
        };
        reason.push_str("; ");
        reason.push_str(&note);
    }
    d
}

pub fn rule(s: &PrSnapshot, ctx: &RuleContext) -> Decision {
    noting(register(s, ctx), unlinked_base(s, ctx))
}

fn register(s: &PrSnapshot, ctx: &RuleContext) -> Decision {
    let skip = |reason: String| Decision::skip(RuleId::STACK_REGISTER, reason);
    if let Some(reason) = open_skip(s, ctx) {
        return skip(reason);
    }
    if !ctx.register_stacks {
        return skip("delivery.register_stacks is off".into());
    }
    if s.change.draft {
        return skip("PR is a draft".into());
    }
    if s.stack.is_none() {
        return skip("stack membership not read yet".into());
    }
    let number = s.change.number;
    let target = s.change.target_branch.as_str();
    let Some(parent) = ctx
        .parents
        .first()
        .filter(|p| p.change.source_branch == target && p.change.state == CrState::Open)
    else {
        return no_open_parent(s, ctx);
    };
    // Siblings: other open PRs on the parent's branch.
    if let Some(reason) = siblings_on(ctx, target, number) {
        return skip(reason);
    }
    // The chain of open parents down to the default branch, bottom first.
    let Some(default) = s.change.default_branch.as_deref() else {
        return skip("the default branch is not known".into());
    };
    let mut chain: Vec<&PrSnapshot> = Vec::new();
    let mut branch = target;
    let mut reached = false;
    for p in ctx.parents {
        if p.change.source_branch != branch || p.change.state != CrState::Open {
            break;
        }
        chain.push(p);
        branch = p.change.target_branch.as_str();
        if branch == default {
            reached = true;
            break;
        }
    }
    if !reached {
        return skip(format!(
            "the chain below parent PR #{} does not reach `{default}` through open linked PRs",
            parent.change.number
        ));
    }
    // A draft parent is not registered either.
    if let Some(p) = chain.iter().find(|p| p.change.draft) {
        return skip(format!("parent PR #{} is a draft", p.change.number));
    }
    // Siblings on any branch of the chain below: a linear stack cannot hold them either.
    for c in &chain {
        let b = c.change.target_branch.as_str();
        if b == default {
            continue;
        }
        if let Some(reason) = siblings_on(ctx, b, c.change.number) {
            return skip(reason);
        }
    }
    chain.reverse();
    if let Some(p) = chain.iter().find(|p| p.stack.is_none()) {
        return skip(format!(
            "stack membership of PR #{} not read yet",
            p.change.number
        ));
    }
    let p = parent.change.number;
    let label = pr_label(s);
    let numbers: Vec<i64> = chain.iter().map(|c| c.change.number).collect();
    // 3 and 4: the PR is in an open stack already.
    if let Some(m) = open_membership(s) {
        let at = m.position.saturating_sub(1);
        if at > 0 && m.members.get(at - 1) == Some(&p) {
            return Decision::satisfied(
                RuleId::STACK_REGISTER,
                format!(
                    "PR #{number} is in stack #{} right above its parent PR #{p}",
                    m.number
                ),
            );
        }
        let why = format!(
            "PR #{number} is in stack #{} but not right above its parent PR #{p}: unstack it \
             first",
            m.number
        );
        let key = format!(
            "stack_register:{label}:unstack:{}:{}",
            m.number,
            observed(s)
        );
        let mut branches: Vec<&str> = chain
            .iter()
            .map(|c| c.change.source_branch.as_str())
            .collect();
        branches.push(s.change.source_branch.as_str());
        return act(
            ctx,
            key,
            why,
            ActionKind::Unstack {
                stack: m.number,
                members: m.members.clone(),
            },
            stack_command(default, &branches, Some(m.number)),
        );
    }
    // 1 and 2: the highest member of the chain that is in an open stack.
    let mut prs: Vec<i64> = numbers.clone();
    prs.push(number);
    let mut branches: Vec<&str> = chain
        .iter()
        .map(|c| c.change.source_branch.as_str())
        .collect();
    branches.push(s.change.source_branch.as_str());
    let command = stack_command(default, &branches, None);
    let Some(k) = chain.iter().rposition(|c| open_membership(c).is_some()) else {
        let key = format!(
            "stack_register:{label}:create:{}:{}",
            list(&prs),
            observed(s)
        );
        return act(
            ctx,
            key,
            format!("register PRs {} as a stack on `{default}`", hashes(&prs)),
            ActionKind::CreateStack { prs },
            command,
        );
    };
    let m = open_membership(chain[k]).expect("found above");
    let top = chain[k].change.number;
    if m.members.last() != Some(&top) {
        let above = m
            .members
            .iter()
            .skip_while(|n| **n != top)
            .nth(1)
            .copied()
            .unwrap_or_default();
        return skip(format!(
            "stack #{} has PR #{above} above PR #{top}: not changing a stack another PR is on",
            m.number
        ));
    }
    // The chain members in that stack must be its top, contiguous and in order.
    let in_m: Vec<i64> = numbers[..=k]
        .iter()
        .copied()
        .filter(|n| m.members.contains(n))
        .collect();
    let contiguous = in_m.as_slice() == &numbers[k + 1 - in_m.len()..=k];
    if !contiguous || !m.members.ends_with(&in_m) {
        return skip(format!(
            "stack #{} does not match the chain {}: the owner decides",
            m.number,
            hashes(&prs)
        ));
    }
    let new: Vec<i64> = prs[k + 1..].to_vec();
    let key = format!(
        "stack_register:{label}:add:{}:{}:{}",
        m.number,
        list(&new),
        observed(chain[k])
    );
    act(
        ctx,
        key,
        format!(
            "add PRs {} on top of stack #{} (top PR #{top})",
            hashes(&new),
            m.number
        ),
        ActionKind::AddToStack {
            stack: m.number,
            parent: top,
            prs: new,
        },
        command,
    )
}

/// The write itself with a write credential, else the command note under the same key.
fn act(ctx: &RuleContext, key: String, why: String, kind: ActionKind, command: String) -> Decision {
    // The note has a key of its own: a note sent without a credential never stands for the
    // write, which a credential added later still sends.
    let (kind, reason, key) = if ctx.can_write {
        (kind, why, key)
    } else {
        (
            ActionKind::NoteStackCommand { command },
            format!("{why}; no write credential: tell the owner the gh stack commands"),
            format!("{key}:note"),
        )
    };
    Decision::Act(Action {
        rule: RuleId::STACK_REGISTER,
        idempotency_key: key,
        reason,
        kind,
    })
}

/// A PR with no open parent: in an open stack whose member below it is an open PR it is no
/// longer based on (its base changed while the parent stayed open), the stack is unstacked;
/// anything else is left alone (a merged parent stays in its stack).
fn no_open_parent(s: &PrSnapshot, ctx: &RuleContext) -> Decision {
    let number = s.change.number;
    let target = s.change.target_branch.as_str();
    if let Some(m) = open_membership(s)
        && m.position > 1
    {
        let below = m.members[m.position - 2];
        // The PR below, from the stack's own members (any task), then the task's PRs and
        // the parents.
        let known = ctx
            .stack_members
            .iter()
            .chain(
                ctx.stack
                    .iter()
                    .filter(|x| x.repo.eq_ignore_ascii_case(&s.repo.path))
                    .filter_map(|x| x.snapshot.as_ref()),
            )
            .chain(ctx.parents)
            .find(|p| p.change.number == below);
        if let Some(b) = known
            && b.change.state == CrState::Open
            && b.change.source_branch != target
        {
            let key = format!(
                "stack_register:{}:unstack:{}:{}",
                pr_label(s),
                m.number,
                observed(s)
            );
            let why = format!(
                "PR #{number} now targets `{target}`, not the branch of PR #{below} below it in \
                 stack #{}: unstack it",
                m.number
            );
            let command = format!("gh stack unstack {}", m.number);
            return act(
                ctx,
                key,
                why,
                ActionKind::Unstack {
                    stack: m.number,
                    members: m.members.clone(),
                },
                command,
            );
        }
    }
    Decision::skip(
        RuleId::STACK_REGISTER,
        format!("PR targets `{target}`, which is no open linked PR's branch: not stacked"),
    )
}

impl crate::delivery::engine::registry::Rule for StackRegister {
    fn id(&self) -> &'static str {
        RuleId::STACK_REGISTER.as_str()
    }

    fn label(&self) -> &'static str {
        "Stack register"
    }

    fn needs(&self) -> crate::delivery::engine::model::FieldSet {
        use crate::delivery::engine::model::SnapField::*;
        crate::delivery::engine::model::FieldSet::of(&[State, Draft, Head, Base, Stack])
    }

    fn decide(
        &self,
        s: &PrSnapshot,
        _marks: &[EngineMark],
        ctx: &RuleContext,
        _now: time::OffsetDateTime,
    ) -> Decision {
        rule(s, ctx)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::delivery::engine::decide::tests::ctx;
    use crate::delivery::engine::decide::{StackMember, stack_retarget};
    use crate::delivery::engine::model::StackView;
    use crate::delivery::engine::review::tests::snapshot;
    use crate::domain::TaskStatus;

    /// An open PR `number` from `source` into `target`, its stack view read: in `stack`
    /// (`(number, members)`, open) or in none.
    pub(crate) fn pr(
        number: i64,
        source: &str,
        target: &str,
        stack: Option<(i64, &[i64])>,
    ) -> PrSnapshot {
        let mut s = snapshot(&format!("{number:0>9}"));
        s.change.number = number;
        s.change.source_branch = source.into();
        s.change.target_branch = target.into();
        s.change.default_branch = Some("main".into());
        s.stack = Some(StackView {
            read_at: s.taken_at,
            since: None,
            membership: stack.map(|(n, members)| StackMembership {
                number: n,
                position: members.iter().position(|m| *m == number).unwrap() + 1,
                size: members.len(),
                open: true,
                members: members.to_vec(),
            }),
        });
        s
    }

    fn on<'a>(parents: &'a [PrSnapshot]) -> RuleContext<'a> {
        RuleContext {
            parents,
            ..ctx(TaskStatus::Claimed)
        }
    }

    fn acted(d: Decision) -> Action {
        match d {
            Decision::Act(a) => a,
            d => panic!("expected an action, got {d:?}"),
        }
    }

    #[test]
    fn an_unlinked_base_is_named() {
        // main <- #3 (feat/a, linked to no task) <- #8 (feat/c)
        let parents = [pr(3, "feat/a", "main", None)];
        let c = RuleContext {
            unlinked_parents: &[3],
            ..on(&parents)
        };
        let a = acted(rule(&pr(8, "feat/c", "feat/a", None), &c));
        assert_eq!(a.kind, ActionKind::CreateStack { prs: vec![3, 8] });
        assert_eq!(
            a.reason,
            "register PRs #3, #8 as a stack on `main`; base is #3 (not linked to a task)"
        );
        // The same key as for a linked base: only the reason says it.
        assert_eq!(
            a.idempotency_key,
            acted(rule(&pr(8, "feat/c", "feat/a", None), &on(&parents))).idempotency_key
        );
        // A skip names it too.
        let mut draft = pr(8, "feat/c", "feat/a", None);
        draft.change.draft = true;
        assert_eq!(
            rule(&draft, &c).reason(),
            "PR is a draft; base is #3 (not linked to a task)"
        );
        // An unlinked grandparent is not the base: nothing to name.
        let parents = [
            pr(5, "feat/b", "feat/a", None),
            pr(3, "feat/a", "main", None),
        ];
        let c = RuleContext {
            unlinked_parents: &[3],
            ..on(&parents)
        };
        let a = acted(rule(&pr(8, "feat/c", "feat/b", None), &c));
        assert_eq!(a.reason, "register PRs #3, #5, #8 as a stack on `main`");
    }

    #[test]
    fn creates_the_chain_when_nothing_is_stacked() {
        // main <- #3 (feat/a) <- #5 (feat/b) <- #8 (feat/c)
        let parents = [
            pr(5, "feat/b", "feat/a", None),
            pr(3, "feat/a", "main", None),
        ];
        let a = acted(rule(&pr(8, "feat/c", "feat/b", None), &on(&parents)));
        assert_eq!(a.kind, ActionKind::CreateStack { prs: vec![3, 5, 8] });
        let at = observed(&pr(8, "feat/c", "feat/b", None));
        assert_eq!(
            a.idempotency_key,
            format!("stack_register:github.com/acme/web#8:create:3,5,8:{at}")
        );
        assert!(a.kind.forge_write() && a.kind.needs_open_pr());
    }

    #[test]
    fn adds_on_top_of_the_parents_stack() {
        let parents = [
            pr(5, "feat/b", "feat/a", Some((40, &[3, 5]))),
            pr(3, "feat/a", "main", Some((40, &[3, 5]))),
        ];
        let a = acted(rule(&pr(8, "feat/c", "feat/b", None), &on(&parents)));
        assert_eq!(
            a.kind,
            ActionKind::AddToStack {
                stack: 40,
                parent: 5,
                prs: vec![8]
            }
        );
        let at = observed(&parents[0]);
        assert_eq!(
            a.idempotency_key,
            format!("stack_register:github.com/acme/web#8:add:40:8:{at}")
        );
        // A stack whose top is lower in the chain: the unstacked parents go on with the PR.
        let parents = [
            pr(5, "feat/b", "feat/a", None),
            pr(3, "feat/a", "main", Some((40, &[3]))),
        ];
        let a = acted(rule(&pr(8, "feat/c", "feat/b", None), &on(&parents)));
        assert_eq!(
            a.kind,
            ActionKind::AddToStack {
                stack: 40,
                parent: 3,
                prs: vec![5, 8]
            }
        );
    }

    #[test]
    fn right_above_the_parent_is_satisfied() {
        let parents = [pr(5, "feat/b", "main", Some((40, &[5, 8])))];
        let d = rule(
            &pr(8, "feat/c", "feat/b", Some((40, &[5, 8]))),
            &on(&parents),
        );
        assert_eq!(
            d,
            Decision::satisfied(
                RuleId::STACK_REGISTER,
                "PR #8 is in stack #40 right above its parent PR #5"
            )
        );
    }

    #[test]
    fn moved_away_unstacks_first() {
        // #8 sits in another stack (#41) while its parent #5 is in none.
        let parents = [pr(5, "feat/b", "main", None)];
        let a = acted(rule(
            &pr(8, "feat/c", "feat/b", Some((41, &[2, 8]))),
            &on(&parents),
        ));
        assert_eq!(
            a.kind,
            ActionKind::Unstack {
                stack: 41,
                members: vec![2, 8]
            }
        );
        let at = observed(&pr(8, "feat/c", "feat/b", Some((41, &[2, 8]))));
        assert_eq!(
            a.idempotency_key,
            format!("stack_register:github.com/acme/web#8:unstack:41:{at}")
        );
        // Its base changed to main while the PR below it in the stack stays open.
        let below = pr(5, "feat/b", "main", Some((40, &[5, 8])));
        let stack = [StackMember {
            repo: "acme/web".into(),
            number: 5,
            parents: vec![],
            snapshot: Some(below),
            marks: vec![],
        }];
        let c = RuleContext {
            stack: &stack,
            ..ctx(TaskStatus::Claimed)
        };
        let a = acted(rule(&pr(8, "feat/c", "main", Some((40, &[5, 8]))), &c));
        assert_eq!(
            a.kind,
            ActionKind::Unstack {
                stack: 40,
                members: vec![5, 8]
            }
        );
    }

    #[test]
    fn siblings_wait_for_the_order() {
        let parents = [pr(5, "feat/b", "main", None)];
        let siblings = [pr(9, "feat/d", "feat/b", None)];
        let c = RuleContext {
            parents: &parents,
            siblings: &siblings,
            ..ctx(TaskStatus::Claimed)
        };
        let d = rule(&pr(8, "feat/c", "feat/b", None), &c);
        assert!(matches!(d, Decision::Skip { .. }), "{d:?}");
        assert_eq!(
            d.reason(),
            "siblings #8, #9 on feat/b: waiting for the order"
        );
    }

    #[test]
    fn unread_state_is_never_acted_on() {
        let parents = [pr(5, "feat/b", "main", None)];
        let mut child = pr(8, "feat/c", "feat/b", None);
        child.stack = None;
        assert_eq!(
            rule(&child, &on(&parents)).reason(),
            "stack membership not read yet"
        );
        let mut parent = pr(5, "feat/b", "main", None);
        parent.stack = None;
        let parents = [parent];
        assert_eq!(
            rule(&pr(8, "feat/c", "feat/b", None), &on(&parents)).reason(),
            "stack membership of PR #5 not read yet"
        );
    }

    #[test]
    fn off_draft_and_unstacked_prs_skip() {
        let parents = [pr(5, "feat/b", "main", None)];
        let off = RuleContext {
            register_stacks: false,
            ..on(&parents)
        };
        assert_eq!(
            rule(&pr(8, "feat/c", "feat/b", None), &off).reason(),
            "delivery.register_stacks is off"
        );
        let mut draft = pr(8, "feat/c", "feat/b", None);
        draft.change.draft = true;
        assert_eq!(rule(&draft, &on(&parents)).reason(), "PR is a draft");
        assert_eq!(
            rule(&pr(8, "feat/c", "main", None), &ctx(TaskStatus::Claimed)).reason(),
            "PR targets `main`, which is no open linked PR's branch: not stacked"
        );
        // A chain that does not reach the default branch (an unlinked grandparent).
        let parents = [pr(5, "feat/b", "feat/a", None)];
        assert!(
            rule(&pr(8, "feat/c", "feat/b", None), &on(&parents))
                .reason()
                .contains("does not reach `main`")
        );
        // A stack with another PR above the parent is not ours to change.
        let parents = [pr(5, "feat/b", "main", Some((40, &[5, 6])))];
        assert!(
            rule(&pr(8, "feat/c", "feat/b", None), &on(&parents))
                .reason()
                .contains("has PR #6 above PR #5")
        );
    }

    #[test]
    fn without_a_write_credential_it_names_the_commands() {
        let parents = [pr(5, "feat/b", "main", None)];
        let c = RuleContext {
            can_write: false,
            ..on(&parents)
        };
        let a = acted(rule(&pr(8, "feat/c", "feat/b", None), &c));
        assert_eq!(
            a.kind,
            ActionKind::NoteStackCommand {
                command: "gh stack init --base main feat/b feat/c && gh stack submit".into()
            }
        );
        assert!(
            a.idempotency_key
                .starts_with("stack_register:github.com/acme/web#8:create:5,8:")
                && a.idempotency_key.ends_with(":note"),
            "{}",
            a.idempotency_key
        );
        // With a credential added later, the write has another key than the note.
        let write = acted(rule(&pr(8, "feat/c", "feat/b", None), &on(&parents)));
        assert_eq!(format!("{}:note", write.idempotency_key), a.idempotency_key);
        assert!(a.reason.contains("no write credential"), "{}", a.reason);
        assert!(!a.kind.forge_write());
    }

    /// After a stacked parent merges and GitHub retargets the child onto main itself,
    /// `stack_retarget` is satisfied and `stack_register` leaves the stack (which keeps the
    /// merged parent) alone: neither acts.
    #[test]
    fn a_merged_parent_retargeted_by_github_is_left_alone() {
        let mut merged = pr(5, "feat/b", "main", Some((40, &[5, 8])));
        merged.change.state = CrState::Merged;
        merged
            .stack
            .as_mut()
            .unwrap()
            .membership
            .as_mut()
            .unwrap()
            .open = true;
        let child = pr(8, "feat/c", "main", Some((40, &[5, 8])));
        let stack = [
            StackMember {
                repo: "acme/web".into(),
                number: 5,
                parents: vec![],
                snapshot: Some(merged),
                marks: vec![],
            },
            StackMember {
                repo: "acme/web".into(),
                number: 8,
                parents: vec![],
                snapshot: Some(child.clone()),
                marks: vec![],
            },
        ];
        // No PR has `main` as its head: the child has no parents now.
        let c = RuleContext {
            stack: &stack,
            ..ctx(TaskStatus::Claimed)
        };
        let retarget = stack_retarget::rule(&child, &c);
        assert!(
            matches!(retarget, Decision::Satisfied { .. }),
            "{retarget:?}"
        );
        let register = rule(&child, &c);
        assert!(matches!(register, Decision::Skip { .. }), "{register:?}");
        // Before the retarget (the parent merged, the child still on its branch), the
        // register rule does not act either: the parent is not open.
        let before = pr(8, "feat/c", "feat/b", Some((40, &[5, 8])));
        let parents = [stack[0].snapshot.clone().unwrap()];
        let c = RuleContext {
            parents: &parents,
            ..c
        };
        assert!(matches!(rule(&before, &c), Decision::Skip { .. }));
        assert!(matches!(
            stack_retarget::rule(&before, &c),
            Decision::Act(_)
        ));
    }

    #[test]
    fn a_chain_deeper_than_five_parents_is_registered_whole() {
        // main <- #1 <- #2 <- … <- #7, decided for #8 on #7: seven parents.
        let parents: Vec<PrSnapshot> = (1..=7)
            .rev()
            .map(|n| {
                let target = if n == 1 {
                    "main".to_string()
                } else {
                    format!("b{}", n - 1)
                };
                pr(n, &format!("b{n}"), &target, None)
            })
            .collect();
        assert!(parents.len() > crate::delivery::engine::decide::MAX_PARENTS);
        let a = acted(rule(&pr(8, "b8", "b7", None), &on(&parents)));
        assert_eq!(
            a.kind,
            ActionKind::CreateStack {
                prs: (1..=8).collect()
            }
        );
    }

    /// Later reads of an unchanged stack keep the key (one note, one send); a registered
    /// chain that was later dissolved (the membership changed, a new `since`) gets a new one,
    /// so it is created again.
    #[test]
    fn keys_follow_the_observed_stack_state() {
        let parents = [pr(5, "feat/b", "main", None)];
        let child = pr(8, "feat/c", "feat/b", None);
        let first = acted(rule(&child, &on(&parents))).idempotency_key;
        // The same state read again an hour later: the same key.
        let reread = |s: &PrSnapshot| {
            let mut s = s.clone();
            let v = s.stack.as_mut().unwrap();
            v.since = Some(v.read_at);
            v.read_at += time::Duration::hours(1);
            s
        };
        let changed = |s: &PrSnapshot| {
            let mut s = s.clone();
            let v = s.stack.as_mut().unwrap();
            v.read_at += time::Duration::hours(2);
            v.since = Some(v.read_at);
            s
        };
        assert_eq!(
            first,
            acted(rule(&reread(&child), &on(&parents))).idempotency_key
        );
        // In no stack again after it was in one (a new `since`): a new key, created again.
        let again = acted(rule(&changed(&child), &on(&parents)));
        assert_eq!(again.kind, ActionKind::CreateStack { prs: vec![5, 8] });
        assert_ne!(again.idempotency_key, first);
        // The same for an unstack and an add: the stack state they read is in the key.
        let moved = pr(8, "feat/c", "feat/b", Some((41, &[2, 8])));
        let key = |c: &PrSnapshot, p: &[PrSnapshot]| acted(rule(c, &on(p))).idempotency_key;
        assert_eq!(key(&moved, &parents), key(&reread(&moved), &parents));
        assert_ne!(key(&moved, &parents), key(&changed(&moved), &parents));
        let stacked = [pr(5, "feat/b", "main", Some((40, &[5])))];
        let stacked_later = [changed(&stacked[0])];
        assert_eq!(key(&child, &stacked), key(&child, &[reread(&stacked[0])]));
        assert_ne!(key(&child, &stacked), key(&child, &stacked_later));
    }

    #[test]
    fn a_draft_parent_is_not_registered() {
        let mut draft = pr(5, "feat/b", "main", None);
        draft.change.draft = true;
        let parents = [draft];
        assert_eq!(
            rule(&pr(8, "feat/c", "feat/b", None), &on(&parents)).reason(),
            "parent PR #5 is a draft"
        );
    }

    /// A→main, B→A, D→A, C→B: deciding C sees B's sibling D, so it does not register
    /// [A, B, C] either.
    #[test]
    fn siblings_anywhere_in_the_chain_wait_for_the_order() {
        let parents = [
            pr(2, "feat/b", "feat/a", None),
            pr(1, "feat/a", "main", None),
        ];
        let siblings = [pr(4, "feat/d", "feat/a", None)];
        let c = RuleContext {
            parents: &parents,
            siblings: &siblings,
            ..ctx(TaskStatus::Claimed)
        };
        let d = rule(&pr(3, "feat/c", "feat/b", None), &c);
        assert!(matches!(d, Decision::Skip { .. }), "{d:?}");
        assert_eq!(
            d.reason(),
            "siblings #2, #4 on feat/a: waiting for the order"
        );
    }

    /// A child whose open parent belongs to another task: its base changed to the default
    /// branch, and the PR below it is found from the stack's members, not the task's PRs.
    #[test]
    fn a_former_parent_of_another_task_is_found_from_the_stack() {
        let below = pr(5, "feat/b", "main", Some((40, &[5, 8])));
        let members = [below];
        let c = RuleContext {
            stack_members: &members,
            ..ctx(TaskStatus::Claimed)
        };
        let a = acted(rule(&pr(8, "feat/c", "main", Some((40, &[5, 8]))), &c));
        assert_eq!(
            a.kind,
            ActionKind::Unstack {
                stack: 40,
                members: vec![5, 8]
            }
        );
        // Without the stack's members the former parent is unknown: left alone.
        assert!(matches!(
            rule(
                &pr(8, "feat/c", "main", Some((40, &[5, 8]))),
                &ctx(TaskStatus::Claimed)
            ),
            Decision::Skip { .. }
        ));
    }

    #[test]
    fn commands() {
        assert_eq!(
            stack_command("main", &["a", "b"], Some(4)),
            "gh stack unstack 4 && gh stack init --base main a b && gh stack submit"
        );
    }
}
