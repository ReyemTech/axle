//! [`StoreCache`]: short-lived copies of the settings rows and each host's `account_limits`,
//! which nearly every API call and background pass reads and which change rarely.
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

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Mutex};

use time::{Duration, OffsetDateTime};

use super::AccountLimit;
use crate::clock::Clock;
use crate::settings::{SettingScope, StoredSetting};

/// How long a settings read is reused without a write from this process.
pub const SETTINGS_TTL: Duration = Duration::seconds(30);

/// How long one host's `account_limits` read is reused without a write from this process.
pub const LIMITS_TTL: Duration = Duration::seconds(60);

/// What a settings entry holds: one scope's rows, or every scope's (`all_settings`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum SettingsKey {
    Scope(SettingScope),
    All,
}

#[derive(Debug, Clone)]
enum SettingsRows {
    Scope(Vec<StoredSetting>),
    All(Vec<(SettingScope, StoredSetting)>),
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
        if generation == self.generation {
            self.entries.insert(key, (now, value));
        }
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
        }
    }

    /// `scope`'s cached rows, or the ticket to store them with.
    pub fn settings(&self, scope: SettingScope) -> Result<Vec<StoredSetting>, Ticket> {
        let now = self.clock.now();
        match lock(&self.settings).get(&SettingsKey::Scope(scope), now) {
            Lookup::Hit(SettingsRows::Scope(rows)) => Ok(rows),
            Lookup::Hit(SettingsRows::All(_)) => unreachable!("keyed by scope"),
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
            Lookup::Hit(SettingsRows::Scope(_)) => unreachable!("keyed as all"),
            Lookup::Miss(g) => Err(Ticket(g)),
        }
    }

    pub fn put_all_settings(&self, rows: Vec<(SettingScope, StoredSetting)>, ticket: Ticket) {
        let now = self.clock.now();
        lock(&self.settings).put(SettingsKey::All, SettingsRows::All(rows), ticket.0, now);
    }

    /// Drops every cached settings read.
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
