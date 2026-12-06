#!/usr/bin/env bash
# Table test for scripts/ci/affected-tests.sh. Runs in CI (the `changes` job).
#
#   bash scripts/ci/affected-tests.test.sh
set -euo pipefail

script="$(dirname "$0")/affected-tests.sh"
failures=0

# check NAME EXPECTED PATH...
#   EXPECTED is "code filter helm docker" joined with ';', e.g. "true;all();true;true".
check() {
  local name=$1 expected=$2
  shift 2
  local got
  got=$(printf '%s\n' "$@" | bash "$script" | sed 's/^[a-z]*=//' | paste -sd ';' -)
  if [[ $got != "$expected" ]]; then
    echo "FAIL $name"
    echo "  paths:    $*"
    echo "  expected: $expected"
    echo "  got:      $got"
    failures=$((failures + 1))
  else
    echo "ok   $name"
  fi
}

ALL='true;all();true;true'
NONE='false;;false;false'
UNIT='kind(lib) | kind(bin)'
STORE='binary(store_*) | binary(migrations) | binary(pg_round_trips)'

# Docs only: nothing runs, and ci-ok still passes.
check "docs only" "$NONE" README.md docs/releasing.md CONTRIBUTING.md
check "license and templates" "$NONE" LICENSE .github/ISSUE_TEMPLATE/bug.md .github/pull_request_template.md
check "nested markdown" "$NONE" deploy/README.md scripts/README.md
check "chart readme is part of the chart" "false;;true;false" deploy/helm/axle/README.md
check "no paths" "$NONE"

# Markdown the binary embeds is code, not docs.
check "embedded markdown in install" "true;$UNIT | binary(install_*);false;true" src/install/instructions.md
check "markdown elsewhere in src" "$ALL" src/service/notes.md

# Mapped source areas.
check "store" "true;$UNIT | $STORE;false;true" src/store/sqlite/tasks.rs
check "migrations" "true;$UNIT | $STORE;false;true" migrations/sqlite/202612020000_x.sql
check "store and migrations dedupe" "true;$UNIT | $STORE;false;true" \
  src/store/mod.rs migrations/postgres/202612020000_x.sql src/store/tasks.rs
check "wake service" "true;$UNIT | binary(wake_*) | binary(autonomy_*) | binary(hook*);false;true" \
  src/service/wake/router.rs
check "ui" "true;$UNIT | binary(ui*);false;true" src/ui/board.rs templates/board.html static/app.css
check "bridge and hook" \
  "true;$UNIT | binary(bridge) | binary(hook*) | binary(adapter*) | binary(driver_*);false;true" \
  src/bridge/mod.rs src/hook/claude.rs
check "install" "true;$UNIT | binary(install_*);false;true" src/install/codex.rs
check "served installer script" "true;$UNIT | binary(install_script);false;true" templates/install.sh
check "release helpers" "true;$UNIT | binary(brew_formula);false;true" scripts/release/brew-post-install.sh
check "two areas union in first-seen order" \
  "true;$UNIT | binary(install_*) | binary(ui*);false;true" src/install/codex.rs templates/x.html

# Test files run their own binary.
check "one test file" "true;$UNIT | binary(store_tasks);false;true" tests/store_tasks.rs
check "untrusted inputs test" "true;$UNIT | binary(untrusted_inputs);false;true" \
  tests/untrusted_inputs.rs
check "ui test module" "true;$UNIT | binary(ui);false;true" tests/ui/board.rs
check "directory test module" "true;$UNIT | binary(store_isolation);false;true" \
  tests/store_isolation/github.rs tests/store_isolation/references.rs
check "test file plus its area" "true;$UNIT | binary(install_*) | binary(install_core);false;true" \
  src/install/core.rs tests/install_core.rs

# Helm and Docker only.
check "helm chart" "false;;true;false" deploy/helm/axle/values.yaml
check "helm test" "false;;true;false" tests/helm.sh
check "dockerfile" "false;;false;true" Dockerfile
check "smoke test" "false;;false;true" tests/smoke.sh .dockerignore
check "harness checks" "$NONE" tests/harness/codex.sh tests/harness/snapshots/codex.json
check "helm plus docs" "false;;true;false" deploy/helm/axle/templates/svc.yaml docs/helm.md

# Everything else runs everything.
check "unmapped src area" "$ALL" src/service/tasks.rs
check "http" "$ALL" src/http/mod.rs
check "cargo manifest" "$ALL" Cargo.toml
check "cargo lock" "$ALL" Cargo.lock
check "build script" "$ALL" build.rs
check "workflow" "$ALL" .github/workflows/ci.yml
check "nextest config" "$ALL" .config/nextest.toml
check "ci scripts" "$ALL" scripts/ci/affected-tests.sh
check "test helpers" "$ALL" tests/common/mod.rs
check "test fixtures" "$ALL" tests/fixtures/herdr_pane_get.txt
check "unmapped wins over mapped" "$ALL" src/store/mod.rs src/mcp/tools.rs
check "unmapped first, mapped after" "$ALL" src/cli/mod.rs src/ui/board.rs

# --all ignores stdin.
got=$(echo docs/x.md | bash "$script" --all | sed 's/^[a-z]*=//' | paste -sd ';' -)
if [[ $got == "$ALL" ]]; then
  echo "ok   --all"
else
  echo "FAIL --all: got $got"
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
