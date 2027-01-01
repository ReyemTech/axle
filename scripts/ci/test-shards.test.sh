#!/usr/bin/env bash
# Test for scripts/ci/test-shards.sh against small nextest-list and JUnit fixtures. Runs in
# CI (the `changes` job).
#
#   bash scripts/ci/test-shards.test.sh
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
script="$here/test-shards.sh"
fixture="$here/fixtures/test-shards"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
failures=0

pass() { echo "ok   $1"; }
fail() { echo "FAIL $1" >&2; failures=$((failures + 1)); }
same() { # NAME GOT WANT
  if [[ $2 == "$3" ]]; then pass "$1"; else fail "$1: got '$2', want '$3'"; fi
}

# Writes one nextest-list JSON per filterset in FILTERS.json, with the tests of LIST.json
# each filterset matches, read the way nextest reads `binary_id(=B) & test(/RE/)` clauses.
emulate() { # LIST.json FILTERS.json OUT-PREFIX
  python3 -I - "$@" <<'PY'
import json, re, sys
lst, filters, prefix = json.load(open(sys.argv[1])), json.load(open(sys.argv[2])), sys.argv[3]
clause = re.compile(r"\(binary_id\(=([^)]+)\) & test\(/(.*?)/\)\)")
for i, f in enumerate(filters):
    parts = clause.findall(f)
    assert f == "none()" or " | ".join(f"(binary_id(={b}) & test(/{r}/))" for b, r in parts) == f, f
    suites = {}
    for b, suite in lst["rust-suites"].items():
        cases = {}
        for n, c in suite.get("testcases", {}).items():
            hit = c["filter-match"]["status"] == "matches" and any(b == pb and re.search(r, n) for pb, r in parts)
            cases[n] = {"filter-match": {"status": "matches" if hit else "mismatch"}}
        suites[b] = {"testcases": cases}
    json.dump({"rust-suites": suites}, open(f"{prefix}{i}.json", "w"))
PY
}

# Assignment is deterministic, and independent of the list's order.
bash "$script" split 3 "$fixture/weights.tsv" < "$fixture/list.json" > "$tmp/a.json"
bash "$script" split 3 "$fixture/weights.tsv" < "$fixture/list.json" > "$tmp/b.json"
python3 -I -c 'import json,sys; d=json.load(open(sys.argv[1])); d["rust-suites"]={b:{**s,"testcases":dict(reversed(list(s.get("testcases",{}).items())))} for b,s in reversed(list(d["rust-suites"].items()))}; json.dump(d,open(sys.argv[2],"w"))' \
  "$fixture/list.json" "$tmp/reversed.json"
bash "$script" split 3 "$fixture/weights.tsv" < "$tmp/reversed.json" > "$tmp/c.json"
if cmp -s "$tmp/a.json" "$tmp/b.json" && cmp -s "$tmp/a.json" "$tmp/c.json"; then pass "deterministic"; else fail "deterministic"; fi
same "shard count" "$(jq length "$tmp/a.json")" 3
# Longest unit first into the least-loaded shard; the unknown units (brand_new, top_level,
# store_tasks_two) take the mean seconds per test (5).
same "shard 1" "$(jq -r '.[0]' "$tmp/a.json")" '(binary_id(=p) & test(/^(bridge)(::|$)/)) | (binary_id(=p::store) & test(/^(store_tasks)(::|$)/))'
same "shard 2" "$(jq -r '.[1]' "$tmp/a.json")" '(binary_id(=p::store) & test(/^(store_wake)(::|$)/)) | (binary_id(=p::ui) & test(/^(tasks)(::|$)/))'
same "shard 3" "$(jq -r '.[2]' "$tmp/a.json")" '(binary_id(=p) & test(/^(top_level)(::|$)/)) | (binary_id(=p::store) & test(/^(store_tasks_two)(::|$)/)) | (binary_id(=p::ui) & test(/^(board|brand_new)(::|$)/))'

# Every selected test, known or not, lands in exactly one shard; `check` says so and
# refuses a lost or doubled test.
emulate "$fixture/list.json" "$tmp/a.json" "$tmp/shard-"
if out=$(bash "$script" check "$fixture/list.json" "$tmp"/shard-{0,1,2}.json); then
  same "cover" "$out" "test-shards: 16 tests, each in exactly one of 3 shards"
else fail "cover: check failed"; fi
if bash "$script" check "$fixture/list.json" "$tmp"/shard-{0,1}.json 2>/dev/null; then fail "check misses a shard"; else pass "check misses a shard"; fi
if bash "$script" check "$fixture/list.json" "$tmp"/shard-{0,1,2,2}.json 2>/dev/null; then fail "check doubled shard"; else pass "check doubled shard"; fi
# More shards than units leaves the rest empty, not unfiltered.
same "empty shard" "$(bash "$script" split 12 "$fixture/weights.tsv" < "$fixture/list.json" | jq -r '.[11]')" "none()"

# Weights from JUnit, one line per binary and unit.
bash "$script" weights "$fixture" > "$tmp/w.tsv"
same "weights" "$(grep -v '^#' "$tmp/w.tsv" | paste -sd' ' -)" \
  "$(printf 'p::store\tstore_tasks\t40.00\t4 p::store\tstore_wake\t30.00\t3 p::ui\tboard\t20.00\t2 p::ui\ttasks\t10.00\t2')"

# Balance: the fixture's two JUnit shards sum to 70 s and 30 s; the split evens them.
sim=$(bash "$script" simulate 2 "$tmp/w.tsv" "$fixture")
same "simulate spread" "$(tail -1 <<<"$sim")" "| max/min | 2.33x | 1.00x |"
same "simulate shard 1" "$(grep '^| 1 ' <<<"$sim")" "| 1 | 70.0 | 50.0 |"

if ((failures)); then
  echo "$failures check(s) failed" >&2
  exit 1
fi
echo "all test-shards checks passed"
