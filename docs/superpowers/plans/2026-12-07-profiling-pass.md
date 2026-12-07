# Profiling pass: plan

Design: `docs/superpowers/specs/2026-12-07-profiling-pass-design.md`. Task `axl-d27afaa4`.

1. **Store surface.** `DbStats`, `AcquireObserver` and `GROWING_TABLES` in
   `src/store/metrics.rs`; `db_stats` and `observe_pool_acquire` on the `Store` trait, both
   backends (`metrics.rs` bodies, `scoped_pool.rs` acquire timing), `metered.rs`,
   `tests/common/pausing_store.rs`. `store_matrix!` test in `tests/store_metrics.rs`.
2. **Metrics.** `axl_db_pool_connections`, `axl_db_pool_acquire_seconds`,
   `axl_table_rows`, `axl_sqlite_wal_bytes` in `src/metrics.rs`, read in `Metrics::scrape`
   (rows at most every 50 s). The metered store installs the acquire observer. Test in
   `tests/metrics.rs`. Docs in `docs/configuration.md`.
   Commit: `feat(metrics): pool, table-size and WAL gauges`.
3. **Harness.** Metrics listener, scrapes, histogram diffs, top-15 and per-minute tables,
   gauges, WAL samples. Commit: `feat(soak): per-query breakdown from the store histograms`.
4. **Checks.** `cargo fmt --check`, clippy with `pg-tests`, `sqlite_scope_lint`,
   `store_scope`, `metrics`, `store_metrics` (SQLite and Postgres).
5. **Measure.** SQLite 150 and 250, Postgres 50 and 100 (120 s steps), one 15-minute SQLite
   soak at 150. Outputs stay in the session scratchpad, not the repo.
6. **Findings** into the design doc. Commit: `docs: profiling pass design and findings`.
