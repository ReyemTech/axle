#!/usr/bin/env bash
# Decides what CI runs for a set of changed paths.
#
#   git diff --name-only origin/main...HEAD | scripts/ci/affected-tests.sh
#   scripts/ci/affected-tests.sh --all
#
# Reads one changed path per line on stdin and prints GitHub Actions outputs:
#
#   code=true|false     a Rust build is needed: lint, the test archive and the test shards
#   filter=<filterset>  the nextest filterset the test shards run (`all()` for everything)
#   tests=all|<names>   the integration test binaries to build: `all`, or a space-separated
#                       list for `cargo nextest archive --lib --bins --test <name>…` (may be
#                       empty: then only the unit tests are built)
#   units=all|<names>   the test units (scripts/ci/test-units.sh) the filter runs in full,
#                       for the passed-test manifest
#   pg=true|false       run the Postgres variants of the tests (`name::postgres`,
#                       `<unit>::postgres::name`, the `pg_*` units)
#   shards=<json>       the test shard matrix: [], [1], [1,2] or [1,2,3,4,5,6,7,8]
#   helm=true|false     run the Helm chart job
#   docker=true|false   run the Docker smoke test
#   site=true|false     build the docs site (site/, from docs/)
#   ui=true|false       run the React UI job (ui/: `just ui-check`)
#
# `--all` (merge queue, nightly, the `ci:full` label) turns everything on and ignores stdin:
# every binary, the Postgres variants, the slow timing tests and eight shards.
#
# The map below selects test units, the files `tests/<unit>.rs` and directories
# `tests/<unit>/` (scripts/ci/test-units.sh). Each unit is a module of an area test binary,
# so a unit becomes `binary(=<area>) & test(/^<unit>::/)` in the filter and its area in
# `tests`.
#
# Without `--all` (pull requests) the run is a subset: the units the map below selects
# plus the unit tests, without the slow timing tests in SLOW, and without the Postgres
# variants unless a Postgres path changed. A core path or a path this map does not know
# selects every binary, still without SLOW and (unless it is a Postgres path) without the
# Postgres variants. The map only has to be right about what it lists: the merge queue
# always runs the whole suite, so a dependency the map misses bounces a queue entry instead
# of breaking main. Widen the map from real misses, not up front.
#
# Shards: each costs about 1.5–2 minutes of fixed overhead (runner, Postgres, archive
# download and extract), so a subset gets fewer. The script estimates the selection's size
# by counting test definitions (`#[test]`, `#[tokio::test]`, `store_matrix!(` and its
# siblings) in the selected units' sources: under 300 is one shard, under 1000 two,
# more (or everything) four. No code change is `[]`.
#
# The table test is scripts/ci/affected-tests.test.sh; it runs in CI.
set -euo pipefail

all=false
only=""
only_mode=false
case "${1:-}" in
  --all) all=true ;;
  --only) only=${2-}; shift; only_mode=true ;;
  "") ;;
  *)
    echo "usage: $0 [--all | --only 'unit ...'] < changed-paths" >&2
    exit 2
    ;;
esac

# The repository root, for the list of test binaries. AFFECTED_TESTS_ROOT overrides it.
root=${AFFECTED_TESTS_ROOT:-$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)}

# Every test unit and its binary, in the order test-units.sh lists them.
targets=()
declare -A bin_of=()
while read -r unit bin; do
  targets+=("$unit")
  bin_of[$unit]=$bin
done < <(AFFECTED_TESTS_ROOT=$root "$(dirname "${BASH_SOURCE[0]}")/test-units.sh")

# Slow timing tests that only the merge queue and nightly run (filterset terms).
SLOW=(
  "binary(=${bin_of[leader_lease]:-leader_lease}) & test(=leader_lease::postgres::two_replicas_share_the_resolved_schema_lock_and_drain_on_failover)"
  "binary(=${bin_of[idle_polls]:-idle_polls}) & test(=idle_polls::leader_lease_queries_per_minute)"
)
# The Postgres variants pull requests skip unless pg=true.
PG_ONLY=('test(/::postgres$/)' 'kind(test) & test(/^[^:]+::postgres::/)' 'test(/^pg_[^:]*::/)')

# Shard thresholds, in counted test definitions.
ONE_SHARD_UNDER=300
TWO_SHARDS_UNDER=1000

code=false
helm=false
docker=false
site=false
ui=false
pg=false
# Test binary globs, one per line, in first-seen order.
globs=""

add() {
  local g
  for g in "$@"; do
    case $'\n'"$globs" in
      *$'\n'"$g"$'\n'*) ;;
      *) globs+="$g"$'\n' ;;
    esac
  done
}

# Rust code whose tests are mapped: build, smoke, and run these test binaries.
rust() {
  code=true
  docker=true
  add "$@"
}

matches() {
  local t
  for t in "${targets[@]}"; do
    # shellcheck disable=SC2053 # $1 is a glob on purpose
    [[ $t == $1 ]] && return 0
  done
  return 1
}

# A changed test unit runs itself. One that exists but no area binary declares runs
# everything (the misc binary's coverage test then fails); a deleted one selects nothing.
unit() {
  if ! matches "$1" && [[ -e $root/tests/$1.rs || -e $root/tests/$1/main.rs ]]; then
    all=true
  else
    rust "$1"
  fi
}

# The filterset term for one selected glob: its units in each binary they are in. `ui` is a
# whole binary (its own modules are not prefixed).
term() {
  local g=$1 t bins=() b out=""
  if [[ $g == ui ]]; then
    printf 'binary(=ui)'
    return
  fi
  for t in "${targets[@]}"; do
    # shellcheck disable=SC2053 # $g is a glob on purpose
    if [[ $t == $g ]]; then
      b=${bin_of[$t]}
      case " ${bins[*]} " in *" $b "*) ;; *) bins+=("$b") ;; esac
    fi
  done
  for b in "${bins[@]}"; do
    [[ -z $out ]] || out+=" | "
    out+="(binary(=$b) & test(/^${g//\*/[^:]*}::/))"
  done
  printf '%s' "$out"
}

# A store area (src/store/<area>.rs, src/store/{sqlite,postgres}/<area>.rs, or a directory
# of that name) runs its own store tests, or every store test when none is named after it,
# plus the scope checks every store change can break.
store_area() {
  local area=$1
  if matches "store_${area}*"; then
    rust "store_${area}*"
  else
    rust 'store_*'
  fi
  rust store_scope pg_rls sqlite_scope_lint query_count
}

if [[ $only_mode == true ]]; then
  code=true
  pg=true
  docker=true
  helm=true
  site=true
  ui=true
  for t in $only; do
    case $t in
      lib|axl) ;;
      *) matches "$t" || { echo "unknown test unit in delta: $t" >&2; exec "$0" --all; } ;;
    esac
    add "$t"
  done
  all=true
elif [[ $all == false ]]; then
  while IFS= read -r path || [[ -n $path ]]; do
    [[ -z $path ]] && continue
    case $path in
      # Postgres paths also turn on the Postgres variants. The workflow and nextest config
      # do too, so a CI change proves the Postgres path still runs.
      src/store/postgres/* | migrations/postgres/* | tests/pg_* | tests/common/* | Cargo.lock | \
        src/store/mod.rs | .github/workflows/ci.yml | .config/nextest.toml)
        pg=true
        ;;
    esac
    case $path in
      # The React UI (ui/), and what its tests read: the design tokens (DESIGN.md), the page
      # CSP (src/ui/mod.rs) and the font it bundles. ui/openapi.json is also a Rust test. The
      # server side of the React UI (the shell, the bundle's embedding, the /ui/api mount)
      # runs it too: ui-e2e drives it in a browser.
      ui/* | justfile | DESIGN.md | src/ui/mod.rs | static/fonts/* | src/ui/react.rs | \
        src/ui/assets.rs | templates/components/react_shell.html | build.rs) ui=true ;;
    esac
    case $path in
      # The docs site builds from these (.github/workflows/docs.yml deploys it).
      docs/* | site/* | .github/workflows/docs.yml | static/brand/favicon.svg | static/fonts/*)
        site=true
        ;;
    esac
    case $path in
      # Core: everything depends on these.
      src/lib.rs | src/main.rs | src/store/mod.rs | src/store/metered.rs | \
        src/store/sqlite/mod.rs | src/store/sqlite/common.rs | \
        src/store/postgres/mod.rs | src/store/postgres/common.rs | \
        src/http/mod.rs | src/config* | Cargo.toml | Cargo.lock | build.rs)
        all=true
        ;;
      # Shared test helpers and fixtures: any binary may use them.
      tests/common/* | tests/fixtures/*) all=true ;;

      # The agent eval (tests/eval/): the `changes` job tests and shellchecks the grader, and
      # eval_harness runs the runner, which also sources the harness checks' lib.sh.
      tests/eval/* | tests/harness/lib.sh) rust eval_harness ;;
      # Nightly harness checks (harness-compat.yml): no Rust; the `changes` job shellchecks them.
      # The nightly eval's workflow only runs run.sh, which eval_harness tests.
      tests/harness/* | .github/workflows/eval-nightly.yml) ;;
      # The area binaries' roots decide what runs where.
      tests/areas/*) all=true ;;
      # A test file is its own unit; a directory with a `main.rs` (`tests/ui/`,
      # `tests/store_isolation/`) is one unit named after the directory.
      tests/*/*)
        name=${path#tests/}
        unit "${name%%/*}"
        ;;
      tests/*.rs)
        name=${path#tests/}
        unit "${name%.rs}"
        ;;
      ui/openapi.json) rust http_openapi_snapshot ;;
      ui/*) ;;
      tests/helm.sh | deploy/helm/*) helm=true ;;
      tests/smoke.sh | Dockerfile | Dockerfile.runner | .dockerignore) docker=true ;;

      src/store/*)
        area=${path#src/store/}
        area=${area#sqlite/}
        area=${area#postgres/}
        area=${area%%/*}
        store_area "${area%.rs}"
        ;;
      # Every migration reaches every store test; be generous.
      migrations/*)
        rust 'store_*' migrations 'pg_*' sqlite_scope_lint query_count
        ;;
      src/service/wake/*)
        rust 'wake_*' 'autonomy_*' 'hook*'
        ;;
      # The served installer script has its own test binary.
      templates/install.sh)
        rust install_script
        ;;
      # Release helpers that tests run against fixtures.
      scripts/release/*)
        rust brew_formula
        ;;
      src/ui/* | templates/* | static/*)
        rust ui 'ui_*' query_count
        ;;
      src/delivery/*)
        rust 'engine_*' 'delivery_*' http_delivery ui
        ;;
      src/install/*)
        rust 'install_*' hook
        ;;
      src/hook/*)
        rust 'hook*'
        ;;
      src/bridge/*)
        rust 'bridge*' 'adapter*' 'driver_*'
        ;;
      src/mcp/*)
        rust 'mcp_*'
        ;;
      src/http/*)
        rust 'http_*'
        ;;
      src/embed/*)
        rust server_builder engine_extend
        ;;
      src/cli/*)
        rust cli 'cli_*'
        ;;

      # The rest of src/ (service, client, usage, …), including Markdown there.
      src/*) all=true ;;

      # Docs. Checked after src/ and templates/, which hold Markdown the binary embeds
      # (src/install/instructions.md).
      docs/* | site/* | .github/workflows/docs.yml | *.md | LICENSE | .github/ISSUE_TEMPLATE/*) ;;

      # .github/, .config/, scripts/ci/ and anything unmapped.
      *) all=true ;;
    esac
  done
fi

join_or() {
  local out="" t
  for t in "$@"; do
    if [[ -n $out ]]; then out+=" | "; fi
    out+="($t)"
  done
  printf '%s' "$out"
}

# Excluded on pull requests: SLOW always, the Postgres variants unless pg=true.
exclusions() {
  if [[ $pg == true ]]; then
    join_or "${SLOW[@]}"
  else
    join_or "${PG_ONLY[@]}" "${SLOW[@]}"
  fi
}

# Counted test definitions in one unit's sources.
weight() {
  local src=("$root/tests/$1.rs")
  if [[ -d $root/tests/$1 ]]; then src=("$root/tests/$1"/*.rs); fi
  cat "${src[@]}" 2>/dev/null |
    { grep -oE '#\[(tokio::)?test|(store|backend|pg_scope)_matrix!\(' || true; } | wc -l | tr -d ' '
}

if [[ $all == true && -z $only ]]; then
  echo "code=true"
  if [[ ${1:-} == --all ]]; then
    echo "filter=all()"
    pg=true
  else
    echo "filter=all() - ($(exclusions))"
  fi
  echo "tests=all"
  echo "units=all"
  echo "pg=$pg"
  echo "shards=[1,2,3,4,5,6,7,8]"
  echo "helm=true"
  echo "docker=true"
  echo "site=true"
  echo "ui=true"
  exit 0
fi

filter=""
tests=""
units=""
shards="[]"
if [[ $code == true ]]; then
  # The selected units that exist (a deleted test file selects nothing), sorted.
  names=()
  for t in "${targets[@]}"; do
    while IFS= read -r g; do
      # shellcheck disable=SC2053 # $g is a glob on purpose
      if [[ -n $g && $t == $g ]]; then
        if [[ $pg == true || $t != pg_* ]]; then names+=("$t"); fi
        break
      fi
    done <<<"$globs"
  done
  if ((${#names[@]} > 0)); then
    units=$(printf '%s\n' "${names[@]}" | sort | paste -sd ' ' -)
    tests=$(for t in "${names[@]}"; do echo "${bin_of[$t]}"; done | sort -u | paste -sd ' ' -)
  fi

  # Unit tests in the library and the binary are fast; always run them with any subset.
  base=""
  case $'\n'$globs in *$'\n'lib$'\n'*) base="kind(lib)" ;; esac
  case $'\n'$globs in *$'\n'axl$'\n'*)
    [[ -z $base ]] || base+=" | "
    base+="kind(bin)"
    ;;
  esac
  if [[ $only_mode == false ]]; then base="kind(lib) | kind(bin)"; fi
  while IFS= read -r g; do
    if [[ -n $g && $g != lib && $g != axl ]]; then
      t=$(term "$g")
      [[ -n $t ]] || continue
      [[ -z $base ]] || base+=" | "
      base+=$t
    fi
  done <<<"$globs"
  if [[ -n $base ]]; then
    if [[ $only_mode == true ]]; then filter="($base)"
    else filter="($base) - ($(exclusions))"; fi
  fi

  size=0
  for t in $units; do
    size=$((size + $(weight "$t")))
  done
  if ((size < ONE_SHARD_UNDER)); then
    shards="[1]"
  elif ((size < TWO_SHARDS_UNDER)); then
    shards="[1,2]"
  else
    shards="[1,2,3,4,5,6,7,8]"
  fi
fi

echo "code=$code"
echo "filter=$filter"
echo "tests=$tests"
echo "units=$units"
echo "pg=$pg"
echo "shards=$shards"
echo "helm=$helm"
echo "docker=$docker"
echo "site=$site"
echo "ui=$ui"
