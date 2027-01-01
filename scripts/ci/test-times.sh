#!/usr/bin/env bash
# Where the test suite's time goes, from nextest JUnit reports.
#
#   scripts/ci/test-times.sh [--max-total SECONDS] [--top N] <dir-or-junit.xml>...
#
# A directory is searched for *.xml, so a CI run's shards work as downloaded:
#   gh run download <run-id> -p 'junit-*' -D junit && scripts/ci/test-times.sh junit
# Prints the summed test seconds and count, then sums per test binary (the nextest
# testsuite, e.g. axle-mcp::ui), per unit (the test name's first path segment), per
# backend (names ending ::sqlite or ::postgres), and the slowest tests. With --max-total
# it exits 1 when the total exceeds SECONDS.
set -euo pipefail

max_total=""
top=30
files=()
while (($#)); do
  case "$1" in
    --max-total) max_total="$2"; shift 2 ;;
    --top) top="$2"; shift 2 ;;
    -h | --help) sed -n '2,11p' "$0"; exit 0 ;;
    *)
      if [[ -d "$1" ]]; then
        while IFS= read -r f; do files+=("$f"); done < <(find "$1" -type f -name '*.xml' | sort)
      elif [[ -f "$1" ]]; then
        files+=("$1")
      else
        echo "test-times: no such file or directory: $1" >&2; exit 2
      fi
      shift ;;
  esac
done
if ((${#files[@]} == 0)); then
  echo "test-times: no JUnit XML given (usage: test-times.sh [--max-total S] <dir-or-xml>...)" >&2
  exit 2
fi

python3 -I - "$max_total" "$top" "${files[@]}" <<'PY'
import sys
import xml.etree.ElementTree as ET
from collections import defaultdict

max_total, top, paths = sys.argv[1], int(sys.argv[2]), sys.argv[3:]
tests = []  # (seconds, binary, name)
for path in paths:
    for suite in ET.parse(path).getroot().iter("testsuite"):
        for case in suite.iter("testcase"):
            tests.append((float(case.get("time") or 0), suite.get("name", ""), case.get("name", "")))

def backend(name):
    for b in ("sqlite", "postgres"):
        if name.endswith("::" + b):
            return b
    return "neither"

def table(title, key):
    sums, counts = defaultdict(float), defaultdict(int)
    for t, binary, name in tests:
        k = key(binary, name)
        sums[k] += t
        counts[k] += 1
    print(f"\n{title}")
    for k in sorted(sums, key=lambda k: (-sums[k], k)):
        print(f"  {sums[k]:10.1f} s  {counts[k]:6d}  {k}")

total = sum(t for t, _, _ in tests)
print(f"total: {total:.1f} s over {len(tests)} tests in {len(paths)} file(s)")
table("per binary (s, tests):", lambda b, n: b)
table("per unit (s, tests):", lambda b, n: n.split("::", 1)[0])
table("per backend (s, tests):", lambda b, n: backend(n))
print(f"\nslowest {top}:")
for t, binary, name in sorted(tests, key=lambda x: (-x[0], x[1], x[2]))[:top]:
    print(f"  {t:10.3f} s  {binary}  {name}")

if max_total and total > float(max_total):
    print(f"\ntest-times: total {total:.1f} s exceeds --max-total {max_total} s", file=sys.stderr)
    sys.exit(1)
PY
