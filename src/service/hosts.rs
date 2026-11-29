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
use crate::store::{HOST_RECENT, HostRename, HostUse, Store, StoreError, host_taken_by};

#[derive(Debug, thiserror::Error)]
pub enum HostError {
    /// Another machine already uses the name; the text says which and what to do.
    #[error("{0}")]
    Taken(String),
    /// Not a usable machine name.
    #[error("{0}")]
    Invalid(String),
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

    /// `Ok` when no machine other than `except` uses `host`; otherwise `Taken`, naming the
    /// token(s) that do.
    pub async fn check(&self, host: &str, except: Option<TokenId>) -> Result<(), HostError> {
        let uses = self.store.host_uses(self.since()).await?;
        let taken = host_taken_by(&uses, host, except, self.since());
        if taken.is_empty() {
            return Ok(());
        }
        // No token labels: enrollment answers this before anyone has proved anything, so
        // it says only that the name is taken. The Machines page names the tokens.
        Err(HostError::Taken(format!(
            "another machine already uses the host name {host}; choose another name, or, if \
             that was this machine before, revoke its old token on the Tokens page"
        )))
    }

    /// Per live token, the hosts it reports and the ones it shares with another token.
    pub async fn machines(&self) -> Result<HashMap<TokenId, MachineHosts>, HostError> {
        let since = self.since();
        let uses: Vec<HostUse> = self
            .store
            .host_uses(since)
            .await?
            .into_iter()
            .filter(|u| !u.renamed_from)
            .collect();
        let labels: HashMap<TokenId, String> = self
            .store
            .list_tokens()
            .await?
            .into_iter()
            .map(|t| (t.id, t.label))
            .collect();
        let mut by_host: BTreeMap<&str, Vec<TokenId>> = BTreeMap::new();
        for u in &uses {
            by_host.entry(&u.host).or_default().push(u.token);
        }
        let mut out: HashMap<TokenId, MachineHosts> = HashMap::new();
        for u in &uses {
            let entry = out.entry(u.token).or_insert_with(|| MachineHosts {
                hosts: Vec::new(),
                clashes: Vec::new(),
            });
            entry.hosts.push((u.host.clone(), u.last_seen));
            let others: Vec<String> = by_host[u.host.as_str()]
                .iter()
                .filter(|t| **t != u.token)
                .map(|t| labels.get(t).cloned().unwrap_or_else(|| t.to_string()))
                .collect();
            if !others.is_empty() {
                entry.clashes.push((u.host.clone(), others));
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
}
