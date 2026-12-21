#!/usr/bin/env bash
# Sweep idle shared Cargo slots and old per-worktree build output. Never delete source.
set -euo pipefail

repo_root="$(cd "$(dirname "$0")/.." && pwd -P)"
cache_root="${AXLE_CARGO_CACHE_ROOT:-${XDG_CACHE_HOME:-$HOME/.cache}/axle/cargo}"
export AXLE_CARGO_CACHE_ROOT="$cache_root"
worktrees="${AXLE_WORKTREES_DIR:-$repo_root/.worktrees}"
hours="${AXLE_CARGO_CACHE_MAX_AGE_HOURS:-24}"
dry_run=0
[ "${1:-}" != "--dry-run" ] || dry_run=1

targets=()
for candidate in "$cache_root"/slot-*/target "$cache_root"/slot-*/build; do
  [ -d "$candidate" ] && targets+=("$candidate")
done
if [ -d "$worktrees" ]; then
  for candidate in "$worktrees"/*/target; do
    [ -d "$candidate" ] && targets+=("$candidate")
  done
fi

if [ "${#targets[@]}" -eq 0 ]; then
  echo "no Cargo cache directories found under $cache_root or $worktrees"
  exit 0
fi

for candidate in "${targets[@]}"; do
  args=(--hours "$hours")
  [ "$dry_run" = 0 ] || args+=(--dry-run)
  if [[ "$candidate" == "$worktrees"/*/target ]]; then
    args+=(--whole-dir-if-stale)
  fi
  args+=("$candidate")
  "$repo_root/scripts/sweep-target.sh" "${args[@]}"
done
