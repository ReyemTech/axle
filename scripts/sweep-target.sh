#!/usr/bin/env bash
# Deletes stale build units from cargo target directories without a full `cargo clean`.
#
#   scripts/sweep-target.sh [--hours N] [--package NAME] [--dry-run]
#                          [--whole-dir-if-stale] TARGET_DIR...
#
# A build unit is a hash directory under <target>/<profile>/build/<package>/ (cargo's
# build-dir layout). Only units of --package (default axle-mcp, this crate) are swept: cargo
# rewrites those on every build, so one whose files were all last written more than N hours
# ago (default 24) belongs to a stale branch or feature set. Dependency units are not
# rewritten when reused, so their age says nothing and they are left alone. Incremental
# caches older than N hours go too. A target directory with a cargo process using it is
# skipped, so a running build is never cut off.
set -euo pipefail

hours=24
package=axle-mcp
dry=0
whole_dir_if_stale=0
targets=()
while [ $# -gt 0 ]; do
  case "$1" in
    --hours) hours="$2"; shift 2 ;;
    --package) package="$2"; shift 2 ;;
    --dry-run) dry=1; shift ;;
    --whole-dir-if-stale) whole_dir_if_stale=1; shift ;;
    -h|--help) sed -n '2,12p' "$0"; exit 0 ;;
    *) targets+=("$1"); shift ;;
  esac
done
[ ${#targets[@]} -gt 0 ] || { echo "usage: $0 [--hours N] [--dry-run] TARGET_DIR..." >&2; exit 2; }
mins=$((hours * 60))

in_use() {
  # Match the path in a build process's argv or environment. Linux does not support `ps -E`,
  # so read /proc directly there; keep the ps fallback for macOS.
  local dir="$1"
  if [[ -n "${AXLE_CARGO_CACHE_ROOT:-}" && "$dir" == "$AXLE_CARGO_CACHE_ROOT/slot-0/"* ]] \
    && { pgrep -x cargo >/dev/null 2>&1 || pgrep -x rustc >/dev/null 2>&1; }; then
    # Direct `cargo` commands use slot 0 via ~/.cargo/config.toml, so they have no target-dir
    # environment variable to match. Conservatively preserve slot 0 while any Rust build runs.
    return 0
  fi
  # shellcheck disable=SC2009 # `ps -A` works on macOS as well as Linux.
  ps -Ao command | grep -E '(^|/)(cargo|rustc)( |$)' | grep -v grep | grep -qF "$dir" && return 0
  for pid in $(pgrep -x cargo 2>/dev/null || true) $(pgrep -x rustc 2>/dev/null || true); do
    if [ -r "/proc/$pid/environ" ]; then
      local env cwd
      env="$(tr '\0' '\n' <"/proc/$pid/environ" 2>/dev/null || true)"
      case "$env" in
        *"CARGO_TARGET_DIR=$dir"*|*"CARGO_BUILD_BUILD_DIR=$dir"*) return 0 ;;
      esac
      cwd="$(readlink "/proc/$pid/cwd" 2>/dev/null || true)"
      [ "$cwd/target" = "$dir" ] && return 0
      tr '\0' ' ' <"/proc/$pid/cmdline" 2>/dev/null | grep -qF -- "$dir" && return 0
    else
      # macOS has no /proc. `ps -E` includes the process environment; both Cargo paths
      # matter because the wrapper gives target/ and build/ separate slot directories.
      local process_env
      process_env="$(ps -E -p "$pid" -o command= 2>/dev/null || true)"
      case "$process_env" in
        *"CARGO_TARGET_DIR=$dir"*|*"CARGO_BUILD_BUILD_DIR=$dir"*) return 0 ;;
      esac
    fi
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
  if [ "$whole_dir_if_stale" = 1 ]; then
    if [ "$(basename "$t")" != target ]; then
      echo "refusing whole-directory sweep of non-target path: $t" >&2
      exit 2
    fi
    if [ -n "$(find "$t" -type f -mmin -"$mins" -print -quit)" ]; then
      echo "keep $t: files changed within the last $hours hours"
    else
      remove "$t"
    fi
    continue
  fi
  for profile in "$t"/*/; do
    [ -d "$profile/build" ] || [ -d "$profile/incremental" ] || continue
    # build/<package>/<hash>/: stale when nothing inside changed in the window.
    if [ -d "$profile/build/$package" ]; then
      find "$profile/build/$package" -mindepth 1 -maxdepth 1 -type d | while read -r unit; do
        [ -n "$(find "$unit" -mmin -"$mins" -print -quit)" ] || remove "$unit"
      done
    fi
    if [ -d "$profile/incremental" ]; then
      find "$profile/incremental" -mindepth 1 -maxdepth 1 -type d | while read -r unit; do
        [ -n "$(find "$unit" -mmin -"$mins" -print -quit)" ] || remove "$unit"
      done
    fi
  done
  after=$(du -sk "$t" | cut -f1)
  echo "$t: $((before / 1048576)) GB -> $((after / 1048576)) GB"
done
