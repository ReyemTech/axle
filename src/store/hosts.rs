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
    /// Local projects (`local/<host>/<folder>`) whose machine moved to the new name.
    pub local_projects: u32,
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
        .filter(|u| u.renamed_from || u.last_seen >= since)
        .cloned()
        .collect()
}
