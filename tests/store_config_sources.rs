//! Agent context from config files in both stores: `[[sources]]`, a repo's own skills
//! directory, `instructions.md` and a repo file's `[context]` disables. Every change waits
//! for the owner (even from a trusted workspace repo), and an approved one is what sessions
//! are served (`skills::file_sources`).

use std::sync::Arc;

use axle::domain::{Project, ProjectId};
use axle::service::config_files::{
    Applied, Extras, FetchedFile, RepoSkills, apply_with_extras, decide,
};
use axle::service::settings;
use axle::service::skills::{KIND_SKILL, KIND_SOURCE, file_sources};
use axle::settings::Source;
use axle::store::Store;
use serde_json::json;
use time::macros::datetime;

const NOW: time::OffsetDateTime = datetime!(2026-12-24 9:00 UTC);
const REV: &str = "0123456789abcdef0123456789abcdef01234567";

async fn push(
    store: &dyn Store,
    project: Option<ProjectId>,
    commit: &str,
    text: &str,
    trusted: bool,
    extras: &Extras,
) -> Applied {
    apply_with_extras(
        store,
        NOW,
        &FetchedFile {
            project,
            commit,
            blob_sha: commit,
            text,
            trusted,
            fence: None,
        },
        &[],
        extras,
    )
    .await
    .unwrap()
}

async fn project(store: &dyn Store) -> Project {
    let key = format!("github.com/acme/{}", ProjectId::new());
    store.upsert_project(&key, &key, NOW).await.unwrap()
}

/// Approves every open change.
async fn approve_all(store: &dyn Store) {
    for c in store.open_pending_changes().await.unwrap() {
        decide(store, NOW, c.id, true, "owner")
            .await
            .unwrap()
            .unwrap();
    }
}

async fn served(store: &dyn Store, p: Option<&Project>) -> Vec<(String, String, String)> {
    let live = store.live_config_snapshots().await.unwrap();
    let mut out: Vec<_> = file_sources(&live, p)
        .0
        .into_iter()
        .map(|s| (s.repo, s.path, s.revision))
        .collect();
    out.sort();
    out
}

fn skills(repo: &str, path: &str, digest: &str) -> Extras {
    Extras {
        skills: Some(RepoSkills {
            repo: repo.into(),
            path: path.into(),
            digest: digest.into(),
        }),
        ..Default::default()
    }
}

store_matrix!(
    workspace_sources_wait_for_the_owner_even_when_trusted,
    |store: Arc<dyn Store>| async move {
        let s = store.as_ref();
        let file = format!(
            "version = 1\nlock = [\"source:obra/superpowers\"]\n\n[[sources]]\nrepo = \"obra/superpowers\"\nrev = \"{REV}\"\napplies_to = \"all\"\n"
        );
        let extras = skills("acme/workspace", "skills", "d1");
        assert_eq!(
            push(s, None, "c1", &file, true, &extras).await,
            Applied::Applied { pending: 1 }
        );
        let open = store.open_pending_changes().await.unwrap();
        assert_eq!(open[0].kind, "sources");
        assert_eq!(open[0].subject, "workspace/sources");
        // Nothing is served until the owner approves; the lock applies at once (trusted).
        assert!(served(s, None).await.is_empty());
        approve_all(s).await;
        assert_eq!(
            served(s, None).await,
            vec![
                ("acme/workspace".into(), "skills".into(), "c1".into()),
                ("obra/superpowers".into(), String::new(), REV.into()),
            ]
        );
        let live = store.live_config_snapshots().await.unwrap();
        let ws = file_sources(&live, None).0;
        assert!(
            ws.iter()
                .all(|x| x.applies_to == json!("all") && x.policy == "pin")
        );
        // A new commit whose skills directory did not change asks nothing and keeps the
        // approved commit; a changed directory asks again at the new commit.
        assert_eq!(
            push(s, None, "c2", &file, true, &extras).await,
            Applied::Applied { pending: 0 }
        );
        assert_eq!(served(s, None).await[0].2, "c1");
        let changed = skills("acme/workspace", "skills", "d2");
        assert_eq!(
            push(s, None, "c3", &file, true, &changed).await,
            Applied::Applied { pending: 1 }
        );
        assert_eq!(served(s, None).await[0].2, "c1");
        approve_all(s).await;
        assert_eq!(served(s, None).await[0].2, "c3");
        // Removing a source waits too.
        let extras = skills("acme/workspace", "skills", "d2");
        push(s, None, "c4", "version = 1\n", true, &extras).await;
        assert_eq!(served(s, None).await.len(), 2);
        approve_all(s).await;
        assert_eq!(served(s, None).await.len(), 1);
        // The skills directory deleted at an unchanged axle.toml blob is a removal too.
        let none = Extras::default();
        assert_eq!(
            push(s, None, "c4", "version = 1\n", true, &none).await,
            Applied::Applied { pending: 1 }
        );
        assert_eq!(served(s, None).await.len(), 1);
        approve_all(s).await;
        assert!(served(s, None).await.is_empty());
    }
);

store_matrix!(
    a_workspace_source_for_some_projects_skips_the_others,
    |store: Arc<dyn Store>| async move {
        use axle::service::skills::layer;
        let s = store.as_ref();
        let (site, other) = (project(s).await, project(s).await);
        let file = format!(
            "version = 1\n[[sources]]\nrepo = \"a/b\"\nrev = \"{REV}\"\napplies_to = [\"{}\"]\n",
            site.key
        );
        push(s, None, "c1", &file, false, &Extras::default()).await;
        approve_all(s).await;
        let live = store.live_config_snapshots().await.unwrap();
        let source = file_sources(&live, Some(&site)).0.remove(0);
        assert_eq!(layer(&source, Some(&site)), Some("project"));
        assert!(file_sources(&live, Some(&other)).0.is_empty());
        assert!(file_sources(&live, None).0.is_empty());
    }
);

store_matrix!(
    a_workspace_source_for_another_project_does_not_shadow_a_repo_source,
    |store: Arc<dyn Store>| async move {
        let s = store.as_ref();
        let (site, other) = (project(s).await, project(s).await);
        let ws = format!(
            "version = 1\n[[sources]]\nrepo = \"a/b\"\nrev = \"{REV}\"\napplies_to = [\"{}\"]\n",
            site.key
        );
        push(s, None, "c1", &ws, false, &Extras::default()).await;
        let repo = format!("version = 1\n[[sources]]\nrepo = \"a/b\"\nrev = \"{REV}\"\n");
        push(s, Some(other.id), "r1", &repo, false, &Extras::default()).await;
        approve_all(s).await;
        let live = store.live_config_snapshots().await.unwrap();
        let sources = file_sources(&live, Some(&other)).0;
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].applies_to, json!([other.id.to_string()]));
    }
);

store_matrix!(
    instructions_md_is_the_gated_agent_instructions,
    |store: Arc<dyn Store>| async move {
        let s = store.as_ref();
        let key = "agent.instructions";
        let extras = Extras {
            instructions: Some("Run the tests.".into()),
            ..Default::default()
        };
        assert_eq!(
            push(s, None, "c1", "version = 1\n", false, &extras).await,
            Applied::Applied { pending: 1 }
        );
        let e = settings::effective(s, None).await.unwrap();
        assert_eq!(e.get(key).unwrap().source, Source::Default);
        approve_all(s).await;
        let e = settings::effective(s, None).await.unwrap();
        assert_eq!(e.get(key).unwrap().value, json!("Run the tests."));
        assert_eq!(e.get(key).unwrap().source, Source::WorkspaceRepo);
        // Both files setting it refuse the commit; the approved text stays.
        let both = "version = 1\n[settings]\nagent.instructions = \"x\"\n";
        let Applied::Refused(errors) = push(s, None, "c2", both, false, &extras).await else {
            panic!("not refused")
        };
        assert!(errors[0].contains("instructions.md"), "{errors:?}");
        let e = settings::effective(s, None).await.unwrap();
        assert_eq!(e.get(key).unwrap().value, json!("Run the tests."));
    }
);

store_matrix!(
    repo_file_sources_skills_and_disables_are_gated,
    |store: Arc<dyn Store>| async move {
        let s = store.as_ref();
        let p = project(s).await;
        let file = format!(
            "version = 1\n\n[[sources]]\nrepo = \"pbakaus/impeccable\"\nrev = \"{REV}\"\n\n[context]\ndisable = [\"obra/superpowers\"]\ndisable_skills = [\"critique\"]\n"
        );
        let extras = skills("acme/site", ".axle/skills", "d1");
        // A repo file is never trusted: both changes wait.
        assert_eq!(
            push(s, Some(p.id), "r1", &file, true, &extras).await,
            Applied::Applied { pending: 2 }
        );
        let live = store.live_config_snapshots().await.unwrap();
        let (sources, disables) = file_sources(&live, Some(&p));
        assert!(sources.is_empty() && disables.is_empty());
        approve_all(s).await;
        let live = store.live_config_snapshots().await.unwrap();
        let (sources, disables) = file_sources(&live, Some(&p));
        let id = json!([p.id.to_string()]);
        assert_eq!(sources.len(), 2);
        assert!(sources.iter().all(|x| x.applies_to == id));
        let mut off: Vec<_> = disables
            .iter()
            .map(|d| (d.kind.as_str(), d.target.as_str()))
            .collect();
        off.sort();
        assert_eq!(
            off,
            vec![(KIND_SKILL, "critique"), (KIND_SOURCE, "obra/superpowers")]
        );
        // Another project sees none of it.
        let other = project(s).await;
        let (sources, disables) = file_sources(&live, Some(&other));
        assert!(sources.is_empty() && disables.is_empty());
        // Dropping a disable is a change too.
        let fewer =
            format!("version = 1\n\n[[sources]]\nrepo = \"pbakaus/impeccable\"\nrev = \"{REV}\"\n");
        assert_eq!(
            push(s, Some(p.id), "r2", &fewer, false, &extras).await,
            Applied::Applied { pending: 1 }
        );
        assert_eq!(
            store.open_pending_changes().await.unwrap()[0].kind,
            "context"
        );
    }
);

store_matrix!(a_file_without_sources_opens_no_change, |store: Arc<
    dyn Store,
>| async move {
    let s = store.as_ref();
    let p = project(s).await;
    let none = Extras::default();
    assert_eq!(
        push(
            s,
            Some(p.id),
            "r1",
            "version = 1\n[context]\ndisable = []\n",
            false,
            &none
        )
        .await,
        Applied::Applied { pending: 0 }
    );
    assert_eq!(
        push(s, None, "w1", "version = 1\n", false, &none).await,
        Applied::Applied { pending: 0 }
    );
});

#[test]
fn source_entries_are_checked() {
    use axle::settings::{ConfigFile, parse_config};
    let entry = |body: &str| format!("version = 1\n[[sources]]\nrepo = \"a/b\"\n{body}\n");
    let rev = format!("rev = \"{REV}\"");
    // A repo file may not choose where its sources apply.
    let errors = parse_config(
        ConfigFile::Repo,
        &entry(&format!("{rev}\napplies_to = \"all\"")),
    )
    .unwrap_err();
    assert!(errors[0].contains("applies_to"), "{errors:?}");
    for bad in [
        String::new(),
        "rev = \"main\"".to_string(),
        format!("{rev}\nmode = \"run\""),
        format!("{rev}\npath = \"../x\""),
        format!("{rev}\npolicy = \"auto\""),
        format!("{rev}\napplies_to = []"),
    ] {
        assert!(
            parse_config(ConfigFile::Workspace, &entry(&bad)).is_err(),
            "{bad}"
        );
    }
    let ok = parse_config(
        ConfigFile::Workspace,
        &entry(&format!(
            "{rev}\npath = \"skills/\"\napplies_to = [\"site\"]"
        )),
    )
    .unwrap();
    assert_eq!(ok.sources[0]["path"], "skills");
    assert_eq!(ok.sources[0]["applies_to"], json!(["site"]));
    // `[context]` is a repo file's; skill names and repos are checked.
    assert!(
        parse_config(
            ConfigFile::Workspace,
            "version = 1\n[context]\ndisable = []\n"
        )
        .is_err()
    );
    assert!(
        parse_config(
            ConfigFile::Repo,
            "version = 1\n[context]\ndisable_skills = [\"a b\"]\n"
        )
        .is_err()
    );
}

store_matrix!(
    a_ui_source_for_another_project_does_not_shadow_a_file_source,
    |store: Arc<dyn Store>| async move {
        use axle::delivery::engine::github::GithubForge;
        use axle::service::skills::{SkillCache, for_project};
        use axle::service::sources::Skill;
        let s = store.as_ref();
        let (site, other) = (project(s).await, project(s).await);
        s.put_source(&axle::store::AgentSourceWrite {
            id: uuid::Uuid::now_v7(),
            repo: "a/b".into(),
            path: String::new(),
            reference: "main".into(),
            revision: REV.into(),
            policy: "pin".into(),
            mode: "serve".into(),
            applies_to: json!([site.key]),
            audience: json!([]),
            live_commit: None,
            seen_commit: Some(REV.into()),
            origin: None,
            now: NOW,
        })
        .await
        .unwrap();
        let repo = format!("version = 1\n[[sources]]\nrepo = \"a/b\"\nrev = \"{REV}\"\n");
        push(s, Some(other.id), "r1", &repo, false, &Extras::default()).await;
        approve_all(s).await;
        let cache = Arc::new(SkillCache::default());
        let skill = Skill {
            name: "x".into(),
            description: "x".into(),
            body: "Body.".into(),
            always: false,
            path: "skills/x/SKILL.md".into(),
            files: Default::default(),
        };
        cache.insert("a/b", "", REV, true, vec![skill]);
        let forge = || -> Arc<GithubForge> { unreachable!("served from the cache") };
        let served = for_project(s, &cache, forge, Some(&other)).await.unwrap();
        assert_eq!(served.skills.len(), 1, "{served:?}");
        assert_eq!(
            (served.skills[0].source.as_str(), served.skills[0].layer),
            ("a/b", "project")
        );
    }
);

store_matrix!(
    a_personal_ui_source_does_not_shadow_a_file_source,
    |store: Arc<dyn Store>| async move {
        use axle::delivery::engine::github::GithubForge;
        use axle::service::skills::{SkillCache, for_project};
        use axle::service::sources::Skill;
        let s = store.as_ref();
        let site = project(s).await;
        let repo = format!("version = 1\n[[sources]]\nrepo = \"a/b\"\nrev = \"{REV}\"\n");
        push(s, Some(site.id), "r1", &repo, false, &Extras::default()).await;
        approve_all(s).await;
        let cache = Arc::new(SkillCache::default());
        let skill = Skill {
            name: "x".into(),
            description: "x".into(),
            body: "Body.".into(),
            always: false,
            path: "skills/x/SKILL.md".into(),
            files: Default::default(),
        };
        cache.insert("a/b", "", REV, true, vec![skill]);
        let id = uuid::Uuid::now_v7();
        for (mode, audience, file_served) in [
            ("serve", json!(["someone"]), true),
            ("install", json!([]), false),
        ] {
            s.put_source(&axle::store::AgentSourceWrite {
                id,
                repo: "a/b".into(),
                path: String::new(),
                reference: "main".into(),
                revision: REV.into(),
                policy: "pin".into(),
                mode: mode.into(),
                applies_to: json!([site.key]),
                audience,
                live_commit: None,
                seen_commit: Some(REV.into()),
                origin: None,
                now: NOW,
            })
            .await
            .unwrap();
            let forge = || -> Arc<GithubForge> { unreachable!("served from the cache") };
            let served = for_project(s, &cache, forge, Some(&site)).await.unwrap();
            assert_eq!(
                served.skills.len(),
                usize::from(file_served),
                "{mode}: {served:?}"
            );
        }
    }
);
