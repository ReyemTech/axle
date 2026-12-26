#!/usr/bin/env bash
# Deletes stale build units from cargo target directories without a full `cargo clean`.
#
#   scripts/sweep-target.sh [--hours N] [--incremental-hours N] [--incremental-cap-gb N]
#                          [--package NAME] [--dry-run] [--whole-dir-if-stale] TARGET_DIR...
#   scripts/sweep-target.sh --in-use DIR   # exit 0 when a cargo/rustc process uses DIR
#
# A build unit is a hash directory under <target>/<profile>/build/<package>/ (cargo's
# build-dir layout). Only units of --package (default axle-mcp, this crate) are swept: cargo
# rewrites those on every build, so one whose files were all last written more than N hours
# ago (default 24) belongs to a stale branch or feature set. Dependency units are not
# rewritten when reused, so their age says nothing and they are left alone. Incremental
# caches (<profile>/incremental/<crate>-<hash>/) grow fast, so they have their own window:
# 6 hours, or 2 when the target's volume has under 40 GB free, and 1 hour for a profile
# whose incremental dir is over --incremental-cap-gb (default 20). A target directory with
# a cargo process using it is skipped, so a running build is never cut off.
set -euo pipefail

hours=24
package=axle-mcp
dry=0
whole_dir_if_stale=0
incr_hours=
check=
incr_cap_gb="${AXLE_SWEEP_INCREMENTAL_CAP_GB:-20}"
targets=()
while [ $# -gt 0 ]; do
  case "$1" in
    --hours) hours="$2"; shift 2 ;;
    --incremental-hours) incr_hours="$2"; shift 2 ;;
    --incremental-cap-gb) incr_cap_gb="$2"; shift 2 ;;
    --package) package="$2"; shift 2 ;;
    --in-use) check="$2"; shift 2 ;;
    --dry-run) dry=1; shift ;;
    --whole-dir-if-stale) whole_dir_if_stale=1; shift ;;
    -h|--help) sed -n '2,16p' "$0"; exit 0 ;;
    *) targets+=("$1"); shift ;;
  esac
done
[ -n "$check" ] || [ ${#targets[@]} -gt 0 ] || { echo "usage: $0 [--hours N] [--incremental-hours N] [--incremental-cap-gb N] [--dry-run] TARGET_DIR..." >&2; exit 2; }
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
  # grep -q reads a here-string, not a pipe: under pipefail an early exit could hide a match.
  grep -qF -- "$dir" <<<"$(ps -Ao command | grep -E '(^|/)(cargo|rustc)( |$)' | grep -v grep)" && return 0
  for pid in $(pgrep -x cargo 2>/dev/null || true) $(pgrep -x rustc 2>/dev/null || true); do
    if [ -r "/proc/$pid/environ" ]; then
      local env cwd
      env="$(tr '\0' '\n' <"/proc/$pid/environ" 2>/dev/null || true)"
      case "$env" in
        *"CARGO_TARGET_DIR=$dir"*|*"CARGO_BUILD_BUILD_DIR=$dir"*) return 0 ;;
      esac
      cwd="$(readlink "/proc/$pid/cwd" 2>/dev/null || true)"
      [ "$cwd/target" = "$dir" ] && return 0
      grep -qF -- "$dir" <<<"$(tr '\0' ' ' <"/proc/$pid/cmdline" 2>/dev/null)" && return 0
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

if [ -n "$check" ]; then in_use "$(cd "$check" && pwd -P)"; exit; fi

free_gb() {
  # AXLE_SWEEP_FREE_GB overrides the measurement (tests).
  if [ -n "${AXLE_SWEEP_FREE_GB:-}" ]; then echo "$AXLE_SWEEP_FREE_GB"; return; fi
  df -Pk "$1" | awk 'NR==2 {print int($4 / 1048576)}'
}

size_kb() { du -sk "$1" | cut -f1; }

sweep_units() { # DIR MINUTES: remove each child dir with nothing written in the window
  find "$1" -mindepth 1 -maxdepth 1 -type d | while read -r unit; do
    [ -n "$(find "$unit" -mmin -"$2" -print -quit)" ] || remove "$unit"
  done
}

remove() {
  if [ "$dry" = 1 ]; then echo "would remove $1"; else rm -rf "$1"; fi
}

for t in "${targets[@]}"; do
  t="$(cd "$t" && pwd -P)"
  if in_use "$t"; then echo "skip $t: a cargo process is using it"; continue; fi
  before=$(du -sk "$t" | cut -f1)
  t_incr_hours="$incr_hours"
  if [ -z "$t_incr_hours" ]; then
    t_incr_hours=6
    [ "$(free_gb "$t")" -lt 40 ] && t_incr_hours=2
  fi
  if [ "$whole_dir_if_stale" = 1 ]; then
    if [ "$(basename "$t")" != target ]; then
      echo "refusing whole-directory sweep of non-target path: $t" >&2
      exit 2
    fi
    if [ -z "$(find "$t" -type f -mmin -"$mins" -print -quit)" ]; then
      remove "$t"
      continue
    fi
    # A live worktree target still gets its stale units and incremental caches swept.
    echo "keep $t: files changed within the last $hours hours"
  fi
  for profile in "$t"/*/; do
    [ -d "$profile/build" ] || [ -d "$profile/incremental" ] || continue
    # build/<package>/<hash>/: stale when nothing inside changed in the window.
    [ -d "$profile/build/$package" ] && sweep_units "$profile/build/$package" "$mins"
    if [ -d "$profile/incremental" ]; then
      incr="${profile%/}/incremental"
      incr_before=$(size_kb "$incr")
      h="$t_incr_hours"
      # Over the cap, keep only the last hour so one slot cannot fill the volume.
      [ "$incr_before" -gt $((incr_cap_gb * 1048576)) ] && h=1
      sweep_units "$incr" $((h * 60))
      echo "$incr: $((incr_before / 1024)) MB -> $(($(size_kb "$incr") / 1024)) MB (window ${h}h)"
    fi
  done
  after=$(du -sk "$t" | cut -f1)
  echo "$t: $((before / 1048576)) GB -> $((after / 1048576)) GB"
done
