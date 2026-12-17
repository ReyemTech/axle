# Local build speed and workspace split

**Status:** design proposal; no production code or test files are changed by this task.

## Findings and measurements

The inspected checkout is a single `axle-mcp` package. It has 202 top-level Rust files under `tests/`, which Cargo compiles as integration-test targets, and 296 Rust test/support files across `tests/`; `tests/ui/main.rs` is an example of grouping related tests as modules in one target. The source tree has 767 Rust files across `src/` and `tests/`.

On the inspected Linux builder (x86_64-unknown-linux-gnu, Rust/Cargo 1.100.1, Homebrew toolchain), the shell had no visible `CARGO_INCREMENTAL`, `RUSTFLAGS`, or target-dir override, and the repository had no `.cargo/config.toml`. Thus the effective Cargo default is incremental compilation enabled for dev/test profiles unless the invoking harness overrides it. This does not establish the setting on every agent slot: check the actual process environment and Cargo config (`cargo -vV`, `cargo metadata`, `env | grep '^CARGO'`) on each runner. The repository has a target sweeper (`scripts/sweep-target.sh`), evidence that target disk use is managed, but no checked-in rationale for globally setting incremental off. Keep CI's settings unchanged.

A cold baseline `cargo build` was started from an empty worktree target on this host. The exec session produced compile progress for about three minutes, then `pgrep -x cargo` showed no Cargo process and no completion or `/usr/bin/time` output arrived. A retry against the partially populated 1.6 GiB target similarly left no Cargo process or timing output; both sessions had to be interrupted. Therefore no valid cold or warm elapsed time is available from this environment, and the partial target size is not comparable to a completed build. No reliable incremental on/off edit-cycle comparison was completed, and no `cargo test --no-run` baseline was obtained. Do not infer a speedup from Cargo defaults. Repeat measurements on a dedicated, otherwise idle slot using the same source and cache state: cold `cargo build`, cold `cargo test --no-run`, then at least three warm cycles touching a representative Rust module and running its focused test. Compare `CARGO_INCREMENTAL=0` against `=1`; record median wall time and `du -sh target` growth. Restore source after each cycle and separate caches (`CARGO_TARGET_DIR`) when comparing settings so artifacts cannot contaminate the result. Shared target locks serialize Cargo invocations; do not run two benchmark configurations concurrently against one target directory.

No `ld.lld`, `lld`, or `mold` executable was available on PATH on this builder, so linker timing and installation effects are unmeasured. Keep the platform linker as default. A future opt-in experiment can use a separate target directory and Cargo's target-specific linker configuration after installing an approved linker; do not add a global linker setting until measured on Linux and macOS. Changing linker flags invalidates artifacts and can make the first build slower.

## Local settings recommendation

Do not commit a blanket `CARGO_INCREMENTAL=1` override until a per-slot measurement demonstrates a useful warm-cycle improvement and acceptable disk growth. Cargo's standard local dev/test profile defaults already enable incremental compilation; first remove any builder-level `CARGO_INCREMENTAL=0` override where found, rather than overriding it in project config. Retain a simple per-command opt-out (`CARGO_INCREMENTAL=0 cargo ...`) for disk-constrained environments. Avoid setting incremental globally in CI, where clean isolated builds and cache policy differ.

For faster linking, evaluate `lld` on macOS/Linux or `mold` on Linux only as an explicit developer opt-in, scoped to the target platform and documented with installation instructions and a fallback. Capture link-stage time separately from compile time (Cargo `-vv` command logs and wall clock), using cold `cargo test --no-run` in a fresh target directory for each linker. This task intentionally adds no linker configuration because the candidate binaries were unavailable.

## Test target consolidation

Cargo creates one integration test executable per top-level `tests/*.rs` target (202 currently; other Rust files under subdirectories are support/modules). Each executable links the library and incurs startup/link cost, while individual targets provide isolation, independently selectable names, and parallel execution. `tests/ui/main.rs` already groups UI behavior into modules, showing the pattern.

Recommended follow-up: inventory actual `cargo test -- --list` targets and group only strongly related tests whose shared setup and feature requirements match (for example, protocol/CLI families), using a `main.rs` plus modules. Preserve test names where possible and verify filters, `cfg(feature = "pg-tests")`, environment isolation, and nextest parallelism. Do not consolidate the whole suite in one binary: large monolithic targets reduce parallelism and failure isolation. No test moves are included here because the test tree is concurrently reserved and target/link contribution has not yet been profiled.

## Proposed crate boundaries

Keep `axle-mcp` as the compatibility facade and executable package during migration. Extract crates in dependency order, not by directory mechanically:

```mermaid
flowchart TD
  domain[axle-domain: ids, shared DTOs, clock, errors, event types]
  store[axle-store: Store trait, shared store types]
  sqlite[axle-store-sqlite]
  postgres[axle-store-postgres]
  service[axle-service: rules and orchestration]
  delivery[axle-delivery: delivery engines and GitHub integration]
  web[axle-web: HTTP, MCP, UI]
  cli[axle-cli: binary, bridge, hook, install, daemon]
  domain --> store
  store --> sqlite
  store --> postgres
  domain --> service
  store --> service
  service --> delivery
  service --> web
  delivery --> web
  web --> cli
  delivery --> cli
```

The exact boundaries need dependency-graph validation before implementation. `clock`, shared identifiers/DTOs, event contracts, and error types must sit below both store and service. Store backends depend on the store contract; service owns business rules; delivery engines depend on service/store abstractions; HTTP, MCP, and UI are adapters. CLI, bridge, hook, installer, and daemon code can stay together initially in the existing binary crate to avoid premature extraction. Watch for current cross-layer imports, `pub(crate)` reach-through, macros, embedded migrations/templates/static assets, and initialization cycles. Keep one runtime binary and preserve feature flags during early steps.

## Public API and compatibility

Initially retain the package name `axle-mcp` and re-export moved public modules/types from its `lib.rs`; downstream Rust consumers and internal call sites continue using current paths. Keep `axl`'s command surface, config/environment names, serialization, MCP schemas, and HTTP behavior stable. Do not promise a stable external API until the project explicitly adopts one. New internal crates should expose narrow contracts; avoid re-exporting backend internals through domain or service crates.

## Migration path and acceptance

1. Record `cargo tree`, `cargo metadata`, public exports, features, and embedded-resource paths; add dependency-cycle checks to the design review.
2. Extract dependency-free domain contracts, keeping facade re-exports and running existing tests unchanged.
3. Extract store contract and backends; keep SQLite/Postgres behavior and migration discovery identical.
4. Extract service, then delivery, then web adapters; move one boundary at a time with compatibility re-exports.
5. Leave the binary package in place; remove facade modules only after downstream/import audit and release notes.
6. Compare clean `cargo build`, clean `cargo test --no-run`, and representative warm narrow-edit cycles before/after on the same host/toolchain/cache policy. Accept only if behavior remains covered by the full SQLite suite, CI clippy, Postgres matrix where available, and packaging/embed checks.

Workspace extraction is expected to improve rebuilds when edits are localized to a crate with stable dependencies. It may provide little or no cold-build improvement and can initially cost more due to dependency and metadata rebuilds. Do not state a numeric gain until a prototype is measured; target the narrow-edit loop, with clean build and full test timings as guardrails.
