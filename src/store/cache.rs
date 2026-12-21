//! [`StoreCache`]: short-lived copies of the settings rows, the server settings, each host's
//! `account_limits`, and the identity rows (projects and agents), which nearly every
//! API call, page and background pass reads and which change rarely.
//!
//! `AppState::new` gives one to its [`MeteredStore`](super::metered::MeteredStore), so the
//! cache belongs to one scope's store: two scopes never share an entry. The store serves
//! `list_settings`, `all_settings` and `account_limits(Some(host))` from it, and clears it
//! after each write that can change them in this process (`put_setting`, `adopt_project`,
//! which carries a folded project's settings, `record_account_limits`,
//! `sweep_account_limits` and `archive_import`), so a reader in this process sees its own
//! writes at once. `SettingsChanged` on the event bus clears the settings too (see
//! `service::settings::spawn_cache_subscriber`).
//!
//! Writes this process cannot see (another replica, a direct database edit) are bounded by
//! the time-to-live: [`SETTINGS_TTL`] and [`LIMITS_TTL`], read from the injected clock.
//!
//! A read that misses records the cache's generation before it goes to the database and
//! keeps its rows only if no write cleared the cache meanwhile, so a read that raced a write
//! never stores the rows from before it.

//! The identity part ([`IdentityKey`]) holds what resolving a caller and labelling a page
//! read over and over: projects by id, key and local folder, the project list, agents by id
//! and by `(project, host, harness)`. Only rows that exist are kept, so creating
//! a project or an agent never leaves a stale "not found" behind; creating one clears only
//! the project list. Every write that can change an existing identity row in this process
//! (a project rename, adoption or merge, a host rename or release, token replacement or
//! revocation, an archive import) clears the whole identity part. Sessions are never cached:
//! their turn, wake and presence fields change on every beat. Tokens and host aliases are never
//! cached either: a revocation must refuse the very next request, and an alias follows the
//! token's machine family, which a re-login in any process changes.
//!
//! Each map holds at most [`MAX_ENTRIES`]; past it the expired entries go, then all of them,
//! so keys taken from request headers cannot grow it without bound.
//!
use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Mutex};

use time::{Duration, OffsetDateTime};

use super::AccountLimit;
use crate::clock::Clock;
use crate::domain::{Agent, AgentId, Project, ProjectId, ServerSettings};
use crate::settings::{SettingScope, StoredSetting};

/// How long a settings read is reused without a write from this process.
pub const SETTINGS_TTL: Duration = Duration::seconds(30);

/// How long one host's `account_limits` read is reused without a write from this process.
pub const LIMITS_TTL: Duration = Duration::seconds(60);

/// How long an identity row is reused without a write from this process.
pub const IDENTITY_TTL: Duration = Duration::seconds(30);

/// Most entries one map holds (see the module docs).
pub const MAX_ENTRIES: usize = 4096;

/// What an identity entry is: the store read it answers, with that read's arguments. The
/// cache belongs to one scope's store, so every key is within that scope.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum IdentityKey {
    /// `get_project(id)`.
    Project(ProjectId),
    /// `get_project_by_key(key)`, and `upsert_project(key, ..)` once it exists.
    ProjectByKey(String),
    /// `find_local_project(host, folder)`.
    LocalProject { host: String, folder: String },
    /// `local_project(host, folder, key, ..)` once it exists.
    LocalUpsert {
        host: String,
        folder: String,
        key: String,
    },
    /// `get_agent(id)`.
    Agent(AgentId),
    /// `upsert_agent(project, host, harness, ..)` once it exists.
    AgentByName {
        project: Option<ProjectId>,
        host: String,
        harness: String,
    },
}

/// An identity entry's value.
#[derive(Debug, Clone)]
pub enum IdentityRow {
    Project(Project),
    Agent(Agent),
}

/// What a settings entry holds: one scope's rows, or every scope's (`all_settings`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum SettingsKey {
    Scope(SettingScope),
    All,
    Server,
    /// `live_config_snapshots`: the config file layers.
    Layers,
}

#[derive(Debug, Clone)]
enum SettingsRows {
    Scope(Vec<StoredSetting>),
    All(Vec<(SettingScope, StoredSetting)>),
    Server(ServerSettings),
    Layers(Vec<super::ConfigSnapshot>),
}

/// The outcome of a lookup: the cached value, or the generation a miss must hand back to
/// [`TtlMap::put`].
enum Lookup<V> {
    Hit(V),
    Miss(u64),
}

/// Entries that expire `ttl` after they were stored, all cleared at once by a write.
struct TtlMap<K, V> {
    ttl: Duration,
    /// Bumped by every clear; a miss's `put` with an older generation is dropped.
    generation: u64,
    entries: HashMap<K, (OffsetDateTime, V)>,
}

impl<K: Eq + Hash, V: Clone> TtlMap<K, V> {
    fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            generation: 0,
            entries: HashMap::new(),
        }
    }

    /// A fresh entry: stored at or before `now`, less than `ttl` ago. A clock that moved
    /// back past the entry counts as stale.
    fn get(&self, key: &K, now: OffsetDateTime) -> Lookup<V> {
        match self.entries.get(key) {
            Some((at, v)) if *at <= now && now - *at < self.ttl => Lookup::Hit(v.clone()),
            _ => Lookup::Miss(self.generation),
        }
    }

    fn put(&mut self, key: K, value: V, generation: u64, now: OffsetDateTime) {
        if generation != self.generation {
            return;
        }
        if self.entries.len() >= MAX_ENTRIES && !self.entries.contains_key(&key) {
            let ttl = self.ttl;
            self.entries
                .retain(|_, (at, _)| *at <= now && now - *at < ttl);
            if self.entries.len() >= MAX_ENTRIES {
                self.entries.clear();
            }
        }
        self.entries.insert(key, (now, value));
    }

    fn clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.entries.clear();
    }
}

/// One scope's cached settings and account limits (see the module docs).
pub struct StoreCache {
    clock: Arc<dyn Clock>,
    settings: Mutex<TtlMap<SettingsKey, SettingsRows>>,
    limits: Mutex<TtlMap<String, Vec<AccountLimit>>>,
    identity: Mutex<TtlMap<IdentityKey, IdentityRow>>,
    /// `list_projects`, apart from `identity`: creating a project clears only this.
    projects: Mutex<TtlMap<(), Vec<Project>>>,
}

/// A miss: where to store what the database returned.
#[derive(Debug, Clone, Copy)]
pub struct Ticket(u64);

impl StoreCache {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            settings: Mutex::new(TtlMap::new(SETTINGS_TTL)),
            limits: Mutex::new(TtlMap::new(LIMITS_TTL)),
            identity: Mutex::new(TtlMap::new(IDENTITY_TTL)),
            projects: Mutex::new(TtlMap::new(IDENTITY_TTL)),
        }
    }

    /// `scope`'s cached rows, or the ticket to store them with.
    pub fn settings(&self, scope: SettingScope) -> Result<Vec<StoredSetting>, Ticket> {
        let now = self.clock.now();
        match lock(&self.settings).get(&SettingsKey::Scope(scope), now) {
            Lookup::Hit(SettingsRows::Scope(rows)) => Ok(rows),
            Lookup::Hit(_) => unreachable!("keyed by scope"),
            Lookup::Miss(g) => Err(Ticket(g)),
        }
    }

    pub fn put_settings(&self, scope: SettingScope, rows: Vec<StoredSetting>, ticket: Ticket) {
        let now = self.clock.now();
        lock(&self.settings).put(
            SettingsKey::Scope(scope),
            SettingsRows::Scope(rows),
            ticket.0,
            now,
        );
    }

    /// Every scope's cached rows (`all_settings`), or the ticket to store them with.
    pub fn all_settings(&self) -> Result<Vec<(SettingScope, StoredSetting)>, Ticket> {
        let now = self.clock.now();
        match lock(&self.settings).get(&SettingsKey::All, now) {
            Lookup::Hit(SettingsRows::All(rows)) => Ok(rows),
            Lookup::Hit(_) => unreachable!("keyed as all"),
            Lookup::Miss(g) => Err(Ticket(g)),
        }
    }

    pub fn put_all_settings(&self, rows: Vec<(SettingScope, StoredSetting)>, ticket: Ticket) {
        let now = self.clock.now();
        lock(&self.settings).put(SettingsKey::All, SettingsRows::All(rows), ticket.0, now);
    }

    /// The cached server settings, or the ticket to store them with.
    pub fn server_settings(&self) -> Result<ServerSettings, Ticket> {
        let now = self.clock.now();
        match lock(&self.settings).get(&SettingsKey::Server, now) {
            Lookup::Hit(SettingsRows::Server(s)) => Ok(s),
            Lookup::Hit(_) => unreachable!("keyed as server"),
            Lookup::Miss(g) => Err(Ticket(g)),
        }
    }

    pub fn put_server_settings(&self, s: ServerSettings, ticket: Ticket) {
        let now = self.clock.now();
        lock(&self.settings).put(SettingsKey::Server, SettingsRows::Server(s), ticket.0, now);
    }

    /// The cached config file layers (`live_config_snapshots`), or the ticket to store them
    /// with.
    pub fn config_layers(&self) -> Result<Vec<super::ConfigSnapshot>, Ticket> {
        let now = self.clock.now();
        match lock(&self.settings).get(&SettingsKey::Layers, now) {
            Lookup::Hit(SettingsRows::Layers(rows)) => Ok(rows),
            Lookup::Hit(_) => unreachable!("keyed as layers"),
            Lookup::Miss(g) => Err(Ticket(g)),
        }
    }

    pub fn put_config_layers(&self, rows: Vec<super::ConfigSnapshot>, ticket: Ticket) {
        let now = self.clock.now();
        lock(&self.settings).put(
            SettingsKey::Layers,
            SettingsRows::Layers(rows),
            ticket.0,
            now,
        );
    }

    /// Drops every cached settings read (the server settings too).
    pub fn clear_settings(&self) {
        lock(&self.settings).clear();
    }

    /// `host`'s cached `account_limits`, or the ticket to store them with.
    pub fn limits(&self, host: &str) -> Result<Vec<AccountLimit>, Ticket> {
        let now = self.clock.now();
        match lock(&self.limits).get(&host.to_string(), now) {
            Lookup::Hit(rows) => Ok(rows),
            Lookup::Miss(g) => Err(Ticket(g)),
        }
    }

    pub fn put_limits(&self, host: &str, rows: Vec<AccountLimit>, ticket: Ticket) {
        let now = self.clock.now();
        lock(&self.limits).put(host.to_string(), rows, ticket.0, now);
    }

    /// Drops every cached `account_limits` read.
    pub fn clear_limits(&self) {
        lock(&self.limits).clear();
    }

    /// A ticket for identity rows a read is about to fetch, keys not known yet (a list):
    /// a clear while it runs drops what it stores, as for a miss.
    pub fn identity_ticket(&self) -> Ticket {
        Ticket(lock(&self.identity).generation)
    }

    /// The cached identity row for `key`, or the ticket to store it with.
    pub fn identity(&self, key: &IdentityKey) -> Result<IdentityRow, Ticket> {
        let now = self.clock.now();
        match lock(&self.identity).get(key, now) {
            Lookup::Hit(row) => Ok(row),
            Lookup::Miss(g) => Err(Ticket(g)),
        }
    }

    pub fn put_identity(&self, key: IdentityKey, row: IdentityRow, ticket: Ticket) {
        let now = self.clock.now();
        lock(&self.identity).put(key, row, ticket.0, now);
    }

    /// The cached `list_projects`, or the ticket to store it with.
    pub fn projects(&self) -> Result<Vec<Project>, Ticket> {
        let now = self.clock.now();
        match lock(&self.projects).get(&(), now) {
            Lookup::Hit(rows) => Ok(rows),
            Lookup::Miss(g) => Err(Ticket(g)),
        }
    }

    pub fn put_projects(&self, rows: Vec<Project>, ticket: Ticket) {
        let now = self.clock.now();
        lock(&self.projects).put((), rows, ticket.0, now);
    }

    /// Drops the cached project list (a project was created).
    pub fn clear_project_list(&self) {
        lock(&self.projects).clear();
    }

    /// Drops every cached identity row and the project list.
    pub fn clear_identity(&self) {
        lock(&self.identity).clear();
        lock(&self.projects).clear();
    }
}

/// The map behind `m`, even after a panic elsewhere poisoned it (its entries are only ever
/// whole values, so they stay consistent).
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::TestClock;
    use crate::domain::ProjectId;

    const T0: OffsetDateTime = time::macros::datetime!(2026-12-01 12:00 UTC);

    fn row(key: &str) -> StoredSetting {
        StoredSetting {
            key: key.into(),
            value: serde_json::json!(1),
            updated_at: T0,
            updated_by: "human".into(),
        }
    }

    #[test]
    fn entries_expire_after_their_ttl_and_on_a_clock_moved_back() {
        let clock = Arc::new(TestClock::new(T0));
        let cache = StoreCache::new(clock.clone());
        let t = cache.settings(SettingScope::User).unwrap_err();
        cache.put_settings(SettingScope::User, vec![row("a")], t);
        clock.advance(SETTINGS_TTL - Duration::seconds(1));
        assert_eq!(cache.settings(SettingScope::User).unwrap()[0].key, "a");
        clock.advance(Duration::seconds(1));
        assert!(cache.settings(SettingScope::User).is_err());

        let t = cache.settings(SettingScope::User).unwrap_err();
        cache.put_settings(SettingScope::User, vec![row("b")], t);
        clock.advance(-Duration::seconds(5));
        assert!(cache.settings(SettingScope::User).is_err());
    }

    #[test]
    fn scopes_are_separate_and_a_clear_drops_them_all() {
        let cache = StoreCache::new(Arc::new(TestClock::new(T0)));
        let p = SettingScope::Project(ProjectId::new());
        let t = cache.settings(p).unwrap_err();
        cache.put_settings(p, vec![row("p")], t);
        assert!(cache.settings(SettingScope::User).is_err());
        assert!(
            cache
                .settings(SettingScope::Project(ProjectId::new()))
                .is_err()
        );
        assert_eq!(cache.settings(p).unwrap()[0].key, "p");
        let t = cache.all_settings().unwrap_err();
        cache.put_all_settings(vec![(p, row("p"))], t);
        assert_eq!(cache.all_settings().unwrap().len(), 1);
        cache.clear_settings();
        assert!(cache.settings(p).is_err());
        assert!(cache.all_settings().is_err());
    }

    #[test]
    fn a_read_that_raced_a_write_is_not_kept() {
        let cache = StoreCache::new(Arc::new(TestClock::new(T0)));
        let before = cache.settings(SettingScope::User).unwrap_err();
        cache.clear_settings();
        cache.put_settings(SettingScope::User, vec![row("old")], before);
        assert!(cache.settings(SettingScope::User).is_err());

        let before = cache.limits("mac").unwrap_err();
        cache.clear_limits();
        cache.put_limits("mac", Vec::new(), before);
        assert!(cache.limits("mac").is_err());
        let t = cache.limits("mac").unwrap_err();
        cache.put_limits("mac", Vec::new(), t);
        assert!(cache.limits("mac").is_ok());
        assert!(cache.limits("studio").is_err());
    }

    fn project(name: &str) -> Project {
        Project {
            id: ProjectId::new(),
            key: format!("github.com/acme/{name}"),
            display_name: name.into(),
            created_at: T0,
            local_host: None,
            adopt_key: None,
            source: crate::domain::ProjectSource::AgentCheckout,
            hidden_at: None,
            app_visible: None,
        }
    }

    #[test]
    fn identity_entries_are_keyed_apart_and_a_raced_read_is_not_kept() {
        let cache = StoreCache::new(Arc::new(TestClock::new(T0)));
        let a = project("a");
        let key = IdentityKey::Project(a.id);
        let t = cache.identity(&key).unwrap_err();
        cache.put_identity(key.clone(), IdentityRow::Project(a.clone()), t);
        assert!(matches!(cache.identity(&key), Ok(IdentityRow::Project(p)) if p == a));
        // Another id, the same key text under another kind: misses.
        assert!(
            cache
                .identity(&IdentityKey::Project(ProjectId::new()))
                .is_err()
        );
        assert!(
            cache
                .identity(&IdentityKey::ProjectByKey(a.id.to_string()))
                .is_err()
        );
        // A read that raced a clear is dropped.
        let before = cache
            .identity(&IdentityKey::ProjectByKey(a.key.clone()))
            .unwrap_err();
        cache.clear_identity();
        cache.put_identity(
            IdentityKey::ProjectByKey(a.key.clone()),
            IdentityRow::Project(a.clone()),
            before,
        );
        assert!(cache.identity(&IdentityKey::ProjectByKey(a.key)).is_err());
        assert!(cache.identity(&key).is_err());
    }

    #[test]
    fn the_project_list_clears_alone_or_with_the_identity_rows() {
        let cache = StoreCache::new(Arc::new(TestClock::new(T0)));
        let a = project("a");
        let key = IdentityKey::Project(a.id);
        let t = cache.identity(&key).unwrap_err();
        cache.put_identity(key.clone(), IdentityRow::Project(a.clone()), t);
        let t = cache.projects().unwrap_err();
        cache.put_projects(vec![a.clone()], t);
        cache.clear_project_list();
        assert!(cache.projects().is_err());
        assert!(cache.identity(&key).is_ok());
        let t = cache.projects().unwrap_err();
        cache.put_projects(vec![a], t);
        cache.clear_identity();
        assert!(cache.projects().is_err());
        assert!(cache.identity(&key).is_err());
    }

    #[test]
    fn a_full_map_drops_expired_entries_then_everything() {
        let clock = Arc::new(TestClock::new(T0));
        let cache = StoreCache::new(clock.clone());
        let alias = |_: usize| IdentityKey::Project(ProjectId::new());
        let first = alias(0);
        let t = cache.identity(&first).unwrap_err();
        cache.put_identity(first.clone(), IdentityRow::Project(project("p")), t);
        clock.advance(IDENTITY_TTL);
        for i in 1..MAX_ENTRIES {
            let t = cache.identity(&first).unwrap_err();
            cache.put_identity(alias(i), IdentityRow::Project(project("p")), t);
        }
        let len = |c: &StoreCache| lock(&c.identity).entries.len();
        assert_eq!(len(&cache), MAX_ENTRIES);
        // Full: the expired first entry goes, the fresh ones stay.
        let t = cache.identity(&first).unwrap_err();
        cache.put_identity(alias(MAX_ENTRIES), IdentityRow::Project(project("p")), t);
        assert_eq!(len(&cache), MAX_ENTRIES);
        // Full of fresh entries: all go.
        let t = cache.identity(&first).unwrap_err();
        cache.put_identity(
            alias(MAX_ENTRIES + 1),
            IdentityRow::Project(project("p")),
            t,
        );
        assert_eq!(len(&cache), 1);
    }

    #[test]
    fn limits_live_for_their_own_ttl() {
        let clock = Arc::new(TestClock::new(T0));
        let cache = StoreCache::new(clock.clone());
        let t = cache.limits("mac").unwrap_err();
        cache.put_limits("mac", Vec::new(), t);
        clock.advance(SETTINGS_TTL);
        assert!(cache.limits("mac").is_ok());
        clock.advance(LIMITS_TTL - SETTINGS_TTL);
        assert!(cache.limits("mac").is_err());
        // Settings and limits clear separately.
        let t = cache.limits("mac").unwrap_err();
        cache.put_limits("mac", Vec::new(), t);
        cache.clear_settings();
        assert!(cache.limits("mac").is_ok());
    }
}
