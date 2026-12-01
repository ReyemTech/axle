#!/usr/bin/env bash
# Deletes stale build units from cargo target directories without a full `cargo clean`.
#
#   scripts/sweep-target.sh [--hours N] [--dry-run] TARGET_DIR...
#
# A build unit is a hash directory under <target>/<profile>/build/<package>/ (cargo's
# build-dir layout) or a file group in <target>/<profile>/deps/. One whose files were all
# last written more than N hours ago (default 24) is removed. Incremental caches older than
# N hours go too. A target directory with a cargo process using it is skipped, so a running
# build is never cut off.
set -euo pipefail

hours=24
dry=0
targets=()
while [ $# -gt 0 ]; do
  case "$1" in
    --hours) hours="$2"; shift 2 ;;
    --dry-run) dry=1; shift ;;
    -h|--help) sed -n '2,10p' "$0"; exit 0 ;;
    *) targets+=("$1"); shift ;;
  esac
done
[ ${#targets[@]} -gt 0 ] || { echo "usage: $0 [--hours N] [--dry-run] TARGET_DIR..." >&2; exit 2; }
mins=$((hours * 60))

in_use() {
  # A cargo or rustc process whose command line or environment names this target dir.
  local dir="$1"
  ps -Ao command | grep -E '(^|/)(cargo|rustc)( |$)' | grep -v grep | grep -qF "$dir" && return 0
  for pid in $(pgrep -x cargo 2>/dev/null); do
    ps -E -p "$pid" -o command= 2>/dev/null | grep -qF "CARGO_TARGET_DIR=$dir" && return 0
  done
  return 1
}

remove() {
  if [ "$dry" = 1 ]; then echo "would remove $1"; else rm -rf "$1"; fi
}

for t in "${targets[@]}"; do
  t="$(cd "$t" && pwd -P)"
  if in_use "$t"; then echo "skip $t: a cargo process is using it"; continue; fi
  before=$(du -sk "$t" | cut -f1)
  for profile in "$t"/*/; do
    [ -d "$profile/build" ] || [ -d "$profile/deps" ] || [ -d "$profile/incremental" ] || continue
    # build/<package>/<hash>/: stale when nothing inside changed in the window.
    if [ -d "$profile/build" ]; then
      find "$profile/build" -mindepth 2 -maxdepth 2 -type d | while read -r unit; do
        [ -n "$(find "$unit" -mmin -"$mins" -print -quit)" ] || remove "$unit"
      done
    fi
    # Old layout: deps/ files and incremental/ sessions.
    [ -d "$profile/deps" ] && find "$profile/deps" -maxdepth 1 -type f -mmin +"$mins" | while read -r f; do remove "$f"; done
    if [ -d "$profile/incremental" ]; then
      find "$profile/incremental" -mindepth 1 -maxdepth 1 -type d | while read -r unit; do
        [ -n "$(find "$unit" -mmin -"$mins" -print -quit)" ] || remove "$unit"
      done
    fi
  done
  after=$(du -sk "$t" | cut -f1)
  echo "$t: $((before / 1048576)) GB -> $((after / 1048576)) GB"
done
