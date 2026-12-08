//! `axl server list|add|use` and `axl scope list|use|bind`: which server this machine talks
//! to, and which of its token's granted scopes each request names.
//!
//! Every function takes the home directory, so tests never touch the real one. The server a
//! command acts on is [`target_for`]'s: `--server`, then the repository binding, then
//! `current`.

use std::io::Write;
use std::path::Path;

use crate::client::{
    Api, AxlDir, ClientConfig, ClientError, DEFAULT_SERVER, RepoBinding, ScopeInfo, ServerEntry,
    load_config, load_local_projects, read_token_for, save_config, save_local_projects, target_for,
    unknown_server,
};

fn usage(msg: impl Into<String>) -> ClientError {
    ClientError::Usage(msg.into())
}

fn read_config(dir: &AxlDir) -> Result<ClientConfig, ClientError> {
    load_config(dir).map_err(|e| {
        usage(format!(
            "cannot read {}: {e}; fix or remove it first",
            dir.config_path().display()
        ))
    })
}

/// A server name is a file name (its token is `~/.axl/tokens/<name>`): letters, digits and
/// `. _ -`, not starting with `.`, at most 64 characters.
pub fn check_server_name(name: &str) -> Result<(), ClientError> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if ok {
        Ok(())
    } else {
        Err(usage(format!(
            "{name:?} cannot name a server: use letters, digits and . _ - (at most 64, not \
             starting with .)"
        )))
    }
}

/// `axl server list`: every configured server. `*` marks the one this command uses (after
/// `--server` and the repository binding); `current` marks the configured choice.
pub fn list(home: &Path, out: &mut dyn Write) -> Result<(), ClientError> {
    list_to(home, out, false)
}

/// [`list`], as a table when `table` (stdout is a terminal); the aligned list otherwise.
pub fn list_to(home: &Path, out: &mut dyn Write, table: bool) -> Result<(), ClientError> {
    let dir = AxlDir::new(home);
    let cfg = read_config(&dir)?;
    let using = target_for(&dir, None)?;
    let names = cfg.server_names();
    let width = names.iter().map(String::len).max().unwrap_or(0);
    let mut grid = table.then(|| super::ui::table(&["In use", "Name", "URL", "Notes"]));
    for name in &names {
        let url = cfg.url_of(name)?;
        let mut notes = Vec::new();
        if name == cfg.current_name() {
            notes.push("current".to_string());
        }
        if let Some(scope) = cfg.scope_of(name) {
            notes.push(format!("scope {scope}"));
        }
        if read_token_for(None, &dir, name).is_err() {
            notes.push("no token: run axl login".to_string());
        }
        let mark = if *name == using.server { '*' } else { ' ' };
        if let Some(grid) = grid.as_mut() {
            let used = if mark == '*' { "* yes" } else { "" };
            grid.add_row(vec![used.to_string(), name.clone(), url, notes.join(", ")]);
            continue;
        }
        let notes = if notes.is_empty() {
            String::new()
        } else {
            format!("  ({})", notes.join(", "))
        };
        let _ = writeln!(out, "{mark} {name:<width$}  {url}{notes}");
    }
    if let Some(grid) = grid {
        let _ = writeln!(out, "{grid}");
    }
    Ok(())
}

/// `axl server add <name> <url>`: a new named server. Its token comes from `axl login`
/// while it is selected (`axl --server <name> login`).
pub fn add(home: &Path, name: &str, url: &str, out: &mut dyn Write) -> Result<(), ClientError> {
    let dir = AxlDir::new(home);
    let name = name.trim();
    if name == DEFAULT_SERVER {
        return Err(usage(format!(
            "{DEFAULT_SERVER:?} is the server in `server_url`; set it with `axl login <url>`"
        )));
    }
    check_server_name(name)?;
    let url = super::login::normalise_url(url)?;
    let mut cfg = read_config(&dir)?;
    if let Some(existing) = cfg.servers.get(name) {
        return Err(usage(format!(
            "server {name:?} already exists ({})",
            existing.url
        )));
    }
    cfg.servers.insert(
        name.to_string(),
        ServerEntry {
            url: url.clone(),
            scope: None,
        },
    );
    save_config(&dir, &cfg)?;
    let _ = writeln!(
        out,
        "Added {name} ({url}). Connect it with `axl --server {name} login`, then \
         `axl server use {name}`."
    );
    Ok(())
}

/// `axl server use <name>`: makes `name` the current server, for every later command, the
/// bridge and the hooks (harnesses pick it up when they restart).
pub fn use_server(home: &Path, name: &str, out: &mut dyn Write) -> Result<(), ClientError> {
    let dir = AxlDir::new(home);
    let name = name.trim();
    let mut cfg = read_config(&dir)?;
    let url = cfg.url_of(name)?;
    cfg.current = (name != DEFAULT_SERVER).then(|| name.to_string());
    save_config(&dir, &cfg)?;
    let _ = writeln!(
        out,
        "Now using {name} ({url}). Restart your harnesses so their sessions use it."
    );
    if read_token_for(None, &dir, name).is_err() {
        let _ = writeln!(
            out,
            "This machine has no token for {name}; run `axl login`."
        );
    }
    Ok(())
}

/// `AXL_SERVER_URL` and `AXL_TOKEN`, which win over the files as in every other command.
#[derive(Debug, Clone, Default)]
pub struct ClientEnv {
    pub server_url: Option<String>,
    pub token: Option<String>,
}

impl ClientEnv {
    pub fn from_process() -> Self {
        let get = |k: &str| {
            std::env::var(k)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        Self {
            server_url: get("AXL_SERVER_URL"),
            token: get("AXL_TOKEN"),
        }
    }
}

/// The scopes the selected server grants this machine's token. `AXL_SERVER_URL` replaces
/// the server's URL; the token is still that server's (`AXL_TOKEN`, else its token file).
async fn granted(
    dir: &AxlDir,
    env: &ClientEnv,
) -> Result<(crate::client::Target, Vec<ScopeInfo>), ClientError> {
    let mut target = target_for(dir, None)?;
    if let Some(url) = &env.server_url {
        target.url = url.trim_end_matches('/').to_string();
    }
    let token = read_token_for(env.token.as_deref(), dir, &target.server).map_err(usage)?;
    let scopes = Api::new(&target.url).scopes(&token).await?;
    Ok((target, scopes))
}

/// The granted scope `name` names (by name or id), or an error listing the choices.
fn pick<'a>(
    scopes: &'a [ScopeInfo],
    name: &str,
    server: &str,
) -> Result<&'a ScopeInfo, ClientError> {
    let name = name.trim();
    scopes
        .iter()
        .find(|s| s.name == name || s.id == name)
        .ok_or_else(|| {
            let names: Vec<&str> = scopes.iter().map(|s| s.name.as_str()).collect();
            usage(format!(
                "{server} does not grant this machine scope {name:?}; granted: {}",
                names.join(", ")
            ))
        })
}

/// `axl scope list`: the scopes the selected server grants this machine's token. `*` marks
/// the one this command's requests name (with a single grant and none chosen, that one).
pub async fn scope_list(
    home: &Path,
    env: &ClientEnv,
    out: &mut dyn Write,
) -> Result<(), ClientError> {
    scope_list_to(home, env, out, false).await
}

/// [`scope_list`], as a table when `table` (stdout is a terminal); the list otherwise.
pub async fn scope_list_to(
    home: &Path,
    env: &ClientEnv,
    out: &mut dyn Write,
    table: bool,
) -> Result<(), ClientError> {
    let dir = AxlDir::new(home);
    let (target, scopes) = granted(&dir, env).await?;
    let _ = writeln!(out, "Scopes on {} ({}):", target.server, target.url);
    let mut grid = table.then(|| super::ui::table(&["In use", "Name", "ID"]));
    for s in &scopes {
        let chosen = match &target.scope {
            Some(c) => *c == s.name || *c == s.id,
            None => scopes.len() == 1,
        };
        if let Some(grid) = grid.as_mut() {
            let used = if chosen { "* yes" } else { "" };
            grid.add_row(vec![used.to_string(), s.name.clone(), s.id.clone()]);
            continue;
        }
        let mark = if chosen { '*' } else { ' ' };
        if s.id == s.name {
            let _ = writeln!(out, "{mark} {}", s.name);
        } else {
            let _ = writeln!(out, "{mark} {}  ({})", s.name, s.id);
        }
    }
    if let Some(grid) = grid {
        let _ = writeln!(out, "{grid}");
    }
    Ok(())
}

/// `axl scope use <name>`: the scope the selected server's requests name from now on.
pub async fn scope_use(
    home: &Path,
    env: &ClientEnv,
    name: &str,
    out: &mut dyn Write,
) -> Result<(), ClientError> {
    let dir = AxlDir::new(home);
    let (target, scopes) = granted(&dir, env).await?;
    let scope = pick(&scopes, name, &target.server)?;
    let mut cfg = read_config(&dir)?;
    cfg.set_scope(&target.server, Some(scope.name.clone()))?;
    save_config(&dir, &cfg)?;
    let _ = writeln!(
        out,
        "{} now uses scope {}. Restart your harnesses so their sessions use it.",
        target.server, scope.name
    );
    Ok(())
}

/// `axl scope bind <name>`: binds the repository `cwd` is in (its git top level, else
/// `cwd`) to the selected server and scope `name` in `~/.axl/projects.toml`, so its bridge
/// and hooks use them whatever the current server is.
pub async fn scope_bind(
    home: &Path,
    env: &ClientEnv,
    cwd: &Path,
    name: &str,
    out: &mut dyn Write,
) -> Result<(), ClientError> {
    let dir = AxlDir::new(home);
    let (target, scopes) = granted(&dir, env).await?;
    let scope = pick(&scopes, name, &target.server)?;
    let root = crate::bridge::project::project_root(cwd);
    let root = root.canonicalize().unwrap_or(root);
    let key = root.to_string_lossy().into_owned();
    let mut projects = load_local_projects(&dir).map_err(|e| {
        usage(format!(
            "cannot read {}: {e}; fix or remove it first",
            dir.local_projects_path().display()
        ))
    })?;
    projects.repos.insert(
        key.clone(),
        RepoBinding {
            server: target.server.clone(),
            scope: scope.name.clone(),
        },
    );
    save_local_projects(&dir, &projects)?;
    let _ = writeln!(
        out,
        "Bound {key} to {} scope {}. Restart sessions in it so they use it.",
        target.server, scope.name
    );
    Ok(())
}

/// The error for a `--server` naming no configured server, or `None` when it is fine (or
/// the config cannot be read, which the command itself reports).
pub fn check_selected_server(home: &Path, name: &str) -> Option<ClientError> {
    let cfg = load_config(&AxlDir::new(home)).ok()?;
    cfg.url_of(name.trim())
        .err()
        .map(|_| unknown_server(&cfg, name.trim()))
}
