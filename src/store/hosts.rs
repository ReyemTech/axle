//! Machine names (`docs/superpowers/specs/2026-11-29-machine-names-design.md`): which token
//! reports which host name, and renaming one machine's agents to a new host.
//!
//! **A machine is a token.** Every enrollment (`axl login`, `axl install`) mints one token for
//! the machine that asked, the CLI keeps it in `~/.axl/token`, and every session records the
//! token that registered it. So "this machine's agents" are the agents whose sessions
//! authenticate with this machine's token, and "two machines report the same host" means two
//! live tokens have sessions on agents with that host.

use time::{Duration, OffsetDateTime};

use crate::domain::{AgentId, TokenId};

/// How far back a session counts as "recent" for the clash check and the Machines page.
pub const HOST_RECENT: Duration = Duration::days(14);

/// One machine's use of a host name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostUse {
    pub host: String,
    /// The live (unrevoked) token whose sessions report it.
    pub token: TokenId,
    /// The newest heartbeat of those sessions.
    pub last_seen: OffsetDateTime,
    /// The name is one this token's machine was renamed away from: the old label still
    /// resolves to its agents, so another machine must not take it.
    pub renamed_from: bool,
    /// For `renamed_from`: the host name the old label now resolves to.
    pub renamed_to: Option<String>,
}

/// One agent a rename moved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenamedAgent {
    /// The agent under the old host name.
    pub from: AgentId,
    /// The agent under the new host name.
    pub to: AgentId,
    /// Another machine (a live token whose sessions overlap this one's) also uses `from`:
    /// it keeps its identity and only this machine's sessions and claims moved, instead of
    /// folding `from` into `to`.
    pub shared: bool,
}

/// What `Store::rename_host` did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostRename {
    pub agents: Vec<RenamedAgent>,
    /// Local projects (`local/<host>/<folder>`) the new name now finds through a folder alias.
    pub local_projects: u32,
}

/// What `Store::release_host` did: the reservation a rename left on a name, released for
/// another machine (`axl host rename <name> --reclaim`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostRelease {
    /// The folded agents that held the name, now under a retired name (`<host>~retired-<id>`)
    /// with their id, fold and history unchanged.
    pub agents: Vec<AgentId>,
    /// The host names the released name led to, sorted.
    pub renamed_to: Vec<String>,
    /// Local projects that were found under the name (`local_host`), now under a retired
    /// name, with a folder alias under each of `renamed_to` so the renamed machine finds them.
    pub projects: Vec<crate::domain::ProjectId>,
    /// Set when the release was refused and nothing changed: retiring the name's route to a
    /// project would leave a live machine that works in it without a route under the name
    /// its rename leads to (another project holds that folder there).
    pub blocked: Option<ReleaseBlock>,
}

/// Why `Store::release_host` refused (see `HostRelease::blocked`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseBlock {
    /// The label of the machine's token that would lose its route.
    pub machine: String,
    /// The key of the project it would no longer reach.
    pub project: String,
    /// The name the machine was renamed to, where another project holds the folder.
    pub renamed_to: String,
}

/// The live token `token` stands for: itself, or (a re-login on the same machine) the token
/// that replaced it, followed to the end of the chain.
pub fn machine_of(
    token: TokenId,
    replaced_by: &std::collections::HashMap<TokenId, TokenId>,
) -> TokenId {
    let mut at = token;
    // A chain is at most as long as the map; anything longer is a cycle.
    for _ in 0..=replaced_by.len() {
        match replaced_by.get(&at) {
            Some(next) if *next != at => at = *next,
            _ => break,
        }
    }
    at
}

/// The tokens other than `except` that use `host` (live sessions since `since`, or a name
/// they were renamed away from), from `Store::host_uses`.
pub fn host_taken_by(
    uses: &[HostUse],
    host: &str,
    except: Option<TokenId>,
    since: OffsetDateTime,
) -> Vec<HostUse> {
    uses.iter()
        .filter(|u| u.host == host && Some(u.token) != except)
        // A renamed-away name stays reserved while its redirect exists, even after the
        // renamed machine's token is revoked: its old label still resolves to that agent.
        .filter(|u| u.renamed_from || u.last_seen >= since)
        .cloned()
        .collect()
}
