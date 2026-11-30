//! Machine names (`docs/superpowers/specs/2026-11-29-machine-names-design.md`): the clash
//! check that enrollment, login and rename run, the Machines page's view of which token
//! reports which host, and renaming a machine.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use time::OffsetDateTime;

use crate::bridge::sanitize_label;
use crate::clock::Clock;
use crate::domain::TokenId;
use crate::mcp::UNKNOWN;
use crate::store::{
    HOST_RECENT, HostRelease, HostRename, HostUse, Store, StoreError, host_taken_by, machine_of,
};

#[derive(Debug, thiserror::Error)]
pub enum HostError {
    /// Another machine already uses the name; the text says which and what to do.
    #[error("{0}")]
    Taken(String),
    /// Not a usable machine name.
    #[error("{0}")]
    Invalid(String),
    /// `--reclaim` refused: a renamed machine would lose its route to a project (see
    /// `HostRelease::blocked`). Nothing changed.
    #[error("{0}")]
    Unreachable(String),
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// A machine name as the bridge would send it, or why it cannot be one: `unknown` (what an
/// empty name becomes) is refused, since every client without a name shares it.
pub fn machine_name(raw: &str) -> Result<String, HostError> {
    let name = sanitize_label(raw);
    if name == UNKNOWN || raw.trim().is_empty() {
        return Err(HostError::Invalid(
            "name the machine with letters, digits and . _ : @ - (at most 64)".into(),
        ));
    }
    Ok(name)
}

/// One token's row on the Machines page: the host names its sessions report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineHosts {
    /// Host name and newest heartbeat, newest first.
    pub hosts: Vec<(String, OffsetDateTime)>,
    /// Hosts another live token reports too, with those tokens' labels.
    pub clashes: Vec<(String, Vec<String>)>,
}

pub struct HostService {
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
}

impl HostService {
    pub fn new(store: Arc<dyn Store>, clock: Arc<dyn Clock>) -> Self {
        Self { store, clock }
    }

    fn since(&self) -> OffsetDateTime {
        self.clock.now() - HOST_RECENT
    }

    /// Each token mapped to its machine: itself, or (after re-logins on the same machine)
    /// the token that replaced it last. Labels by token too.
    async fn tokens(
        &self,
    ) -> Result<(HashMap<TokenId, TokenId>, HashMap<TokenId, String>), HostError> {
        let tokens = self.store.list_tokens().await?;
        let replaced: HashMap<TokenId, TokenId> = tokens
            .iter()
            .filter_map(|t| t.replaced_by.map(|r| (t.id, r)))
            .collect();
        let machine = tokens
            .iter()
            .map(|t| (t.id, machine_of(t.id, &replaced)))
            .collect();
        let labels = tokens.into_iter().map(|t| (t.id, t.label)).collect();
        Ok((machine, labels))
    }

    /// Who else holds `host`, if anyone: a machine using it (`Active`, which wins), or only
    /// the reservation a rename left (`Renamed`, with the name it now leads to). A token
    /// `except` replaced (an earlier login of the same machine) is the same machine.
    async fn clash(&self, host: &str, except: Option<TokenId>) -> Result<Option<Clash>, HostError> {
        let since = self.since();
        let uses = self.store.host_uses(since).await?;
        let (machine, _) = self.tokens().await?;
        let of = |t: TokenId| machine.get(&t).copied().unwrap_or(t);
        let me = except.map(of);
        let taken: Vec<HostUse> = host_taken_by(&uses, host, None, since)
            .into_iter()
            .filter(|u| Some(of(u.token)) != me)
            .collect();
        if taken.iter().any(|u| !u.renamed_from) {
            return Ok(Some(Clash::Active));
        }
        Ok(taken
            .into_iter()
            .find_map(|u| u.renamed_to)
            .map(Clash::Renamed))
    }

    /// `Ok` when no machine other than `except`'s uses `host`; otherwise `Taken`. A token
    /// `except` replaced (an earlier login of the same machine) is the same machine.
    pub async fn check(&self, host: &str, except: Option<TokenId>) -> Result<(), HostError> {
        // No token labels: enrollment answers this before anyone has proved anything, so
        // it says only that the name is taken. The Machines page names the tokens.
        match self.clash(host, except).await? {
            None => Ok(()),
            Some(Clash::Renamed(to)) => Err(HostError::Taken(format!(
                "the host name {host} is reserved: a machine was renamed from {host} to {to}, \
                 and {host} still leads to that machine's agents; choose another name, or, as \
                 the owner, release it for this machine with axl host rename {host} --reclaim"
            ))),
            Some(Clash::Active) => Err(HostError::Taken(format!(
                "another machine already uses the host name {host}; choose another name, or, \
                 if that was this machine before, revoke its old token on the Tokens page"
            ))),
        }
    }

    /// Records that `new_token` (plaintext) replaced `old` on the same machine: a re-login
    /// that presented `old`. The old token is not revoked, since running bridges hold
    /// sessions that belong to it; it only stops counting as another machine.
    pub async fn replaced(&self, old: TokenId, new_token: &str) -> Result<(), HostError> {
        self.store
            .replace_token(old, &crate::service::auth::hash(new_token))
            .await?;
        Ok(())
    }

    /// Per machine (its newest token), the hosts it reports and the ones another machine
    /// reports too. Uses of a replaced token count as its replacement's.
    pub async fn machines(&self) -> Result<HashMap<TokenId, MachineHosts>, HostError> {
        let since = self.since();
        let (machine, labels) = self.tokens().await?;
        let of = |t: TokenId| machine.get(&t).copied().unwrap_or(t);
        let mut seen: BTreeMap<(String, TokenId), OffsetDateTime> = BTreeMap::new();
        for u in self.store.host_uses(since).await? {
            if u.renamed_from {
                continue;
            }
            let at = seen.entry((u.host, of(u.token))).or_insert(u.last_seen);
            *at = (*at).max(u.last_seen);
        }
        let mut by_host: BTreeMap<&str, Vec<TokenId>> = BTreeMap::new();
        for (host, token) in seen.keys() {
            by_host.entry(host).or_default().push(*token);
        }
        let mut out: HashMap<TokenId, MachineHosts> = HashMap::new();
        for ((host, token), last_seen) in &seen {
            let entry = out.entry(*token).or_insert_with(|| MachineHosts {
                hosts: Vec::new(),
                clashes: Vec::new(),
            });
            entry.hosts.push((host.clone(), *last_seen));
            let others: Vec<String> = by_host[host.as_str()]
                .iter()
                .filter(|t| *t != token)
                .map(|t| labels.get(t).cloned().unwrap_or_else(|| t.to_string()))
                .collect();
            if !others.is_empty() {
                entry.clashes.push((host.clone(), others));
            }
        }
        for m in out.values_mut() {
            m.hosts
                .sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        }
        Ok(out)
    }

    /// Renames the machine `token` to `to` (sanitized): refused when another machine uses
    /// `to`, otherwise every agent of this machine moves to the new name (see
    /// `Store::rename_host`). Returns the name used and what moved.
    pub async fn rename(
        &self,
        token: TokenId,
        to: &str,
    ) -> Result<(String, HostRename), HostError> {
        let to = machine_name(to)?;
        self.check(&to, Some(token)).await?;
        let done = self.store.rename_host(token, &to, self.clock.now()).await?;
        Ok((to, done))
    }

    /// As `rename`, after releasing the reservation another machine's rename left on `to`
    /// (`axl host rename <name> --reclaim`, owner-approved): see `Store::release_host`. A
    /// name another machine actively uses is still refused, and nothing is released. Returns
    /// what was released too (empty when nothing held the name).
    pub async fn rename_reclaiming(
        &self,
        token: TokenId,
        to: &str,
    ) -> Result<(String, HostRename, HostRelease), HostError> {
        let to = machine_name(to)?;
        let released = match self.clash(&to, Some(token)).await? {
            Some(Clash::Active) => {
                // The same refusal as without `--reclaim`.
                self.check(&to, Some(token)).await?;
                HostRelease::default()
            }
            Some(Clash::Renamed(_)) => {
                let released = self
                    .store
                    .release_host(token, &to, self.clock.now())
                    .await?;
                if let Some(b) = &released.blocked {
                    return Err(HostError::Unreachable(format!(
                        "cannot reclaim the host name {to}: machine {machine} still works in \
                         project {project} under its old name {to}, and under its new name \
                         {renamed} another project holds that folder, so it would lose its \
                         project; choose another name, or revoke that machine's token on the \
                         Tokens page first; nothing was changed",
                        machine = b.machine,
                        project = b.project,
                        renamed = b.renamed_to,
                    )));
                }
                released
            }
            None => HostRelease::default(),
        };
        let (to, done) = self.rename(token, &to).await?;
        Ok((to, done, released))
    }
}

/// Who else holds a host name (see `HostService::clash`).
enum Clash {
    /// Another machine's sessions use it.
    Active,
    /// Only a rename's reservation: the name still leads to the agents now named this.
    Renamed(String),
}
