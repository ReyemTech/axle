//! `axl sources …` end to end (add, list, validate, disable, enable, remove): the CLI against an in-process server whose GitHub is a stub.

use crate::common;

use std::io;
use std::sync::Arc;

use axle::cli::github::{GithubEnv, GithubHooks};
use axle::cli::host::HostHooks;
use axle::cli::sources::{SourcesCommand, run};
use axle::clock::SystemClock;
use axle::config::ServerConfig;
use axle::http::AppState;
use axle::store::Store;
use common::github_stub::GithubStub;

const SECRET: &str = "test-secret-0123456789";
const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// The owner, by the admin secret; nothing opens a browser or reads a terminal.
struct Owner;

impl HostHooks for Owner {
    fn admin_secret(&self) -> Option<String> {
        Some(SECRET.into())
    }
    fn approve(&self, _: &str, _: &str, _: bool) {
        panic!("the admin secret needs no grant");
    }
}

impl GithubHooks for Owner {
    fn open_url(&self, _: &str, _: bool) {}
    fn terminal(&self) -> bool {
        false
    }
    fn read_secret(&self, _: &str) -> io::Result<String> {
        Err(io::Error::other("no terminal"))
    }
    fn read_stdin(&self) -> io::Result<String> {
        Err(io::Error::other("no stdin"))
    }
}

#[tokio::test]
async fn add_list_validate_and_remove() {
    let (store, _file) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    stub.skills_repo("acme/skills", A);
    let url = stub.url.clone();
    let config = ServerConfig::from_lookup(move |k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some(SECRET.into()),
        "AXL_GITHUB_API_URL" => Some(url.clone()),
        _ => None,
    })
    .unwrap();
    let state = AppState::new(
        store.clone() as Arc<dyn Store>,
        Arc::new(SystemClock),
        config,
    );
    let served = state.store.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axle::http::serve(listener, state, std::future::pending()));
    let home = std::env::temp_dir().join(format!("axle-sources-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&home).unwrap();

    let go = |command: SourcesCommand| {
        let (home, base) = (home.clone(), base.clone());
        async move {
            let mut out = Vec::new();
            let mut err = io::sink();
            let mut env = GithubEnv {
                home,
                server_url: Some(base),
                out: &mut out,
                err: &mut err,
                hooks: &Owner,
            };
            run(&mut env, command, false, true).await.unwrap();
            String::from_utf8(out).unwrap()
        }
    };

    let text = go(SourcesCommand::Validate("acme/skills".into())).await;
    assert_eq!(
        text,
        "acme/skills@main at commit aaaaaaaaaaaa\n  skill review  skills/review/SKILL.md\n  dropped hooks/hooks.json: executable plugin component requires owner approval\n  runs code: the owner approves its install in Needs you\n"
    );
    assert_eq!(go(SourcesCommand::List).await, "No sources.\n");

    let text = go(SourcesCommand::Add {
        spec: "acme/skills@main".into(),
        mode: "auto".into(),
        projects: vec![],
        replace: false,
    })
    .await;
    assert!(
        text.starts_with(
            "acme/skills@main  mode auto  policy review  commit aaaaaaaaaaaa  applies to all\n"
        ),
        "{text}"
    );
    assert_eq!(
        go(SourcesCommand::List).await,
        "acme/skills@main  mode auto  policy review  commit aaaaaaaaaaaa  applies to all\n"
    );
    // Through the server's store, so its cached project list sees it.
    let project = served
        .upsert_project(
            "github.com/acme/web",
            "acme/web",
            time::OffsetDateTime::now_utc(),
        )
        .await
        .unwrap();
    let switch = |skill: Option<&str>, off| SourcesCommand::Switch {
        repo: "Acme/Skills".into(),
        skill: skill.map(Into::into),
        project: "github.com/acme/web".into(),
        off,
    };
    assert_eq!(
        go(switch(None, true)).await,
        "Disabled source acme/skills for github.com/acme/web\n"
    );
    assert_eq!(
        go(switch(Some("review"), true)).await,
        "Disabled skill review for github.com/acme/web\n"
    );
    let off = |d: Vec<axle::store::SourceDisable>| {
        d.into_iter()
            .map(|d| (d.kind, d.target))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        off(store.source_disables(project.id.as_uuid()).await.unwrap()),
        [
            ("skill".to_string(), "review".to_string()),
            ("source".to_string(), "acme/skills".to_string())
        ]
    );
    assert_eq!(
        go(switch(None, false)).await,
        "Enabled source acme/skills for github.com/acme/web\n"
    );
    assert_eq!(
        off(store.source_disables(project.id.as_uuid()).await.unwrap()),
        [("skill".to_string(), "review".to_string())]
    );

    // A source the project's .axle/config.toml names is listed after it, read-only.
    let now = time::OffsetDateTime::now_utc();
    let file = format!("version = 1\n[[sources]]\nrepo = \"acme/tools\"\nrev = \"{A}\"\n");
    axle::service::config_files::apply(
        &*served,
        now,
        &axle::service::config_files::FetchedFile {
            project: Some(project.id),
            commit: "r1bbbbbbbb",
            blob_sha: "r1bbbbbbbb",
            text: &file,
            trusted: false,
            fence: None,
        },
    )
    .await
    .unwrap();
    for c in served.open_pending_changes().await.unwrap() {
        axle::service::config_files::decide(&*served, now, c.id, true, "owner")
            .await
            .unwrap();
    }
    let list = go(SourcesCommand::List).await;
    assert!(
        list.ends_with(
            "  From the project's .axle/config.toml (read-only: change it in its file)\n"
        ),
        "{list}"
    );
    assert!(list.contains("acme/tools@"), "{list}");

    assert_eq!(
        go(SourcesCommand::Remove("acme/skills".into())).await,
        "Removed acme/skills\n"
    );
    assert!(store.list_sources().await.unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&home);
}
