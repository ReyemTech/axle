//! GitHub App projects, phase 1: `sync_forge_repos`, `set_project_hidden`, and the computed
//! source and visibility of projects
//! (docs/superpowers/specs/2026-12-12-github-app-projects-design.md).

#[macro_use]
mod common;

use std::sync::Arc;

use axle::domain::{Project, ProjectId, ProjectSource};
use axle::store::{ForgeRepoSeen, ForgeRepoSync, ForgeRepoSyncOutcome, Store, StoreError};
use time::OffsetDateTime;
use time::macros::datetime;

const T0: OffsetDateTime = datetime!(2026-12-12 9:00 UTC);
const T1: OffsetDateTime = datetime!(2026-12-12 10:00 UTC);
const T2: OffsetDateTime = datetime!(2026-12-12 11:00 UTC);

fn repo(name: &str, id: i64) -> ForgeRepoSeen {
    ForgeRepoSeen {
        key: format!("github.com/acme/{name}"),
        display_name: name.to_string(),
        repo_id: id,
        full_name: format!("acme/{name}"),
        archived: false,
    }
}

/// A sync of installation `7` on github.com, started and finished at `at`.
async fn sync(
    store: &dyn Store,
    repos: &[ForgeRepoSeen],
    complete: bool,
    at: OffsetDateTime,
) -> ForgeRepoSyncOutcome {
    sync_as(store, "7", repos, complete, at).await
}

/// A sync of the installation of `account` on github.com, started and finished at `at`.
async fn sync_as(
    store: &dyn Store,
    account: &str,
    repos: &[ForgeRepoSeen],
    complete: bool,
    at: OffsetDateTime,
) -> ForgeRepoSyncOutcome {
    store
        .sync_forge_repos(ForgeRepoSync {
            forge: "github",
            host: "github.com",
            account_external_id: account,
            repos,
            complete,
            run_started: at,
            now: at,
        })
        .await
        .expect("sync")
}

async fn by_key(store: &dyn Store, key: &str) -> Project {
    store
        .get_project_by_key(key)
        .await
        .unwrap()
        .unwrap_or_else(|| panic!("{key}: no project"))
}

fn app(account: &str) -> ProjectSource {
    ProjectSource::GithubApp {
        account: account.into(),
    }
}

store_matrix!(sync_is_idempotent, |store: Arc<dyn Store>| async move {
    let repos = [repo("web", 1), repo("api", 2)];
    let first = sync(&*store, &repos, true, T0).await;
    assert_eq!(
        first,
        ForgeRepoSyncOutcome {
            created: 2,
            ..Default::default()
        }
    );
    let ids: Vec<ProjectId> = store
        .list_projects()
        .await
        .unwrap()
        .iter()
        .map(|p| p.id)
        .collect();
    let again = sync(&*store, &repos, true, T1).await;
    assert_eq!(
        again,
        ForgeRepoSyncOutcome {
            refreshed: 2,
            ..Default::default()
        }
    );
    let projects = store.list_projects().await.unwrap();
    assert_eq!(projects.iter().map(|p| p.id).collect::<Vec<_>>(), ids);
    let web = by_key(&*store, "github.com/acme/web").await;
    assert_eq!(web.display_name, "web");
    assert_eq!(web.source, app("7"));
    assert_eq!(web.app_visible, Some(true));
});

store_matrix!(
    sync_links_an_agent_project_instead_of_duplicating_it,
    |store: Arc<dyn Store>| async move {
        let agent = store
            .upsert_project("github.com/acme/web", "My web", T0)
            .await
            .unwrap();
        assert_eq!(agent.source, ProjectSource::AgentCheckout);
        assert_eq!(agent.app_visible, None);
        let out = sync(&*store, &[repo("web", 1)], true, T1).await;
        assert_eq!(
            out,
            ForgeRepoSyncOutcome {
                linked: 1,
                ..Default::default()
            }
        );
        let projects = store.list_projects().await.unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].id, agent.id);
        // The display name the agent's project had is kept.
        assert_eq!(projects[0].display_name, "My web");
        assert_eq!(projects[0].source, app("7"));
        assert_eq!(projects[0].app_visible, Some(true));
    }
);

store_matrix_raw!(
    sync_resolves_an_alias_to_its_live_project,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let live = store
            .upsert_project("github.com/acme/web-next", "web", T0)
            .await
            .unwrap();
        raw.execute(&format!(
            "INSERT INTO project_aliases (id, key, project_id, created_at) VALUES \
             ('01900000-0000-7000-8000-00000000aa01', 'github.com/acme/web', '{}', \
             '2026-12-12T09:00:00.000000Z')",
            live.id
        ))
        .await;
        let out = sync(&*store, &[repo("web", 1)], true, T1).await;
        assert_eq!(out.linked, 1);
        assert_eq!(out.created, 0);
        assert_eq!(store.list_projects().await.unwrap().len(), 1);
        let p = by_key(&*store, "github.com/acme/web").await;
        assert_eq!(p.id, live.id);
        assert_eq!(p.source, app("7"));
        assert_eq!(
            raw.count(&format!(
                "SELECT COUNT(*) FROM project_forge_repos WHERE project_id = '{}'",
                live.id
            ))
            .await,
            1
        );
    }
);

/// `web` (repository 1) renamed on the forge to `web-next`.
fn renamed_web() -> ForgeRepoSeen {
    ForgeRepoSeen {
        key: "github.com/acme/web-next".into(),
        display_name: "web-next".into(),
        repo_id: 1,
        full_name: "acme/web-next".into(),
        archived: false,
    }
}

store_matrix!(
    sync_records_a_renamed_repository_key_as_an_alias,
    |store: Arc<dyn Store>| async move {
        sync(&*store, &[repo("web", 1)], true, T0).await;
        let web = by_key(&*store, "github.com/acme/web").await;
        let out = sync(&*store, &[renamed_web()], true, T1).await;
        assert_eq!(
            out,
            ForgeRepoSyncOutcome {
                refreshed: 1,
                renamed: 1,
                ..Default::default()
            }
        );
        // The renamed checkout resolves to the original project, also through first contact.
        assert_eq!(by_key(&*store, "github.com/acme/web-next").await.id, web.id);
        assert_eq!(by_key(&*store, "github.com/acme/web").await.id, web.id);
        let contact = store
            .upsert_project("github.com/acme/web-next", "web-next", T1)
            .await
            .unwrap();
        assert_eq!(contact.id, web.id);
        let again = sync(&*store, &[renamed_web()], true, T2).await;
        assert_eq!(
            again,
            ForgeRepoSyncOutcome {
                refreshed: 1,
                ..Default::default()
            }
        );
        let projects = store.list_projects().await.unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].id, web.id);
        assert_eq!(projects[0].key, "github.com/acme/web");
    }
);

store_matrix!(
    sync_of_a_rename_onto_a_live_key_adds_no_alias,
    |store: Arc<dyn Store>| async move {
        sync(&*store, &[repo("web", 1)], true, T0).await;
        let web = by_key(&*store, "github.com/acme/web").await;
        let other = store
            .upsert_project("github.com/acme/web-next", "web-next", T0)
            .await
            .unwrap();
        // The live key resolves first: the link moves to its project, nothing is aliased
        // and no project is created.
        let out = sync(&*store, &[renamed_web()], true, T1).await;
        assert_eq!(
            out,
            ForgeRepoSyncOutcome {
                refreshed: 1,
                ..Default::default()
            }
        );
        assert_eq!(store.list_projects().await.unwrap().len(), 2);
        assert_eq!(
            by_key(&*store, "github.com/acme/web-next").await.id,
            other.id
        );
        assert_eq!(by_key(&*store, "github.com/acme/web").await.id, web.id);
        let again = sync(&*store, &[renamed_web()], true, T2).await;
        assert_eq!(again.renamed, 0);
        assert_eq!(store.list_projects().await.unwrap().len(), 2);
    }
);

store_matrix_raw!(
    sync_follows_a_repository_transferred_between_installed_accounts,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        sync_as(&*store, "7", &[repo("web", 1)], true, T0).await;
        let web = by_key(&*store, "github.com/acme/web").await;
        // Transferred to `beta`, whose installation (account 8) is in the same workspace.
        let moved = ForgeRepoSeen {
            key: "github.com/beta/web".into(),
            display_name: "web".into(),
            repo_id: 1,
            full_name: "beta/web".into(),
            archived: false,
        };
        let out = sync_as(&*store, "8", std::slice::from_ref(&moved), true, T1).await;
        assert_eq!(
            out,
            ForgeRepoSyncOutcome {
                linked: 1,
                renamed: 1,
                ..Default::default()
            }
        );
        assert_eq!(store.list_projects().await.unwrap().len(), 1);
        assert_eq!(by_key(&*store, "github.com/beta/web").await.id, web.id);
        assert_eq!(
            store
                .upsert_project("github.com/beta/web", "web", T1)
                .await
                .unwrap()
                .id,
            web.id
        );
        assert_eq!(
            raw.count(&format!(
                "SELECT COUNT(*) FROM project_forge_repos WHERE repo_id = 1 AND project_id = '{}'",
                web.id
            ))
            .await,
            2
        );
        // The old account no longer lists it: its link goes on its next complete run.
        let old = sync_as(&*store, "7", &[], true, T2).await;
        assert_eq!(old.gone, 1);
        let again = sync_as(&*store, "8", std::slice::from_ref(&moved), true, T2).await;
        assert_eq!(
            again,
            ForgeRepoSyncOutcome {
                refreshed: 1,
                ..Default::default()
            }
        );
        assert_eq!(store.list_projects().await.unwrap().len(), 1);
        let p = by_key(&*store, "github.com/beta/web").await;
        assert_eq!(p.id, web.id);
        assert_eq!(p.app_visible, Some(true));
    }
);

store_matrix_raw!(
    sync_never_touches_local_keys,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let local = store
            .local_project("mac", "0123456789abcdef", "local/mac/web", "web", T0)
            .await
            .unwrap();
        let listed = ForgeRepoSeen {
            key: "local/mac/web".into(),
            ..repo("web", 1)
        };
        let out = sync(&*store, &[listed], true, T1).await;
        assert_eq!(
            out,
            ForgeRepoSyncOutcome {
                skipped_local: 1,
                ..Default::default()
            }
        );
        let p = store.get_project(local.id).await.unwrap().unwrap();
        assert_eq!(p.source, ProjectSource::Local);
        assert_eq!(p.app_visible, None);
        assert_eq!(store.list_projects().await.unwrap().len(), 1);
        assert_eq!(
            raw.count("SELECT COUNT(*) FROM project_forge_repos").await,
            0
        );
    }
);

store_matrix!(a_partial_sync_marks_nothing_gone, |store: Arc<
    dyn Store,
>| async move {
    sync(&*store, &[repo("web", 1), repo("api", 2)], true, T0).await;
    let out = sync(&*store, &[repo("web", 1)], false, T1).await;
    assert_eq!(
        out,
        ForgeRepoSyncOutcome {
            refreshed: 1,
            ..Default::default()
        }
    );
    let api = by_key(&*store, "github.com/acme/api").await;
    assert_eq!(api.app_visible, Some(true));
});

store_matrix_raw!(
    a_repository_goes_and_comes_back,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        sync(&*store, &[repo("web", 1), repo("api", 2)], true, T0).await;
        let out = sync(&*store, &[repo("web", 1)], true, T1).await;
        assert_eq!(
            out,
            ForgeRepoSyncOutcome {
                refreshed: 1,
                gone: 1,
                ..Default::default()
            }
        );
        let api = by_key(&*store, "github.com/acme/api").await;
        // Still an App project, no longer visible to any installation; never deleted.
        assert_eq!(api.source, app("7"));
        assert_eq!(api.app_visible, Some(false));
        assert_eq!(
            raw.count(
                "SELECT COUNT(*) FROM project_forge_repos WHERE repo_id = 2 AND gone_at IS NOT NULL"
            )
            .await,
            1
        );
        // A link already gone is not counted again.
        let again = sync(&*store, &[repo("web", 1)], true, T1).await;
        assert_eq!(again.gone, 0);

        let archived = ForgeRepoSeen {
            archived: true,
            ..repo("api", 2)
        };
        let back = sync(&*store, &[repo("web", 1), archived], true, T2).await;
        assert_eq!(
            back,
            ForgeRepoSyncOutcome {
                refreshed: 1,
                back: 1,
                ..Default::default()
            }
        );
        let api = by_key(&*store, "github.com/acme/api").await;
        assert_eq!(api.app_visible, Some(true));
        assert_eq!(
            raw.count(
                "SELECT COUNT(*) FROM project_forge_repos WHERE repo_id = 2 AND gone_at IS NULL \
                 AND visible = TRUE AND archived_upstream = TRUE"
            )
            .await,
            1
        );
        assert_eq!(store.list_projects().await.unwrap().len(), 2);
    }
);

store_matrix_raw!(
    a_complete_sync_over_several_chunks_marks_only_the_unseen_gone,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let all: Vec<ForgeRepoSeen> = (1..=450).map(|i| repo(&format!("r{i:03}"), i)).collect();
        let first = sync(&*store, &all, true, T0).await;
        assert_eq!(first.created, 450);
        // Another installation's link of a repository outside this listing is not touched.
        store
            .sync_forge_repos(ForgeRepoSync {
                forge: "github",
                host: "github.com",
                account_external_id: "8",
                repos: &[repo("other", 9000)],
                complete: true,
                run_started: T0,
                now: T0,
            })
            .await
            .unwrap();
        // 250 repositories: two chunks, both seen before the gone pass runs.
        let out = sync(&*store, &all[..250], true, T1).await;
        assert_eq!(
            out,
            ForgeRepoSyncOutcome {
                refreshed: 250,
                gone: 200,
                ..Default::default()
            }
        );
        assert_eq!(
            raw.count("SELECT COUNT(*) FROM project_forge_repos WHERE visible = TRUE")
                .await,
            251
        );
        assert_eq!(
            raw.count(
                "SELECT COUNT(*) FROM project_forge_repos WHERE visible = FALSE AND repo_id > 250"
            )
            .await,
            200
        );
        assert_eq!(store.list_projects().await.unwrap().len(), 451);
    }
);

store_matrix!(set_project_hidden, |store: Arc<dyn Store>| async move {
    let p = store
        .upsert_project("github.com/acme/web", "web", T0)
        .await
        .unwrap();
    assert_eq!(p.hidden_at, None);
    store.set_project_hidden(p.id, true, T1).await.unwrap();
    assert_eq!(
        store.get_project(p.id).await.unwrap().unwrap().hidden_at,
        Some(T1)
    );
    // Hiding again keeps the first time.
    store.set_project_hidden(p.id, true, T2).await.unwrap();
    let listed = store.list_projects().await.unwrap();
    assert_eq!(listed[0].hidden_at, Some(T1));
    store.set_project_hidden(p.id, false, T2).await.unwrap();
    assert_eq!(
        store.get_project(p.id).await.unwrap().unwrap().hidden_at,
        None
    );
    assert!(matches!(
        store.set_project_hidden(ProjectId::new(), true, T2).await,
        Err(StoreError::NotFound(_))
    ));
});

store_matrix_raw!(
    list_projects_carries_source_and_visibility,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        raw.execute(
            "INSERT INTO forge_accounts (id, forge, host, external_id, account_login, \
             account_kind, app_id, repo_selection, repositories, permissions, events, status, \
             binding, bound_at, refreshed_at, created_at, updated_at) VALUES \
             ('01900000-0000-7000-8000-00000000ab01', 'github', 'github.com', '7', 'acme', \
             'organization', '123', 'all', '[]', '{}', '[]', 'active', 'auto', \
             '2026-12-12T09:00:00.000000Z', '2026-12-12T09:00:00.000000Z', \
             '2026-12-12T09:00:00.000000Z', '2026-12-12T09:00:00.000000Z')",
        )
        .await;
        store
            .upsert_project("github.com/acme/checkout", "checkout", T0)
            .await
            .unwrap();
        store
            .local_project("mac", "0123456789abcdef", "local/mac/notes", "notes", T0)
            .await
            .unwrap();
        sync(&*store, &[repo("web", 1)], true, T0).await;
        let listed: Vec<(String, ProjectSource, Option<bool>)> = store
            .list_projects()
            .await
            .unwrap()
            .into_iter()
            .map(|p| (p.key, p.source, p.app_visible))
            .collect();
        assert_eq!(
            listed,
            [
                (
                    "github.com/acme/checkout".to_string(),
                    ProjectSource::AgentCheckout,
                    None
                ),
                ("github.com/acme/web".to_string(), app("acme"), Some(true)),
                ("local/mac/notes".to_string(), ProjectSource::Local, None),
            ]
        );
    }
);

store_matrix_raw!(
    list_project_forge_links_reads_every_link_at_once,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        raw.execute(
            "INSERT INTO forge_accounts (id, forge, host, external_id, account_login, \
             account_kind, app_id, repo_selection, repositories, permissions, events, status, \
             binding, bound_at, refreshed_at, created_at, updated_at) VALUES \
             ('01900000-0000-7000-8000-00000000ab01', 'github', 'github.com', '7', 'acme', \
             'organization', '123', 'all', '[]', '{}', '[]', 'active', 'auto', \
             '2026-12-12T09:00:00.000000Z', '2026-12-12T09:00:00.000000Z', \
             '2026-12-12T09:00:00.000000Z', '2026-12-12T09:00:00.000000Z')",
        )
        .await;
        let mut attic = repo("attic", 2);
        attic.archived = true;
        sync(
            &*store,
            &[repo("web", 1), attic.clone(), repo("gone", 3)],
            true,
            T0,
        )
        .await;
        sync(&*store, &[repo("web", 1), attic], true, T1).await;
        // Installation 9 has no `forge_accounts` row: no login or kind.
        sync_as(&*store, "9", &[repo("web", 1)], true, T2).await;
        let web = by_key(&*store, "github.com/acme/web").await;
        let gone = by_key(&*store, "github.com/acme/gone").await;

        let all = store.list_project_forge_links(None).await.unwrap();
        assert_eq!(all.len(), 4);
        let attic_link = all.iter().find(|l| l.full_name == "acme/attic").unwrap();
        assert!(attic_link.visible && attic_link.archived_upstream);
        let gone_link = all.iter().find(|l| l.project_id == gone.id).unwrap();
        assert!(!gone_link.visible);
        assert_eq!(gone_link.last_seen_at, T0);
        assert_eq!(gone_link.gone_at, Some(T1));

        // One project's links: most recently seen first, with the account when it is known.
        let links = store.list_project_forge_links(Some(web.id)).await.unwrap();
        let got: Vec<(&str, Option<&str>, Option<&str>, OffsetDateTime)> = links
            .iter()
            .map(|l| {
                (
                    l.account_external_id.as_str(),
                    l.account_login.as_deref(),
                    l.account_kind.as_deref(),
                    l.last_seen_at,
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                ("9", None, None, T2),
                ("7", Some("acme"), Some("organization"), T1)
            ]
        );
        assert_eq!(links[1].first_seen_at, T0);
        assert!(
            store
                .list_project_forge_links(Some(ProjectId::new()))
                .await
                .unwrap()
                .is_empty()
        );
    }
);

// Archiving or unarchiving a repository on the forge is a refresh that flips
// `archived_upstream`: counted in `refreshed` and in `archived_changed`; a plain refresh
// counts no flip.
store_matrix!(
    an_archive_flip_is_counted,
    |store: Arc<dyn Store>| async move {
        let web = repo("web", 1);
        sync(&*store, std::slice::from_ref(&web), true, T0).await;
        let same = sync(&*store, std::slice::from_ref(&web), true, T1).await;
        assert_eq!(
            same,
            ForgeRepoSyncOutcome {
                refreshed: 1,
                ..Default::default()
            }
        );
        let archived = ForgeRepoSeen {
            archived: true,
            ..web.clone()
        };
        let flipped = sync(&*store, std::slice::from_ref(&archived), true, T2).await;
        assert_eq!(
            flipped,
            ForgeRepoSyncOutcome {
                refreshed: 1,
                archived_changed: 1,
                ..Default::default()
            }
        );
        let back = sync(&*store, &[web], true, T2 + time::Duration::hours(1)).await;
        assert_eq!(back.archived_changed, 1, "unarchiving flips it back");
    }
);
