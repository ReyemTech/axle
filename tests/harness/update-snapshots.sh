#!/usr/bin/env bash
# Regenerates tests/harness/snapshots/ from the latest harness releases.
#
#   bash tests/harness/update-snapshots.sh              # every harness
#   bash tests/harness/update-snapshots.sh codex        # one
#
# Review the diff before committing it: a changed snapshot is a change in an interface Axle
# uses. Commit it with the Axle change that handles it (or a note that none is needed), so
# the nightly harness-compat run goes green and closes its issue.
set -euo pipefail

dir=$(cd "$(dirname "$0")" && pwd)
harnesses=("$@")
if ((${#harnesses[@]} == 0)); then harnesses=(codex claude-code); fi

rc=0
for h in "${harnesses[@]}"; do
  [[ -f $dir/$h.sh ]] || {
    echo "no check for $h (tests/harness/$h.sh)" >&2
    exit 2
  }
  echo "== $h"
  # 1 (a finding) is expected here: the snapshot was just rewritten. 2 is a failed run.
  UPDATE_SNAPSHOT=1 bash "$dir/$h.sh" || { s=$?; if ((s == 2)); then rc=2; fi; }
done
git -C "$dir" diff --stat -- snapshots/ || true
exit $rc
