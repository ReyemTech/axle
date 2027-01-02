#!/usr/bin/env bash
# Table test for scripts/ci/affected-tests.sh. Runs in CI (the `changes` job).
#
#   bash scripts/ci/affected-tests.test.sh
#
# Test unit and binary names come from the real tests/ directory and its area roots
# (scripts/ci/test-units.sh), so a renamed or moved test file can need an update here.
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

SLOW='(binary(=server) & test(=leader_lease::postgres::two_replicas_share_the_resolved_schema_lock_and_drain_on_failover)) | (binary(=server) & test(=idle_polls::leader_lease_queries_per_minute))'
NOPG="(test(/::postgres\$/)) | (kind(test) & test(/^[^:]+::postgres::/)) | (test(/^pg_[^:]*::/)) | $SLOW"
UNIT='kind(lib) | kind(bin)'
# A pull request that falls back to everything, without and with the Postgres variants.
ALL=(code=true "filter=all() - ($NOPG)" tests=all units=all pg=false 'shards=[1,2,3,4,5,6,7,8]' helm=true docker=true site=true ui=true)
ALL_PG=(code=true "filter=all() - ($SLOW)" tests=all units=all pg=true 'shards=[1,2,3,4,5,6,7,8]' helm=true docker=true site=true ui=true)
NONE=(code=false filter= tests= units= pg=false 'shards=[]' helm=false docker=false site=false ui=false)

# Docs only: nothing runs, and ci-ok still passes.
check "markdown only" "${NONE[@]}" -- README.md CONTRIBUTING.md
check "docs only" code=false 'shards=[]' helm=false docker=false site=true -- README.md docs/releasing.md
check "docs site only" code=false 'shards=[]' helm=false docker=false site=true -- \
  site/astro.config.mjs site/package-lock.json .github/workflows/docs.yml
check "site assets from static" site=true -- static/fonts/manrope-latin.woff2
check "license and templates" "${NONE[@]}" -- LICENSE .github/ISSUE_TEMPLATE/bug.md \
  .github/pull_request_template.md
check "nested markdown" "${NONE[@]}" -- deploy/README.md scripts/README.md
check "chart readme is part of the chart" code=false 'shards=[]' helm=true docker=false -- \
  deploy/helm/axle/README.md
check "no paths" "${NONE[@]}" --

# The React UI runs its own job; no Rust unless its OpenAPI snapshot changed.
check "react ui only" code=false 'shards=[]' docker=false site=false ui=true -- \
  ui/src/App.tsx ui/package.json ui/package-lock.json
check "react ui openapi snapshot" code=true ui=true \
  "filter=($UNIT | (binary(=misc) & test(/^http_openapi_snapshot::/))) - ($NOPG)" -- ui/openapi.json
check "design tokens run the ui job" code=false ui=true -- DESIGN.md
check "the page csp runs the ui job" code=true ui=true -- src/ui/mod.rs
check "the react shell runs the ui jobs" code=true ui=true -- \
  src/ui/react.rs templates/components/react_shell.html
check "operator api runs its snapshot" code=true ui=false \
  "tests=misc server" -- src/http/operator/mod.rs

# Markdown the binary embeds is code, not docs.
check "embedded markdown in install" code=true \
  "filter=($UNIT | (binary(=client) & test(/^install_[^:]*::/)) | (binary(=client) & test(/^hook::/))) - ($NOPG)" docker=true -- \
  src/install/instructions.md
check "markdown elsewhere in src" "${ALL[@]}" -- src/service/notes.md

# Sample: a UI-only change.
check "ui" code=true pg=false 'shards=[1,2]' helm=false docker=true \
  "filter=($UNIT | binary(=ui) | (binary(=ui) & test(/^ui_[^:]*::/)) | (binary(=store) & test(/^query_count::/))) - ($NOPG)" \
  "tests=store ui" "units=query_count ui ui_connect ui_settings ui_usage" -- \
  src/ui/board.rs templates/board.html static/app.css

# Sample: a SQLite store change runs its area, the scope checks, and no Postgres.
check "store sqlite area" code=true pg=false 'shards=[1]' \
  "filter=($UNIT | (binary(=store_work) & test(/^store_tasks[^:]*::/)) | (binary(=store) & test(/^store_scope::/)) | (binary(=store) & test(/^pg_rls::/)) | (binary(=store) & test(/^sqlite_scope_lint::/)) | (binary(=store) & test(/^query_count::/))) - ($NOPG)" \
  "units=query_count sqlite_scope_lint store_scope store_tasks" -- src/store/sqlite/tasks.rs
check "store shared area file" pg=false \
  "units=query_count sqlite_scope_lint store_delivery store_delivery_fold store_delivery_github store_delivery_merges store_delivery_signals store_delivery_waits store_scope" -- \
  src/store/delivery.rs
# A Postgres store change turns the variants and the pg_* binaries on.
check "store postgres area" pg=true \
  "filter=($UNIT | (binary(=store_work) & test(/^store_tasks[^:]*::/)) | (binary(=store) & test(/^store_scope::/)) | (binary(=store) & test(/^pg_rls::/)) | (binary(=store) & test(/^sqlite_scope_lint::/)) | (binary(=store) & test(/^query_count::/))) - ($SLOW)" \
  "units=pg_rls query_count sqlite_scope_lint store_scope store_tasks" -- src/store/postgres/tasks.rs
# An area without store tests of its own runs every store test. No shard assertion: the
# count of every store test sits near TWO_SHARDS_UNDER, so any PR adding store tests flipped it.
check "store area without its own tests" pg=false \
  "filter=($UNIT | (binary(=store) & test(/^store_[^:]*::/)) | (binary(=store_ship) & test(/^store_[^:]*::/)) | (binary(=store_work) & test(/^store_[^:]*::/)) | (binary(=store) & test(/^store_scope::/)) | (binary(=store) & test(/^pg_rls::/)) | (binary(=store) & test(/^sqlite_scope_lint::/)) | (binary(=store) & test(/^query_count::/))) - ($NOPG)" -- \
  src/store/sqlite/wake_queue.rs
check "migrations" code=true pg=false 'shards=[1,2,3,4,5,6,7,8]' \
  "filter=($UNIT | (binary(=store) & test(/^store_[^:]*::/)) | (binary(=store_ship) & test(/^store_[^:]*::/)) | (binary(=store_work) & test(/^store_[^:]*::/)) | (binary(=store) & test(/^migrations::/)) | (binary(=store) & test(/^pg_[^:]*::/)) | (binary(=store) & test(/^sqlite_scope_lint::/)) | (binary(=store) & test(/^query_count::/))) - ($NOPG)" -- \
  migrations/sqlite/202612020000_x.sql
check "postgres migration" pg=true -- migrations/postgres/202612020000_x.sql
check "wake service" "filter=($UNIT | (binary(=wake) & test(/^wake_[^:]*::/)) | (binary(=wake) & test(/^autonomy_[^:]*::/)) | (binary(=client) & test(/^hook[^:]*::/))) - ($NOPG)" -- \
  src/service/wake/router.rs
check "delivery" 'shards=[1,2,3,4,5,6,7,8]' \
  "filter=($UNIT | (binary(=delivery) & test(/^engine_[^:]*::/)) | (binary(=engine) & test(/^engine_[^:]*::/)) | (binary(=delivery) & test(/^delivery_[^:]*::/)) | (binary(=server) & test(/^http_delivery::/)) | binary(=ui)) - ($NOPG)" -- \
  src/delivery/merge.rs
check "bridge" "filter=($UNIT | (binary(=client) & test(/^bridge[^:]*::/)) | (binary(=client) & test(/^adapter[^:]*::/)) | (binary(=client) & test(/^driver_[^:]*::/))) - ($NOPG)" -- \
  src/bridge/mod.rs
check "hook" "filter=($UNIT | (binary(=client) & test(/^hook[^:]*::/))) - ($NOPG)" "units=hook hook_hermes hook_rewake hook_upgrade" -- \
  src/hook/claude.rs
check "install" "filter=($UNIT | (binary(=client) & test(/^install_[^:]*::/)) | (binary(=client) & test(/^hook::/))) - ($NOPG)" -- src/install/codex.rs
check "mcp" "filter=($UNIT | (binary(=misc) & test(/^mcp_[^:]*::/)) | (binary(=server) & test(/^mcp_[^:]*::/))) - ($NOPG)" "units=mcp_annotations mcp_catalog mcp_proxy mcp_stateless mcp_tools" 'shards=[1]' -- \
  src/mcp/tools.rs
check "http area" "filter=($UNIT | (binary(=misc) & test(/^http_[^:]*::/)) | (binary(=server) & test(/^http_[^:]*::/))) - ($NOPG)" -- src/http/ui_auth.rs
check "embed" "tests=delivery server" "units=engine_extend server_builder" -- src/embed/builder.rs
check "cli" "filter=($UNIT | (binary(=cli) & test(/^cli::/)) | (binary(=cli) & test(/^cli_[^:]*::/))) - ($NOPG)" -- src/cli/mod.rs
check "served installer script" "units=install_script" -- templates/install.sh
check "release helpers" "units=brew_formula" -- scripts/release/brew-post-install.sh
check "two areas union in first-seen order" \
  "filter=($UNIT | (binary(=client) & test(/^install_[^:]*::/)) | (binary(=client) & test(/^hook::/)) | binary(=ui) | (binary(=ui) & test(/^ui_[^:]*::/)) | (binary(=store) & test(/^query_count::/))) - ($NOPG)" -- \
  src/install/codex.rs templates/x.html

# A test file is its own unit, a module of its area binary.
check "one test file" "tests=store_work" "units=store_tasks" 'shards=[1]' \
  "filter=($UNIT | (binary(=store_work) & test(/^store_tasks::/))) - ($NOPG)" -- tests/store_tasks.rs
check "ui test module" "units=ui" -- tests/ui/board.rs
check "directory test module" "units=store_isolation" -- \
  tests/store_isolation/github.rs tests/store_isolation/references.rs
check "test file plus its area" "filter=($UNIT | (binary(=client) & test(/^install_[^:]*::/)) | (binary(=client) & test(/^hook::/)) | (binary(=client) & test(/^install_core::/))) - ($NOPG)" -- \
  src/install/core.rs tests/install_core.rs
check "deleted test file builds only unit tests" code=true tests= units= 'shards=[1]' -- tests/gone_away.rs
check "postgres test file" pg=true "units=pg_rls" -- tests/pg_rls.rs
check "area root runs everything" "${ALL[@]}" -- tests/areas/store.rs
check "ui binary root" "units=ui" "tests=ui" -- tests/ui/main.rs

# A test file no area binary declares runs everything (and the coverage test fails there).
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/tests/areas"
printf '#[path = "../known.rs"]\nmod known;\n' >"$tmp/tests/areas/store.rs"
touch "$tmp/tests/known.rs" "$tmp/tests/stray.rs"
got=$(printf 'tests/stray.rs\n' | AFFECTED_TESTS_ROOT=$tmp bash "$script")
if grep -qx 'tests=all' <<<"$got"; then
  echo "ok   undeclared test file"
else
  echo "FAIL undeclared test file: $(grep '^tests=' <<<"$got")"
  failures=$((failures + 1))
fi
got=$(printf 'tests/known.rs\n' | AFFECTED_TESTS_ROOT=$tmp bash "$script")
if grep -qx 'tests=store' <<<"$got" && grep -qx 'units=known' <<<"$got"; then
  echo "ok   declared test file"
else
  echo "FAIL declared test file: $(grep '^tests=\|^units=' <<<"$got" | paste -sd ' ' -)"
  failures=$((failures + 1))
fi

# Helm and Docker only.
check "helm chart" code=false helm=true docker=false 'shards=[]' -- deploy/helm/axle/values.yaml
check "helm test" code=false helm=true -- tests/helm.sh
check "dockerfile" code=false helm=false docker=true 'shards=[]' -- Dockerfile
check "runner dockerfile" code=false helm=false docker=true 'shards=[]' -- Dockerfile.runner
check "smoke test" code=false docker=true -- tests/smoke.sh .dockerignore
check "harness checks" "${NONE[@]}" -- tests/harness/codex.sh tests/harness/snapshots/codex.json
check "eval grader and runner" "units=eval_harness" -- tests/eval/grade.sh tests/eval/scenarios/reports-pr.json
check "harness lib" "units=eval_harness" -- tests/harness/lib.sh
check "nightly eval workflow" "${NONE[@]}" -- .github/workflows/eval-nightly.yml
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
want_all='code=true;filter=all();tests=all;units=all;pg=true;shards=[1,2,3,4,5,6,7,8];helm=true;docker=true;site=true;ui=true'
if [[ $got == "$want_all" ]]; then
  echo "ok   --all"
else
  echo "FAIL --all: got $got"
  failures=$((failures + 1))
fi

# Queue deltas use literal unit names and include all tests, including slow timing cases.
got=$(bash "$script" --only 'lib axl store_tasks' </dev/null)
if grep -qxF 'filter=(kind(lib) | kind(bin) | (binary(=store_work) & test(/^store_tasks::/)))' <<<"$got" &&
   grep -qxF 'tests=store_work' <<<"$got" &&
   ! grep -qF 'leader_lease_queries_per_minute' <<<"$got"; then
  echo "ok   --only runs complete literal unit selection"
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
