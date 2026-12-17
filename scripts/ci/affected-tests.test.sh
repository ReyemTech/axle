#!/usr/bin/env bash
# Table test for scripts/ci/affected-tests.sh. Runs in CI (the `changes` job).
#
#   bash scripts/ci/affected-tests.test.sh
#
# Test binary names come from the real tests/ directory, so a renamed test file can need an
# update here.
set -euo pipefail

script="$(dirname "$0")/affected-tests.sh"
failures=0

# check NAME KEY=VALUE... -- PATH...
#   Each KEY=VALUE must equal that output line exactly. Keys not named are not checked.
check() {
  local name=$1
  shift
  local -a want=()
  while [[ $1 != -- ]]; do
    want+=("$1")
    shift
  done
  shift
  local out w ok=true
  out=$(printf '%s\n' "$@" | bash "$script")
  for w in "${want[@]}"; do
    if ! grep -qxF -- "$w" <<<"$out"; then
      if [[ $ok == true ]]; then
        echo "FAIL $name"
        echo "  paths: $*"
      fi
      ok=false
      echo "  expected: $w"
      echo "  got:      $(grep "^${w%%=*}=" <<<"$out")"
    fi
  done
  if [[ $ok == true ]]; then
    echo "ok   $name"
  else
    failures=$((failures + 1))
  fi
}

SLOW='(binary(=leader_lease) & test(=postgres::two_replicas_share_the_resolved_schema_lock_and_drain_on_failover)) | (binary(=idle_polls) & test(=leader_lease_queries_per_minute))'
NOPG="(test(/::postgres\$/)) | (test(/^postgres::/)) | (binary(/^pg_/)) | $SLOW"
UNIT='kind(lib) | kind(bin)'
# A pull request that falls back to everything, without and with the Postgres variants.
ALL=(code=true "filter=all() - ($NOPG)" tests=all pg=false 'shards=[1,2,3,4]' helm=true docker=true)
ALL_PG=(code=true "filter=all() - ($SLOW)" tests=all pg=true 'shards=[1,2,3,4]' helm=true docker=true)
NONE=(code=false filter= tests= pg=false 'shards=[]' helm=false docker=false)

# Docs only: nothing runs, and ci-ok still passes.
check "docs only" "${NONE[@]}" -- README.md docs/releasing.md CONTRIBUTING.md
check "license and templates" "${NONE[@]}" -- LICENSE .github/ISSUE_TEMPLATE/bug.md \
  .github/pull_request_template.md
check "nested markdown" "${NONE[@]}" -- deploy/README.md scripts/README.md
check "chart readme is part of the chart" code=false 'shards=[]' helm=true docker=false -- \
  deploy/helm/axle/README.md
check "no paths" "${NONE[@]}" --

# Markdown the binary embeds is code, not docs.
check "embedded markdown in install" code=true \
  "filter=($UNIT | binary(install_*) | binary(hook)) - ($NOPG)" docker=true -- \
  src/install/instructions.md
check "markdown elsewhere in src" "${ALL[@]}" -- src/service/notes.md

# Sample: a UI-only change.
check "ui" code=true pg=false 'shards=[1,2]' helm=false docker=true \
  "filter=($UNIT | binary(ui) | binary(ui_*) | binary(query_count)) - ($NOPG)" \
  "tests=query_count ui ui_connect ui_settings ui_usage" -- \
  src/ui/board.rs templates/board.html static/app.css

# Sample: a SQLite store change runs its area, the scope checks, and no Postgres.
check "store sqlite area" code=true pg=false 'shards=[1]' \
  "filter=($UNIT | binary(store_tasks*) | binary(store_scope) | binary(pg_rls) | binary(sqlite_scope_lint) | binary(query_count)) - ($NOPG)" \
  "tests=query_count sqlite_scope_lint store_scope store_tasks" -- src/store/sqlite/tasks.rs
check "store shared area file" pg=false \
  "tests=query_count sqlite_scope_lint store_delivery store_delivery_fold store_delivery_github store_delivery_merges store_delivery_signals store_delivery_waits store_scope" -- \
  src/store/delivery.rs
# A Postgres store change turns the variants and the pg_* binaries on.
check "store postgres area" pg=true \
  "filter=($UNIT | binary(store_tasks*) | binary(store_scope) | binary(pg_rls) | binary(sqlite_scope_lint) | binary(query_count)) - ($SLOW)" \
  "tests=pg_rls query_count sqlite_scope_lint store_scope store_tasks" -- src/store/postgres/tasks.rs
# An area without store tests of its own runs every store test.
check "store area without its own tests" pg=false 'shards=[1,2]' \
  "filter=($UNIT | binary(store_*) | binary(store_scope) | binary(pg_rls) | binary(sqlite_scope_lint) | binary(query_count)) - ($NOPG)" -- \
  src/store/sqlite/wake_queue.rs
check "migrations" code=true pg=false 'shards=[1,2]' \
  "filter=($UNIT | binary(store_*) | binary(migrations) | binary(pg_*) | binary(sqlite_scope_lint) | binary(query_count)) - ($NOPG)" -- \
  migrations/sqlite/202612020000_x.sql
check "postgres migration" pg=true -- migrations/postgres/202612020000_x.sql
check "wake service" "filter=($UNIT | binary(wake_*) | binary(autonomy_*) | binary(hook*)) - ($NOPG)" -- \
  src/service/wake/router.rs
check "delivery" 'shards=[1,2,3,4]' \
  "filter=($UNIT | binary(engine_*) | binary(delivery_*) | binary(http_delivery) | binary(ui)) - ($NOPG)" -- \
  src/delivery/merge.rs
check "bridge" "filter=($UNIT | binary(bridge*) | binary(adapter*) | binary(driver_*)) - ($NOPG)" -- \
  src/bridge/mod.rs
check "hook" "filter=($UNIT | binary(hook*)) - ($NOPG)" "tests=hook hook_hermes hook_rewake hook_upgrade" -- \
  src/hook/claude.rs
check "install" "filter=($UNIT | binary(install_*) | binary(hook)) - ($NOPG)" -- src/install/codex.rs
check "mcp" "filter=($UNIT | binary(mcp_*)) - ($NOPG)" "tests=mcp_annotations mcp_stateless mcp_tools" 'shards=[1]' -- \
  src/mcp/tools.rs
check "http area" "filter=($UNIT | binary(http_*)) - ($NOPG)" -- src/http/ui_auth.rs
check "embed" "tests=engine_extend server_builder" -- src/embed/builder.rs
check "cli" "filter=($UNIT | binary(cli) | binary(cli_*)) - ($NOPG)" -- src/cli/mod.rs
check "served installer script" "tests=install_script" -- templates/install.sh
check "release helpers" "tests=brew_formula" -- scripts/release/brew-post-install.sh
check "two areas union in first-seen order" \
  "filter=($UNIT | binary(install_*) | binary(hook) | binary(ui) | binary(ui_*) | binary(query_count)) - ($NOPG)" -- \
  src/install/codex.rs templates/x.html

# Test files run their own binary.
check "one test file" "tests=store_tasks" 'shards=[1]' \
  "filter=($UNIT | binary(store_tasks)) - ($NOPG)" -- tests/store_tasks.rs
check "ui test module" "tests=ui" -- tests/ui/board.rs
check "directory test module" "tests=store_isolation" -- \
  tests/store_isolation/github.rs tests/store_isolation/references.rs
check "test file plus its area" "filter=($UNIT | binary(install_*) | binary(hook) | binary(install_core)) - ($NOPG)" -- \
  src/install/core.rs tests/install_core.rs
check "deleted test file builds only unit tests" code=true tests= 'shards=[1]' -- tests/gone_away.rs
check "postgres test file" pg=true "tests=pg_rls" -- tests/pg_rls.rs

# Helm and Docker only.
check "helm chart" code=false helm=true docker=false 'shards=[]' -- deploy/helm/axle/values.yaml
check "helm test" code=false helm=true -- tests/helm.sh
check "dockerfile" code=false helm=false docker=true 'shards=[]' -- Dockerfile
check "smoke test" code=false docker=true -- tests/smoke.sh .dockerignore
check "harness checks" "${NONE[@]}" -- tests/harness/codex.sh tests/harness/snapshots/codex.json
check "helm plus docs" code=false helm=true docker=false -- deploy/helm/axle/templates/svc.yaml docs/helm.md

# Core and unmapped paths run everything; Postgres paths among them keep the variants.
check "unmapped src area" "${ALL[@]}" -- src/service/tasks.rs
check "lib root" "${ALL[@]}" -- src/lib.rs
check "main" "${ALL[@]}" -- src/main.rs
check "http router" "${ALL[@]}" -- src/http/mod.rs
check "config" "${ALL[@]}" -- src/config.rs
check "store backend helpers" "${ALL[@]}" -- src/store/sqlite/common.rs
check "postgres backend helpers" "${ALL_PG[@]}" -- src/store/postgres/common.rs
check "store trait" "${ALL_PG[@]}" -- src/store/mod.rs
check "cargo manifest" "${ALL[@]}" -- Cargo.toml
check "cargo lock" "${ALL_PG[@]}" -- Cargo.lock
check "build script" "${ALL[@]}" -- build.rs
check "ci workflow" "${ALL_PG[@]}" -- .github/workflows/ci.yml
check "other workflow" "${ALL[@]}" -- .github/workflows/zizmor.yml
check "nextest config" "${ALL_PG[@]}" -- .config/nextest.toml
check "ci scripts" "${ALL[@]}" -- scripts/ci/affected-tests.sh
check "test helpers" "${ALL_PG[@]}" -- tests/common/mod.rs
check "test fixtures" "${ALL[@]}" -- tests/fixtures/herdr_pane_get.txt
check "unmapped wins over mapped" "${ALL_PG[@]}" -- src/store/mod.rs src/mcp/tools.rs
check "unmapped first, mapped after" "${ALL[@]}" -- src/cli/mod.rs src/service/tasks.rs src/ui/board.rs

# --all ignores stdin and runs everything, Postgres and the slow tests included.
got=$(echo docs/x.md | bash "$script" --all | paste -sd ';' -)
want_all='code=true;filter=all();tests=all;pg=true;shards=[1,2,3,4];helm=true;docker=true'
if [[ $got == "$want_all" ]]; then
  echo "ok   --all"
else
  echo "FAIL --all: got $got"
  failures=$((failures + 1))
fi

# Queue deltas use literal names and include all tests, including slow timing cases.
got=$(bash "$script" --only 'lib axl store_tasks' </dev/null)
if grep -qxF 'filter=(kind(lib) | kind(bin) | binary(=store_tasks))' <<<"$got" &&
   ! grep -qF 'leader_lease_queries_per_minute' <<<"$got"; then
  echo "ok   --only runs complete literal binary selection"
else
  echo "FAIL --only filter: $(grep '^filter=' <<<"$got")"
  failures=$((failures + 1))
fi

# A bad argument is a usage error, not a silent full run.
if bash "$script" --bogus </dev/null >/dev/null 2>&1; then
  echo "FAIL bad argument exits 0"
  failures=$((failures + 1))
else
  echo "ok   bad argument"
fi

if ((failures > 0)); then
  echo "$failures failure(s)"
  exit 1
fi
echo "all passed"
