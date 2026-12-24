//! `release_stage` and `deploy_stage`: a merged task reaches Released once a GitHub release
//! (or tag, per the project's release source) contains its merge commit, and Deployed once a
//! successful GitHub deployment to the required environment does (the old poller's phase 3).
//! The observer reads the releases, deployments and compares into the merged PR's snapshot
//! (`PrSnapshot::delivery`), so these rules stay pure. A release is eligible when it is not a
//! draft or prerelease and its tag matches the project's tag pattern; the oldest eligible one
//! that contains the merge commit wins (call 8).

use super::{Action, ActionKind, Decision, RuleContext, RuleId, short};
use crate::delivery::engine::model::{
    CrState, DeployState, DeploymentSeen, PrSnapshot, ReleaseSeen,
};
use crate::delivery::signal::tag_matches;
use crate::domain::{DeliveryStage, DeploySource, ReleaseSource};
use crate::store::EngineMark;

pub struct ReleaseStage;
pub struct DeployStage;

/// The shared preconditions: the project has `stage`, the PR merged with a known merge
/// commit, and the task reached Merged. The merge commit, or the skip.
fn merged_commit(
    s: &PrSnapshot,
    ctx: &RuleContext,
    stage: DeliveryStage,
) -> Result<String, String> {
    if !ctx.delivery.has(stage) {
        return Err(format!("the project has no {} stage", stage.as_str()));
    }
    match s.change.state {
        CrState::Open => return Err("PR is open".into()),
        CrState::Closed => return Err("PR was closed without merging".into()),
        CrState::Merged => {}
    }
    if let Some(why) = super::auto_complete::waiting_for_prs(s, ctx) {
        return Err(why);
    }
    // The commit the observer compared (where the work landed on the default branch), else
    // the PR's own merge commit.
    let Some(sha) = s
        .delivery
        .as_ref()
        .and_then(|d| d.commit.clone())
        .or_else(|| s.change.merge_commit_sha.clone())
    else {
        return Err("the forge gave no merge commit for this PR".into());
    };
    if ctx
        .task
        .as_ref()
        .and_then(|t| t.stage)
        .is_none_or(|st| st < DeliveryStage::Merged)
    {
        // Without a Merged stage the declaration and stack checks are the
        // landing gate. Each member must have shipped, including earlier PRs
        // from the same repository (there is no recorded stack commit yet).
        if ctx.delivery.has(DeliveryStage::Merged)
            || ctx.task.as_ref().and_then(|t| t.expected_prs).is_none()
        {
            return Err("the task has not reached Merged".into());
        }
        super::auto_complete::landed_on_default(s, ctx.parents)?;
        if let Some(why) = super::auto_complete::sibling_not_landed(s, ctx.stack) {
            return Err(why);
        }
        if let Some(number) = super::stage_merged::open_sibling(s, ctx.stack) {
            return Err(format!("PR #{number} of the task's stack is still open"));
        }
    }
    Ok(sha)
}

/// For a task with PRs in several repositories: the first other PR of its stack (in any of
/// them, `s`'s own repository included) whose own release or deployment `shipped` does not
/// show yet, as a skip reason. A commit names a landing within its repository and the
/// observer compares each PR's own landing there, so the task moves only once every PR
/// shipped. A task in one repository waits for nothing here: its landing is the stack's
/// last one.
fn other_repo_waiting(
    s: &PrSnapshot,
    ctx: &RuleContext,
    what: &str,
    shipped: impl Fn(&PrSnapshot) -> bool,
) -> Option<String> {
    let same_repo = |m: &super::StackMember| m.repo.eq_ignore_ascii_case(&s.repo.path);
    if ctx.stack.iter().all(same_repo) && reached(ctx, DeliveryStage::Merged) {
        return None;
    }
    ctx.stack
        .iter()
        .filter(|m| !(same_repo(m) && m.number == s.change.number))
        .find_map(|m| match &m.snapshot {
            None => Some(format!("{}#{} has not been read yet", m.repo, m.number)),
            Some(p) if p.change.state == CrState::Closed => None,
            Some(p) if shipped(p) => None,
            Some(_) => Some(format!("{}#{} is not in a {what} yet", m.repo, m.number)),
        })
}

fn reached(ctx: &RuleContext, stage: DeliveryStage) -> bool {
    ctx.task
        .as_ref()
        .and_then(|t| t.stage)
        .is_some_and(|st| st >= stage)
}

pub fn release_rule(s: &PrSnapshot, ctx: &RuleContext) -> Decision {
    let id = RuleId::RELEASE_STAGE;
    let skip = |reason: String| Decision::skip(id, reason);
    if s.change.state == CrState::Closed && ctx.delivery.has(DeliveryStage::Released) {
        return super::stage_merged::closed(id, ctx, DeliveryStage::Released);
    }
    let sha = match merged_commit(s, ctx, DeliveryStage::Released) {
        Ok(sha) => sha,
        Err(why) => return skip(why),
    };
    if !matches!(
        ctx.delivery.release_source,
        ReleaseSource::GithubReleases | ReleaseSource::GithubTags
    ) {
        return skip(format!(
            "releases come from `{}`, not from GitHub",
            ctx.delivery.release_source.as_str()
        ));
    }
    // A failed read keeps what it read before the failure; only a found containment is
    // acted on, any other answer waits for a read that works.
    let unreadable = s
        .delivery
        .as_ref()
        .and_then(|d| d.releases_error.as_deref())
        .map(|class| format!("releases unreadable: {class}"));
    let Some(releases) = s.delivery.as_ref().and_then(|d| d.releases.as_ref()) else {
        return skip(
            unreadable.unwrap_or_else(|| "the releases have not been read for this PR yet".into()),
        );
    };
    let eligible: Vec<_> = releases
        .iter()
        .filter(|r| !r.draft && !r.prerelease)
        .filter(|r| tag_matches(ctx.delivery.tag_pattern.as_deref(), &r.tag))
        .collect();
    let found = eligible.iter().find(|r| r.contains == Some(true));
    let task = ctx.task.as_ref().map(|t| t.task_id).unwrap_or_default();
    let act = |r: &ReleaseSeen| Action {
        rule: id,
        idempotency_key: format!("release_stage:{task}@{}", r.id),
        reason: format!(
            "{} is the oldest release that contains merge commit {}: Released",
            r.tag,
            short(&sha)
        ),
        kind: ActionKind::AdvanceReleased {
            version: r.tag.clone(),
            release: r.id.clone(),
        },
    };
    // A released task that still waits for Deployed is recorded in every later release that
    // contains it (a deploy naming that version then moves it), whatever released it.
    let newest = eligible.iter().rev().find(|r| r.contains == Some(true));
    if let Some(r) = newest
        && reached(ctx, DeliveryStage::Released)
        && ctx.delivery.has(DeliveryStage::Deployed)
        && !reached(ctx, DeliveryStage::Deployed)
    {
        return Decision::Act(Action {
            rule: id,
            idempotency_key: format!("release_stage:{task}@{}", r.id),
            reason: format!(
                "the task is released and waits for Deployed; {} contains merge commit {}: \
                 record it in that version",
                r.tag,
                short(&sha)
            ),
            kind: ActionKind::AdvanceReleased {
                version: r.tag.clone(),
                release: r.id.clone(),
            },
        });
    }
    let waiting = other_repo_waiting(s, ctx, "release", |p| {
        p.delivery
            .as_ref()
            .and_then(|d| d.releases.as_ref())
            .is_some_and(|rs| {
                rs.iter().any(|r| {
                    !r.draft
                        && !r.prerelease
                        && tag_matches(ctx.delivery.tag_pattern.as_deref(), &r.tag)
                        && r.contains == Some(true)
                })
            })
    });
    match found {
        Some(_) if !reached(ctx, DeliveryStage::Released) && waiting.is_some() => {
            skip(waiting.unwrap_or_default())
        }
        Some(r) if reached(ctx, DeliveryStage::Released) => Decision::satisfied_replaying(
            id,
            format!(
                "task is already released; {} contains merge commit {}",
                r.tag,
                short(&sha)
            ),
            act(r),
        ),
        Some(r) => Decision::Act(act(r)),
        None if unreadable.is_some() => skip(unreadable.unwrap_or_default()),
        None => {
            let open = eligible.iter().filter(|r| r.contains.is_none()).count();
            if open > 0 {
                skip(format!(
                    "{open} eligible release(s) not compared with merge commit {} yet",
                    short(&sha)
                ))
            } else {
                skip(format!(
                    "no eligible release contains merge commit {} ({} checked)",
                    short(&sha),
                    eligible.len()
                ))
            }
        }
    }
}

pub fn deploy_rule(s: &PrSnapshot, ctx: &RuleContext) -> Decision {
    let id = RuleId::DEPLOY_STAGE;
    let skip = |reason: String| Decision::skip(id, reason);
    if s.change.state == CrState::Closed && ctx.delivery.has(DeliveryStage::Deployed) {
        return super::stage_merged::closed(id, ctx, DeliveryStage::Deployed);
    }
    let sha = match merged_commit(s, ctx, DeliveryStage::Deployed) {
        Ok(sha) => sha,
        Err(why) => return skip(why),
    };
    if ctx.delivery.deploy_source != DeploySource::GithubDeployments {
        return skip(format!(
            "deployments come from `{}`, not from GitHub",
            ctx.delivery.deploy_source.as_str()
        ));
    }
    // A failed read keeps what it read before the failure; only a found containment is
    // acted on, any other answer waits for a read that works.
    let unreadable = s
        .delivery
        .as_ref()
        .and_then(|d| d.deployments_error.as_deref())
        .map(|class| format!("deployments unreadable: {class}"));
    let Some(deployments) = s.delivery.as_ref().and_then(|d| d.deployments.as_ref()) else {
        return skip(
            unreadable
                .unwrap_or_else(|| "the deployments have not been read for this PR yet".into()),
        );
    };
    let want = ctx.delivery.required_environment.trim();
    let env_ok = |e: &str| want.is_empty() || e.eq_ignore_ascii_case(want);
    let candidates: Vec<_> = deployments
        .iter()
        .filter(|d| env_ok(&d.environment) && d.state == DeployState::Success)
        .collect();
    let found = candidates.iter().find(|d| d.contains == Some(true));
    let task = ctx.task.as_ref().map(|t| t.task_id).unwrap_or_default();
    // A deployment of the exact merge commit to another environment is noted on the task.
    let elsewhere = deployments.iter().rev().find(|d| {
        !env_ok(&d.environment)
            && d.state == DeployState::Success
            && d.sha.eq_ignore_ascii_case(&sha)
    });
    if found.is_none()
        && !reached(ctx, DeliveryStage::Deployed)
        && let Some(d) = elsewhere
    {
        return Decision::Act(Action {
            rule: id,
            idempotency_key: format!("deploy_stage:{task}@{}", d.id),
            reason: format!(
                "deployment {} to `{}` (not the required environment) is merge commit {}: \
                 note it",
                d.id,
                d.environment,
                short(&sha)
            ),
            kind: ActionKind::AdvanceDeployed {
                environment: d.environment.clone(),
                deployment: d.id.clone(),
            },
        });
    }
    let env_text = if want.is_empty() {
        "any environment".to_string()
    } else {
        format!("`{want}`")
    };
    let act = |d: &DeploymentSeen| Action {
        rule: id,
        idempotency_key: format!("deploy_stage:{task}@{}", d.id),
        reason: format!(
            "successful deployment {} to `{}` contains merge commit {}: Deployed",
            d.id,
            d.environment,
            short(&sha)
        ),
        kind: ActionKind::AdvanceDeployed {
            environment: d.environment.clone(),
            deployment: d.id.clone(),
        },
    };
    let waiting = other_repo_waiting(s, ctx, "deployment", |p| {
        p.delivery
            .as_ref()
            .and_then(|d| d.deployments.as_ref())
            .is_some_and(|ds| {
                ds.iter().any(|d| {
                    env_ok(&d.environment)
                        && d.state == DeployState::Success
                        && d.contains == Some(true)
                })
            })
    });
    match found {
        Some(_) if !reached(ctx, DeliveryStage::Deployed) && waiting.is_some() => {
            skip(waiting.unwrap_or_default())
        }
        Some(d) if reached(ctx, DeliveryStage::Deployed) => Decision::satisfied_replaying(
            id,
            format!(
                "task is already deployed; deployment {} to `{}` contains merge commit {}",
                d.id,
                d.environment,
                short(&sha)
            ),
            act(d),
        ),
        Some(d) => Decision::Act(act(d)),
        None if unreadable.is_some() => skip(unreadable.unwrap_or_default()),
        None => {
            let open = candidates.iter().filter(|d| d.contains.is_none()).count();
            if open > 0 {
                skip(format!(
                    "{open} successful deployment(s) to {env_text} not compared with merge \
                     commit {} yet",
                    short(&sha)
                ))
            } else {
                skip(format!(
                    "no successful deployment to {env_text} contains merge commit {} ({} checked)",
                    short(&sha),
                    candidates.len()
                ))
            }
        }
    }
}

impl crate::delivery::engine::registry::Rule for ReleaseStage {
    fn id(&self) -> &'static str {
        RuleId::RELEASE_STAGE.as_str()
    }

    fn label(&self) -> &'static str {
        "Released stage"
    }

    fn needs(&self) -> crate::delivery::engine::model::FieldSet {
        use crate::delivery::engine::model::SnapField::*;
        crate::delivery::engine::model::FieldSet::of(&[State, Delivery])
    }

    fn applies(&self, delivery: &super::DeliveryContext) -> bool {
        delivery.has(DeliveryStage::Released)
    }

    fn decide(
        &self,
        s: &PrSnapshot,
        _marks: &[EngineMark],
        ctx: &RuleContext,
        _now: time::OffsetDateTime,
    ) -> Decision {
        release_rule(s, ctx)
    }
}

impl crate::delivery::engine::registry::Rule for DeployStage {
    fn id(&self) -> &'static str {
        RuleId::DEPLOY_STAGE.as_str()
    }

    fn label(&self) -> &'static str {
        "Deployed stage"
    }

    fn needs(&self) -> crate::delivery::engine::model::FieldSet {
        use crate::delivery::engine::model::SnapField::*;
        crate::delivery::engine::model::FieldSet::of(&[State, Delivery])
    }

    fn applies(&self, delivery: &super::DeliveryContext) -> bool {
        delivery.has(DeliveryStage::Deployed)
    }

    fn decide(
        &self,
        s: &PrSnapshot,
        _marks: &[EngineMark],
        ctx: &RuleContext,
        _now: time::OffsetDateTime,
    ) -> Decision {
        deploy_rule(s, ctx)
    }
}

#[cfg(test)]
mod tests {
    use time::macros::datetime;

    use super::*;
    use crate::delivery::engine::decide::tests::ctx;
    use crate::delivery::engine::decide::{DeliveryContext, TaskLink};
    use crate::delivery::engine::model::{DeliveryView, DeploymentSeen, ReleaseSeen};
    use crate::delivery::engine::review::tests::snapshot;
    use crate::domain::TaskStatus;

    fn rel(tag: &str, contains: Option<bool>) -> ReleaseSeen {
        ReleaseSeen {
            id: format!("release:{tag}"),
            tag: tag.into(),
            draft: false,
            prerelease: false,
            published_at: Some(datetime!(2026-12-09 12:00 UTC)),
            contains,
        }
    }

    fn dep(env: &str, state: DeployState, contains: Option<bool>) -> DeploymentSeen {
        DeploymentSeen {
            id: format!("deployment:{env}"),
            environment: env.into(),
            sha: "dddddddd1".into(),
            created_at: datetime!(2026-12-09 12:00 UTC),
            state,
            url: None,
            contains,
        }
    }

    fn merged(releases: Vec<ReleaseSeen>, deployments: Vec<DeploymentSeen>) -> PrSnapshot {
        let mut s = snapshot("aaaaaaaa1");
        s.change.state = CrState::Merged;
        s.change.merge_commit_sha = Some("mmmmmmmm1".into());
        s.delivery = Some(DeliveryView {
            read_at: datetime!(2026-12-09 12:00 UTC),
            releases: Some(releases),
            deployments: Some(deployments),
            releases_error: None,
            deployments_error: None,
            commit: None,
        });
        s
    }

    fn delivery() -> DeliveryContext {
        DeliveryContext {
            stages: vec![
                DeliveryStage::Merged,
                DeliveryStage::Released,
                DeliveryStage::Deployed,
            ],
            release_source: ReleaseSource::GithubReleases,
            tag_pattern: Some("v*".into()),
            deploy_source: DeploySource::GithubDeployments,
            required_environment: "Production".into(),
            ..DeliveryContext::default()
        }
    }

    fn at(stage: DeliveryStage, d: &DeliveryContext) -> RuleContext<'_> {
        let mut c = ctx(TaskStatus::Delivering);
        c.task = Some(TaskLink {
            stage: Some(stage),
            ..c.task.unwrap()
        });
        c.delivery = d;
        c
    }

    #[test]
    fn release_acts_on_oldest_contained_eligible() {
        let d = delivery();
        let mut draft = rel("v0.9.0", Some(true));
        draft.draft = true;
        let s = merged(
            vec![
                draft,
                rel("web-v1", Some(true)),
                rel("v1.0.0", Some(false)),
                rel("v1.1.0", Some(true)),
                rel("v1.2.0", Some(true)),
            ],
            vec![],
        );
        let Decision::Act(a) = release_rule(&s, &at(DeliveryStage::Merged, &d)) else {
            panic!("expected an action")
        };
        assert_eq!(
            a.kind,
            ActionKind::AdvanceReleased {
                version: "v1.1.0".into(),
                release: "release:v1.1.0".into()
            }
        );
        // Released and waiting for Deployed: carried into the newest contained release.
        let Decision::Act(a) = release_rule(&s, &at(DeliveryStage::Released, &d)) else {
            panic!("expected the carry")
        };
        assert_eq!(
            a.kind,
            ActionKind::AdvanceReleased {
                version: "v1.2.0".into(),
                release: "release:v1.2.0".into()
            }
        );
        assert!(matches!(
            release_rule(&s, &at(DeliveryStage::Deployed, &d)),
            Decision::Satisfied { .. }
        ));
        // Without a Deployed stage there is nothing to carry it for.
        let mut no_deploy = delivery();
        no_deploy.stages.retain(|s| *s != DeliveryStage::Deployed);
        assert!(matches!(
            release_rule(&s, &at(DeliveryStage::Released, &no_deploy)),
            Decision::Satisfied { .. }
        ));
    }

    #[test]
    fn a_task_with_prs_in_two_repos_waits_for_both() {
        use crate::delivery::engine::decide::StackMember;
        let d = delivery();
        let web = merged(
            vec![rel("v1.0.0", Some(true))],
            vec![dep("production", DeployState::Success, Some(true))],
        );
        let member = |s: PrSnapshot| StackMember {
            repo: s.repo.path.clone(),
            number: s.change.number,
            snapshot: Some(s),
            marks: vec![],
            parents: vec![],
        };
        let mut api = merged(vec![rel("v2.0.0", Some(false))], vec![]);
        api.repo.path = "acme/api".into();
        api.change.number = 9;
        let stack = [member(web.clone()), member(api.clone())];
        let mut c = at(DeliveryStage::Merged, &d);
        c.stack = &stack;
        assert_eq!(
            release_rule(&web, &c).reason(),
            "acme/api#9 is not in a release yet"
        );
        let mut c = at(DeliveryStage::Released, &d);
        c.stack = &stack;
        assert_eq!(
            deploy_rule(&web, &c).reason(),
            "acme/api#9 is not in a deployment yet"
        );
        // Once acme/api#9 shipped too, the task moves.
        let mut shipped = merged(
            vec![rel("v2.0.0", Some(true))],
            vec![dep("production", DeployState::Success, Some(true))],
        );
        shipped.repo.path = "acme/api".into();
        shipped.change.number = 9;
        let stack = [member(web.clone()), member(shipped)];
        let mut c = at(DeliveryStage::Merged, &d);
        c.stack = &stack;
        assert!(matches!(release_rule(&web, &c), Decision::Act(_)));
        let mut c = at(DeliveryStage::Released, &d);
        c.stack = &stack;
        assert!(matches!(deploy_rule(&web, &c), Decision::Act(_)));
    }

    #[test]
    fn a_same_repo_sibling_of_a_cross_repo_task_is_waited_for_too() {
        use crate::delivery::engine::decide::StackMember;
        let d = delivery();
        let member = |s: PrSnapshot| StackMember {
            repo: s.repo.path.clone(),
            number: s.change.number,
            snapshot: Some(s),
            marks: vec![],
            parents: vec![],
        };
        let shipped = || {
            merged(
                vec![rel("v1.0.0", Some(true))],
                vec![dep("production", DeployState::Success, Some(true))],
            )
        };
        let web = shipped();
        // acme/web#8, merged later, is in no release or deployment yet.
        let mut sibling = merged(vec![rel("v1.0.0", Some(false))], vec![]);
        sibling.change.number = 8;
        let mut api = shipped();
        api.repo.path = "acme/api".into();
        api.change.number = 9;
        let stack = [member(web.clone()), member(sibling), member(api)];
        let mut c = at(DeliveryStage::Merged, &d);
        c.stack = &stack;
        assert_eq!(
            release_rule(&web, &c).reason(),
            format!("{}#8 is not in a release yet", web.repo.path)
        );
        let mut c = at(DeliveryStage::Released, &d);
        c.stack = &stack;
        assert_eq!(
            deploy_rule(&web, &c).reason(),
            format!("{}#8 is not in a deployment yet", web.repo.path)
        );
        // In one repository the stack's landing speaks for every PR: nothing to wait for.
        let mut sibling = merged(vec![rel("v1.0.0", Some(false))], vec![]);
        sibling.change.number = 8;
        let stack = [member(web.clone()), member(sibling)];
        let mut c = at(DeliveryStage::Merged, &d);
        c.stack = &stack;
        assert!(matches!(release_rule(&web, &c), Decision::Act(_)));
    }

    #[test]
    fn deploy_to_another_environment_of_the_merge_commit_is_noted() {
        let d = delivery();
        let mut staging = dep("staging", DeployState::Success, Some(true));
        staging.sha = "mmmmmmmm1".into();
        let s = merged(vec![], vec![staging]);
        let Decision::Act(a) = deploy_rule(&s, &at(DeliveryStage::Released, &d)) else {
            panic!("expected the note")
        };
        assert!(
            matches!(&a.kind, ActionKind::AdvanceDeployed { environment, .. } if environment == "staging"),
            "{a:?}"
        );
    }

    #[test]
    fn release_skips_name_why() {
        let d = delivery();
        let s = merged(
            vec![rel("v1.0.0", None), rel("v1.1.0", Some(false))],
            vec![],
        );
        assert_eq!(
            release_rule(&s, &at(DeliveryStage::Merged, &d)).reason(),
            "1 eligible release(s) not compared with merge commit mmmmmmm yet"
        );
        let s = merged(vec![rel("v1.1.0", Some(false))], vec![]);
        assert_eq!(
            release_rule(&s, &at(DeliveryStage::Merged, &d)).reason(),
            "no eligible release contains merge commit mmmmmmm (1 checked)"
        );
        assert_eq!(
            release_rule(&s, &at(DeliveryStage::InPr, &d)).reason(),
            "the task has not reached Merged"
        );
        let generic = DeliveryContext {
            release_source: ReleaseSource::Generic,
            ..delivery()
        };
        assert_eq!(
            release_rule(&s, &at(DeliveryStage::Merged, &generic)).reason(),
            "releases come from `generic`, not from GitHub"
        );
        let mut unread = merged(vec![], vec![]);
        unread.delivery = None;
        assert_eq!(
            release_rule(&unread, &at(DeliveryStage::Merged, &d)).reason(),
            "the releases have not been read for this PR yet"
        );
    }

    #[test]
    fn unreadable_source_skips_with_its_class() {
        let d = delivery();
        let mut s = merged(vec![rel("v1.0.0", Some(true))], vec![]);
        let view = s.delivery.as_mut().unwrap();
        view.deployments = None;
        view.deployments_error = Some("missing_permission".into());
        assert!(matches!(
            release_rule(&s, &at(DeliveryStage::Merged, &d)),
            Decision::Act(_)
        ));
        assert_eq!(
            deploy_rule(&s, &at(DeliveryStage::Released, &d)).reason(),
            "deployments unreadable: missing_permission"
        );
        // A compare that failed part-way: what was found still acts, else it skips.
        let mut s = merged(
            vec![rel("v1.0.0", Some(false)), rel("v1.1.0", None)],
            vec![],
        );
        s.delivery.as_mut().unwrap().releases_error = Some("rate_limited".into());
        assert_eq!(
            release_rule(&s, &at(DeliveryStage::Merged, &d)).reason(),
            "releases unreadable: rate_limited"
        );
        let mut s = merged(vec![rel("v1.0.0", Some(true)), rel("v1.1.0", None)], vec![]);
        s.delivery.as_mut().unwrap().releases_error = Some("rate_limited".into());
        assert!(matches!(
            release_rule(&s, &at(DeliveryStage::Merged, &d)),
            Decision::Act(_)
        ));
    }

    #[test]
    fn deploy_acts_on_success_to_required_environment() {
        let d = delivery();
        let s = merged(
            vec![],
            vec![
                dep("staging", DeployState::Success, Some(true)),
                dep("production", DeployState::Failed, Some(true)),
                dep("production", DeployState::Success, Some(true)),
            ],
        );
        let Decision::Act(a) = deploy_rule(&s, &at(DeliveryStage::Released, &d)) else {
            panic!("expected an action")
        };
        assert_eq!(
            a.kind,
            ActionKind::AdvanceDeployed {
                environment: "production".into(),
                deployment: "deployment:production".into()
            }
        );
        let s = merged(
            vec![],
            vec![dep("staging", DeployState::Success, Some(true))],
        );
        assert_eq!(
            deploy_rule(&s, &at(DeliveryStage::Released, &d)).reason(),
            "no successful deployment to `Production` contains merge commit mmmmmmm (0 checked)"
        );
    }
}
