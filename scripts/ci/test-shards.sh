#!/usr/bin/env bash
# Splits the tests into CI shards by measured time, in place of nextest's `slice:`.
#
#   scripts/ci/test-shards.sh weights <dir-or-junit.xml>...   > scripts/ci/test-weights.tsv
#   scripts/ci/test-shards.sh split N WEIGHTS < list.json      # JSON array of N filtersets
#   scripts/ci/test-shards.sh check FULL.json SHARD1.json...   # exit 1 unless an exact cover
#   scripts/ci/test-shards.sh simulate N WEIGHTS <dir-or-junit.xml>...
#
# The unit of assignment is a binary plus a unit (the test name's first path segment, as
# in test-times.sh), so each shard's filterset stays short. `weights` sums a CI run's JUnit
# per unit; refresh it with
#   gh run download <run-id> -p 'junit-*' -D junit && scripts/ci/test-shards.sh weights junit
# `split` reads `cargo nextest list --message-format json` (the tests the filter selects),
# weighs each unit as its mean seconds per test times its selected tests (a unit missing
# from WEIGHTS takes the overall mean, so new tests still run), and hands units out longest
# first to the least-loaded shard. `check` reads the same list for the whole selection and
# for each shard's filterset, and fails unless every test is in exactly one shard.
# `simulate` compares a run's shard sums (one JUnit file per shard) with the split's.
set -euo pipefail

usage() { sed -n '2,18p' "$0" >&2; exit 2; }
files=()
add_junit() { # a directory is searched for *.xml, so a run's shards work as downloaded
  local a f
  for a in "$@"; do
    if [[ -d $a ]]; then
      while IFS= read -r f; do files+=("$f"); done < <(find "$a" -type f -name '*.xml' | sort)
    elif [[ -f $a ]]; then files+=("$a")
    else echo "test-shards: no such file or directory: $a" >&2; exit 2; fi
  done
  ((${#files[@]})) || { echo "test-shards: no JUnit XML found" >&2; exit 2; }
}

(($#)) || usage
cmd=$1; shift
case $cmd in
  weights) (($#)) || usage; add_junit "$@"; args=("${files[@]}") ;;
  split) (($# == 2)) || usage; args=("$@") ;;
  check) (($# >= 2)) || usage; args=("$@") ;;
  simulate) (($# >= 3)) || usage; add_junit "${@:3}"; args=("$1" "$2" "${files[@]}") ;;
  *) usage ;;
esac

# The program comes from -c, so `split` keeps stdin for the list.
prog=$(cat <<'PY'
import json
import re
import sys
import xml.etree.ElementTree as ET
from collections import defaultdict

cmd, args = sys.argv[1], sys.argv[2:]
UNIT = re.compile(r"^[A-Za-z0-9_]+$")

def unit(name):
    return name.split("::", 1)[0]

def junit(paths):
    """{path: [(binary, name, seconds)]}"""
    out = {}
    for path in paths:
        out[path] = [(s.get("name", ""), c.get("name", ""), float(c.get("time") or 0))
                     for s in ET.parse(path).getroot().iter("testsuite") for c in s.iter("testcase")]
    return out

def listed(path):
    """The (binary, name) pairs a nextest list JSON selects."""
    with (sys.stdin if path == "-" else open(path)) as f:
        data = json.load(f)
    return {(b, n) for b, suite in data["rust-suites"].items()
            for n, case in suite.get("testcases", {}).items()
            if case.get("filter-match", {}).get("status") == "matches"}

def load_weights(path):
    w = {}
    with open(path) as f:
        for line in f:
            if line.startswith("#") or not line.strip():
                continue
            b, u, secs, count = line.rstrip("\n").split("\t")
            w[(b, u)] = (float(secs), int(count))
    return w

def assign(tests, weights, n):
    """Map (binary, unit) to a shard 0..n-1, longest first into the least-loaded shard."""
    counts = defaultdict(int)
    for b, name in tests:
        counts[(b, unit(name))] += 1
    total_s = sum(s for s, _ in weights.values())
    total_c = sum(c for _, c in weights.values())
    default = total_s / total_c if total_c else 1.0
    def weight(k):
        s, c = weights.get(k, (0.0, 0))
        return (s / c if c else default) * counts[k]
    loads, shard_of = [0.0] * n, {}
    for k in sorted(counts, key=lambda k: (-weight(k), k)):
        i = min(range(n), key=lambda i: (loads[i], i))
        shard_of[k] = i
        loads[i] += weight(k)
    return shard_of

def filtersets(shard_of, n):
    by = [defaultdict(list) for _ in range(n)]
    for (b, u), i in sorted(shard_of.items()):
        if not UNIT.match(u) or "," in b or ")" in b:
            sys.exit(f"test-shards: cannot express unit {u!r} of binary {b!r} as a filterset")
        by[i][b].append(u)
    return [" | ".join(f"(binary_id(={b}) & test(/^({'|'.join(us)})(::|$)/))"
                       for b, us in sorted(s.items())) or "none()" for s in by]

if cmd == "weights":
    sums = defaultdict(lambda: [0.0, 0])
    for tests in junit(args).values():
        for b, name, t in tests:
            sums[(b, unit(name))][0] += t
            sums[(b, unit(name))][1] += 1
    print("# binary\tunit\tseconds\ttests  (scripts/ci/test-shards.sh weights; see its header)")
    for (b, u), (t, c) in sorted(sums.items()):
        print(f"{b}\t{u}\t{t:.2f}\t{c}")

elif cmd == "split":
    n, weights = int(args[0]), load_weights(args[1])
    print(json.dumps(filtersets(assign(listed("-"), weights, n), n)))

elif cmd == "check":
    full, shards = listed(args[0]), [listed(p) for p in args[1:]]
    seen = defaultdict(int)
    for s in shards:
        for t in s:
            seen[t] += 1
    missing = sorted(full - seen.keys())
    extra = sorted(seen.keys() - full)
    twice = sorted(t for t, c in seen.items() if c > 1)
    for label, items in (("in no shard", missing), ("not in the selection", extra), ("in more than one shard", twice)):
        for b, name in items[:20]:
            print(f"test-shards: {label}: {b} {name}", file=sys.stderr)
    if missing or extra or twice:
        sys.exit(1)
    print(f"test-shards: {len(full)} tests, each in exactly one of {len(shards)} shards")

elif cmd == "simulate":
    n, weights, runs = int(args[0]), load_weights(args[1]), junit(args[2:])
    old = [sum(t for _, _, t in tests) for tests in runs.values()]
    tests = [x for ts in runs.values() for x in ts]
    shard_of = assign({(b, name) for b, name, _ in tests}, weights, n)
    new = [0.0] * n
    for b, name, t in tests:
        new[shard_of[(b, unit(name))]] += t
    def spread(xs):
        xs = [x for x in xs if x > 0]
        return max(xs) / min(xs) if xs else 0.0
    print("| shard | old (slice) s | new (weighted) s |\n|---|---:|---:|")
    for i in range(max(len(old), n)):
        o = f"{old[i]:.1f}" if i < len(old) else ""
        w = f"{new[i]:.1f}" if i < n else ""
        print(f"| {i + 1} | {o} | {w} |")
    print(f"| max/min | {spread(old):.2f}x | {spread(new):.2f}x |")
PY
)
python3 -I -c "$prog" "$cmd" "${args[@]}"
