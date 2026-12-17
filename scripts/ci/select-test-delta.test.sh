#!/usr/bin/env bash
set -euo pipefail
script="$(dirname "$0")/select-test-delta.sh"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
EXPECTED_TREE=tree
export EXPECTED_TREE
all=(lib axl)
for f in tests/*.rs tests/*/main.rs; do
  [[ -e $f ]] || continue
  name=${f#tests/}; name=${name%.rs}; name=${name%/main}
  all+=("$name")
done
printf '%s\n' "${all[@]}" | sort -u > "$tmp/all"
printf '{"schema":1,"tree":"tree","binaries":["lib","axl"]}\n' > "$tmp/partial.json"
printf '{"schema":1,"tree":"tree","binaries":[]}\n' > "$tmp/empty.json"
printf '{"schema":2,"tree":"tree","binaries":[]}\n' > "$tmp/version.json"
printf '{"schema":1,"tree":"other","binaries":[]}\n' > "$tmp/tree.json"
printf '{"schema":1,"tree":"tree","binaries":["ghost"]}\n' > "$tmp/unknown.json"
check() {
  local name=$1 expected=$2; shift 2
  local out
  out=$("$script" "$@")
  if ! grep -qxF "$expected" <<<"$out"; then
    echo "FAIL $name: expected $expected, got: $out" >&2
    exit 1
  fi
  echo "ok   $name"
}
check 'eligible partial manifest selects delta' mode=delta 1 true success "$tmp/partial.json"
partial=$("$script" 1 true success "$tmp/partial.json")
expected=$(sed '/^lib$/d; /^axl$/d' "$tmp/all" | paste -sd ' ' -)
[[ $(sed -n 's/^binaries=//p' <<<"$partial") == "$expected" ]] || {
  echo "FAIL partial delta contents: expected '$expected', got '$partial'" >&2
  exit 1
}
# Every binary already passed (`ci:full`): empty delta.
jq -Rn --arg tree tree '{schema:1,tree:$tree,binaries:[inputs]}' < "$tmp/all" > "$tmp/full.json"
check 'ci:full leaves empty delta' 'binaries=' 1 true success "$tmp/full.json"
check 'multiple PRs fall back' mode=full 2 true success "$tmp/partial.json"
check 'tree mismatch falls back' mode=full 1 false success "$tmp/partial.json"
check 'failed CI falls back' mode=full 1 true failure "$tmp/partial.json"
check 'cancelled CI falls back' mode=full 1 true cancelled "$tmp/partial.json"
check 'missing manifest falls back' mode=full 1 true success "$tmp/missing.json"
check 'incompatible schema falls back' mode=full 1 true success "$tmp/version.json"
check 'manifest tree mismatch falls back' mode=full 1 true success "$tmp/tree.json"
check 'unknown binary falls back' mode=full 1 true success "$tmp/unknown.json"

# PR manifests attest only binary-complete coverage. Without PG, library and matrix binaries
# are omitted; feature-gated integration binaries are omitted too. Slow queue cases are omitted
# unless the PR used an unfiltered full run.
writer="$(dirname "$script")/write-test-manifest.sh"
"$writer" tree 'store_tasks store_scope leader_lease idle_polls pg_round_trips' false 'filter' > "$tmp/pr-nopg.json"
if jq -e '.binaries == ["axl"]' "$tmp/pr-nopg.json" >/dev/null; then
  echo 'ok   PR manifest excludes PG and slow binaries'
else
  echo "FAIL PR manifest PG/slow coverage: $(cat "$tmp/pr-nopg.json")" >&2
  exit 1
fi
"$writer" tree 'store_tasks store_scope leader_lease idle_polls pg_round_trips' true 'filter' > "$tmp/pr-pg.json"
if jq -e '.binaries == ["axl","lib","pg_round_trips","store_scope","store_tasks"]' "$tmp/pr-pg.json" >/dev/null; then
  echo 'ok   PG-enabled manifest includes PG binaries and complete store binaries'
else
  echo "FAIL PG manifest coverage: $(cat "$tmp/pr-pg.json")" >&2
  exit 1
fi
"$writer" tree all false 'all()' > "$tmp/pr-full.json"
if jq -e '.binaries | index("leader_lease") != null and index("idle_polls") != null and index("pg_round_trips") != null and index("store_tasks") != null' "$tmp/pr-full.json" >/dev/null; then
  echo 'ok   ci:full manifest includes PG and slow binary coverage'
else
  echo "FAIL ci:full manifest coverage: $(cat "$tmp/pr-full.json")" >&2
  exit 1
fi

# These matrix macros also generate Postgres cases and must not be attested by SQLite-only CI.
mkdir -p "$tmp/project/tests"
printf 'store_matrix_raw!(fixture_case);\n' > "$tmp/project/tests/raw_fixture.rs"
printf 'pg_storage_matrix!(fixture_case);\n' > "$tmp/project/tests/storage_fixture.rs"
AFFECTED_TESTS_ROOT="$tmp/project" "$writer" tree 'raw_fixture storage_fixture' false filter > "$tmp/macro-fixtures.json"
if jq -e '.binaries == ["axl"]' "$tmp/macro-fixtures.json" >/dev/null; then
  echo 'ok   raw/storage matrix macros require PG coverage'
else
  echo "FAIL matrix macro coverage: $(cat "$tmp/macro-fixtures.json")" >&2
  exit 1
fi

printf '#[cfg(feature = "pg-tests")]\n#[test]\nfn postgres_fixture() {}\n' > "$tmp/project/tests/events.rs"
AFFECTED_TESTS_ROOT="$tmp/project" "$writer" tree events false filter > "$tmp/feature-fixture.json"
if jq -e '.binaries == ["axl"]' "$tmp/feature-fixture.json" >/dev/null; then
  echo 'ok   feature-gated integration binary requires PG coverage'
else
  echo "FAIL feature-gated coverage: $(cat "$tmp/feature-fixture.json")" >&2
  exit 1
fi

# Reused commits can appear in multiple PR workflow runs; only the exact PR association
# may supply the manifest. The unrelated same-SHA run intentionally comes first.
cat > "$tmp/runs.json" <<'JSON'
{"workflow_runs":[
  {"id":101,"head_sha":"same-sha","conclusion":"success","pull_requests":[{"number":7}]},
  {"id":202,"head_sha":"same-sha","conclusion":"success","pull_requests":[{"number":42}]}
]}
JSON
run=$(scripts/ci/select-ci-run.sh same-sha 42 < "$tmp/runs.json")
if [[ $run == 202 ]]; then
  echo 'ok   successful CI run must match exact PR number'
else
  echo "FAIL exact PR run selection: expected 202, got '$run'" >&2
  exit 1
fi
run=$(scripts/ci/select-ci-run.sh same-sha 99 < "$tmp/runs.json")
if [[ -z $run ]]; then
  echo 'ok   same-SHA run for another PR is rejected'
else
  echo "FAIL unrelated PR run accepted: $run" >&2
  exit 1
fi
