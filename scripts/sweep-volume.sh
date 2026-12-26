#!/usr/bin/env bash
# Hourly cleanup of an external build volume (default /Volumes/ReyemTech) so builds stop
# filling the disk. `install-cargo-sweeper.sh --volume-sweep` installs it as
# ~/.local/bin/axl-disk-sweep.sh, beside sweep-target.sh as axl-sweep-target.sh.
# - Sweeps stale axle-mcp build units and incremental caches from every build/target dir
#   (sweep-target.sh skips a dir while a cargo process uses it, and picks the incremental
#   window: 6h, 2h under 40 GB free, 1h for a profile over its size cap).
# - Removes per-worktree cargo-build/<hash> dirs (not slotN) idle for a day.
# - Removes test fake-bin dirs under tmp/ older than a day.
# Under 40 GB free, the unit sweep tightens from 24h to 6h.
#
#   sweep-volume.sh [--dry-run]
set -uo pipefail
shopt -s nullglob
vol="${AXLE_SWEEP_VOLUME:-/Volumes/ReyemTech}"
dry=()
[ "${1:-}" != "--dry-run" ] || dry=(--dry-run)
[ -d "$vol" ] || exit 0
# A launchd job needs Full Disk Access (or Removable Volumes) on its launcher to read it.
ls "$vol/cargo-build" >/dev/null 2>&1 || { echo "== $(date '+%F %T') no read access to $vol (grant the launchd job's launcher Full Disk Access)"; exit 1; }
here="$(cd "$(dirname "$0")" && pwd -P)"
sweep="$here/axl-sweep-target.sh"
[ -x "$sweep" ] || sweep="$here/sweep-target.sh"

free_gb() { df -Pk "$vol" | awk 'NR==2 {print int($4 / 1048576)}'; }
remove() {
  if [ ${#dry[@]} -gt 0 ]; then echo "would remove $1"; else echo "remove $1"; rm -rf "$1"; fi
}

echo "== $(date '+%F %T') free $(free_gb) GB"
hours=24
[ "$(free_gb)" -lt 40 ] && hours=6

for d in "$vol"/cargo-build/slot* "$vol"/cargo-build-runner "$vol"/cargo-target/slot* "$vol"/cargo-target/*/slot*; do
  [ -d "$d" ] && "$sweep" --hours "$hours" ${dry[@]+"${dry[@]}"} "$d"
done

# Per-worktree build dirs from builds that didn't pin a slot: gone once nothing inside
# changed for a day.
for d in "$vol"/cargo-build/*/; do
  case "$(basename "$d")" in slot*) continue ;; esac
  [ -n "$(find "$d" -mmin -1440 -print -quit)" ] && continue
  # Cargo can use a cache without writing to it (reused artifacts, waiting on a lock).
  if "$sweep" --in-use "$d"; then echo "skip $d: a cargo process is using it"; continue; fi
  remove "$d"
done
# Test fake-bin leftovers. Other tmp/ entries may be scratch worktrees with uncommitted
# work, so they are left alone.
for d in "$vol"/tmp/axl-fake-bin-*; do
  [ -n "$(find "$d" -maxdepth 0 -mmin +1440)" ] && remove "$d"
done

echo "== done, free $(free_gb) GB"
