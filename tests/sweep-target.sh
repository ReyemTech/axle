#!/usr/bin/env bash
# Self-check for scripts/sweep-target.sh's incremental-cache windows, on a throwaway fixture.
#   bash tests/sweep-target.sh
set -euo pipefail
repo="$(cd "$(dirname "$0")/.." && pwd -P)"
sweep="$repo/scripts/sweep-target.sh"
work="$(mktemp -d)"
pid=
trap '[ -z "$pid" ] || kill "$pid" 2>/dev/null; rm -rf "$work"' EXIT
unset AXLE_CARGO_CACHE_ROOT AXLE_SWEEP_INCREMENTAL_CAP_GB
fails=0

ago() { date -v-"$1"M +%Y%m%d%H%M 2>/dev/null || date -d "-$1 min" +%Y%m%d%H%M; }
unit() { # NAME MINUTES_AGO: an incremental cache last written that long ago
  local d="$work/target/debug/incremental/$1"
  mkdir -p "$d" && head -c 4096 /dev/zero >"$d/f"
  touch -t "$(ago "$2")" "$d/f" "$d"
}
fixture() {
  rm -rf "$work/target"
  unit old-10h 600; unit mid-3h 180; unit warm-90m 90; unit fresh-10m 10
}
expect() { # DESC OUTPUT REMOVED... (names not listed must be kept)
  local desc="$1" out="$2" name want got start=$fails; shift 2
  for name in old-10h mid-3h warm-90m fresh-10m; do
    want=keep; [[ " $* " == *" $name "* ]] && want=remove
    got=keep; grep -q "would remove .*/incremental/$name\$" <<<"$out" && got=remove
    if [ "$want" != "$got" ]; then echo "FAIL $desc: $name want $want, got $got"; fails=$((fails + 1)); fi
  done
  grep -q 'incremental: .* MB -> .* MB (window' <<<"$out" || { echo "FAIL $desc: no size line"; fails=$((fails + 1)); }
  [ "$fails" != "$start" ] || echo "ok   $desc"
}

fixture
expect "default 6h window" "$(AXLE_SWEEP_FREE_GB=500 "$sweep" --dry-run "$work/target")" old-10h
expect "under 40 GB free: 2h" "$(AXLE_SWEEP_FREE_GB=10 "$sweep" --dry-run "$work/target")" old-10h mid-3h
expect "over the cap: 1h" "$(AXLE_SWEEP_FREE_GB=500 "$sweep" --dry-run --incremental-cap-gb 0 "$work/target")" old-10h mid-3h warm-90m
expect "explicit --incremental-hours" "$(AXLE_SWEEP_FREE_GB=500 "$sweep" --dry-run --incremental-hours 12 "$work/target")"

# A real run removes what the dry run listed and logs before and after.
out="$(AXLE_SWEEP_FREE_GB=10 "$sweep" "$work/target")"
left="$(find "$work/target/debug/incremental" -mindepth 1 -maxdepth 1 -exec basename {} \; | sort | tr '\n' ' ')"
[ "$left" = "fresh-10m warm-90m " ] || { echo "FAIL real run left: $left"; fails=$((fails + 1)); }
grep -q '(window 2h)' <<<"$out" || { echo "FAIL real run log: $out"; fails=$((fails + 1)); }
echo "ok   real run removes stale caches"

# In use: a process named cargo whose arguments name the target is never swept.
fixture
mkdir -p "$work/bin"
printf '#!/bin/sh\nsleep 30\n' >"$work/bin/cargo" && chmod +x "$work/bin/cargo"
"$work/bin/cargo" "$(cd "$work/target" && pwd -P)" &
pid=$!
sleep 1
out="$(AXLE_SWEEP_FREE_GB=10 "$sweep" --dry-run --incremental-cap-gb 0 "$work/target")"
if grep -q '^skip .*a cargo process is using it' <<<"$out" && ! grep -q 'would remove' <<<"$out"; then
  echo "ok   in-use target skipped"
else
  echo "FAIL in-use: $out"; fails=$((fails + 1))
fi

kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null || true; pid=

# sweep-volume.sh: an idle (old) unpinned cargo-build/<hash> dir that a cargo process names
# is kept; an idle one nobody uses is removed.
vol="$work/vol"
mkdir -p "$vol/cargo-build/busy/f" "$vol/cargo-build/idle/f"
touch -t "$(ago 2880)" "$vol/cargo-build/busy/f" "$vol/cargo-build/busy" "$vol/cargo-build/idle/f" "$vol/cargo-build/idle"
"$work/bin/cargo" "$(cd "$vol/cargo-build/busy" && pwd -P)" &
pid=$!
sleep 1
out="$(AXLE_SWEEP_VOLUME="$vol" "$repo/scripts/sweep-volume.sh" --dry-run)"
if grep -q '^skip .*/busy/: a cargo process is using it' <<<"$out" \
  && ! grep -q 'would remove .*/busy' <<<"$out" && grep -q 'would remove .*/idle' <<<"$out"; then
  echo "ok   sweep-volume keeps an in-use cache dir"
else
  echo "FAIL sweep-volume in-use: $out"; fails=$((fails + 1))
fi

if [ "$fails" != 0 ]; then echo "$fails failed"; exit 1; fi
echo "all sweep-target checks passed"
