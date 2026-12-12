//! Keeping the stats rollups (`store::rollup`) honest: the leader's reconciler and the
//! rebuild behind `axl stats rebuild`.
//!
//! Writers keep a rollup exact in their own transactions; the reconcile is the safety net.
//! It runs at the leader's start and every [`RECONCILE_EVERY`]: for each domain, from the
//! stored cursor minus [`RECONCILE_MARGIN`] (the buckets holding raw rows received since),
//! or in full when the domain has no state yet or its cell format changed.

use std::sync::Arc;

use time::OffsetDateTime;

use crate::clock::Clock;
use crate::http::Shutdown;
use crate::store::rollup::{RECONCILE_EVERY, RECONCILE_MARGIN, RollupDomain, RollupRebuilt};
use crate::store::{Store, StoreResult};

/// Where `domain`'s next reconcile starts: `None` (a full rebuild) without a state of the
/// current version.
pub async fn reconcile_since(
    store: &dyn Store,
    domain: RollupDomain,
) -> StoreResult<Option<OffsetDateTime>> {
    Ok(match store.rollup_state(domain).await? {
        Some(s) if s.version == domain.version() => Some(
            s.cursor
                .map_or(OffsetDateTime::UNIX_EPOCH, |c| c - RECONCILE_MARGIN),
        ),
        _ => None,
    })
}

/// One reconcile of every domain at `now`.
pub async fn reconcile(
    store: &dyn Store,
    now: OffsetDateTime,
) -> StoreResult<Vec<(RollupDomain, RollupRebuilt)>> {
    let mut out = Vec::new();
    for domain in RollupDomain::ALL {
        let since = reconcile_since(store, domain).await?;
        out.push((domain, store.rebuild_rollup(domain, since, now).await?));
    }
    Ok(out)
}

/// The leader's reconcile loop: once now, then every [`RECONCILE_EVERY`], until `shutdown`
/// (the end of the leader's term).
pub async fn run_reconciler(store: Arc<dyn Store>, clock: Arc<dyn Clock>, shutdown: Shutdown) {
    let mut every = tokio::time::interval(RECONCILE_EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = every.tick() => {
                match reconcile(&*store, clock.now()).await {
                    Ok(done) => {
                        for (domain, r) in done {
                            if r.buckets.is_none() {
                                eprintln!(
                                    "axl: stats: rebuilt the {} rollup ({} rows)",
                                    domain.as_str(),
                                    r.rows
                                );
                            }
                        }
                    }
                    Err(e) => eprintln!("axl: stats: rollup reconcile failed: {e}"),
                }
            }
            () = shutdown.wait() => break,
        }
    }
}
