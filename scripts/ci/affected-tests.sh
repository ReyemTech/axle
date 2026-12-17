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
#   pg=true|false       run the Postgres variants of the tests (`name::postgres`,
#                       `postgres::name`, the `pg_*` binaries)
#   shards=<json>       the test shard matrix: [], [1], [1,2] or [1,2,3,4]
#   helm=true|false     run the Helm chart job
#   docker=true|false   run the Docker smoke test
#
# `--all` (merge queue, nightly, the `ci:full` label) turns everything on and ignores stdin:
# every binary, the Postgres variants, the slow timing tests and four shards.
#
# Without `--all` (pull requests) the run is a subset: the binaries the map below selects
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
# siblings) in the selected binaries' sources: under 300 is one shard, under 1000 two,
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
    echo "usage: $0 [--all | --only 'binary ...'] < changed-paths" >&2
    exit 2
    ;;
esac

# The repository root, for the list of test binaries. AFFECTED_TESTS_ROOT overrides it.
root=${AFFECTED_TESTS_ROOT:-$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)}

# Slow timing tests that only the merge queue and nightly run (filterset terms).
SLOW=(
  'binary(=leader_lease) & test(=postgres::two_replicas_share_the_resolved_schema_lock_and_drain_on_failover)'
  'binary(=idle_polls) & test(=leader_lease_queries_per_minute)'
)
# The Postgres variants pull requests skip unless pg=true.
PG_ONLY=('test(/::postgres$/)' 'test(/^postgres::/)' 'binary(/^pg_/)')

# Shard thresholds, in counted test definitions.
ONE_SHARD_UNDER=300
TWO_SHARDS_UNDER=1000

code=false
helm=false
docker=false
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

# Every integration test binary: tests/<name>.rs and tests/<name>/main.rs.
targets=()
for f in "$root"/tests/*.rs "$root"/tests/*/main.rs; do
  [[ -e $f ]] || continue
  case $f in
    */main.rs) f=${f%/main.rs} ;;
    *) f=${f%.rs} ;;
  esac
  targets+=("${f##*/}")
done

matches() {
  local t
  for t in "${targets[@]}"; do
    # shellcheck disable=SC2053 # $1 is a glob on purpose
    [[ $t == $1 ]] && return 0
  done
  return 1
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
  for t in $only; do
    case $t in
      lib|axl) ;;
      *) matches "$t" || { echo "unknown test binary in delta: $t" >&2; exec "$0" --all; } ;;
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
      # Core: everything depends on these.
      src/lib.rs | src/main.rs | src/store/mod.rs | src/store/metered.rs | \
        src/store/sqlite/mod.rs | src/store/sqlite/common.rs | \
        src/store/postgres/mod.rs | src/store/postgres/common.rs | \
        src/http/mod.rs | src/config* | Cargo.toml | Cargo.lock | build.rs)
        all=true
        ;;
      # Shared test helpers and fixtures: any binary may use them.
      tests/common/* | tests/fixtures/*) all=true ;;

      # Nightly harness checks (harness-compat.yml): no Rust; the `changes` job shellchecks them.
      tests/harness/*) ;;
      # A test file runs its own binary; a directory with a `main.rs` (`tests/ui/`,
      # `tests/store_isolation/`) is one binary named after the directory.
      tests/*/*)
        name=${path#tests/}
        rust "${name%%/*}"
        ;;
      tests/*.rs)
        name=${path#tests/}
        rust "${name%.rs}"
        ;;
      tests/helm.sh | deploy/helm/*) helm=true ;;
      tests/smoke.sh | Dockerfile | .dockerignore) docker=true ;;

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
      docs/* | *.md | LICENSE | .github/ISSUE_TEMPLATE/*) ;;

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

# Counted test definitions in one binary's sources.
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
  echo "pg=$pg"
  echo "shards=[1,2,3,4]"
  echo "helm=true"
  echo "docker=true"
  exit 0
fi

filter=""
tests=""
shards="[]"
if [[ $code == true ]]; then
  # The selected binaries that exist (a deleted test file selects nothing), sorted.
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
    tests=$(printf '%s\n' "${names[@]}" | sort | paste -sd ' ' -)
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
      [[ -z $base ]] || base+=" | "
      if [[ $only_mode == true ]]; then base+="binary(=$g)"; else base+="binary($g)"; fi
    fi
  done <<<"$globs"
  if [[ -n $base ]]; then
    if [[ $only_mode == true ]]; then filter="($base)"
    else filter="($base) - ($(exclusions))"; fi
  fi

  size=0
  for t in $tests; do
    size=$((size + $(weight "$t")))
  done
  if ((size < ONE_SHARD_UNDER)); then
    shards="[1]"
  elif ((size < TWO_SHARDS_UNDER)); then
    shards="[1,2]"
  else
    shards="[1,2,3,4]"
  fi
fi

echo "code=$code"
echo "filter=$filter"
echo "tests=$tests"
echo "pg=$pg"
echo "shards=$shards"
echo "helm=$helm"
echo "docker=$docker"
