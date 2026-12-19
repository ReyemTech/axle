#!/bin/sh
# Guardrail: migrations/sqlite and migrations/postgres hold the same file names, and every
# changed migration there is named YYYYMMDDHHMM_name.sql (AGENTS.md, "Migration versions").
set -eu
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
ls migrations/sqlite | grep '\.sql$' > "$dir/sqlite" || true
ls migrations/postgres | grep '\.sql$' > "$dir/postgres" || true
status=0
if ! diff "$dir/sqlite" "$dir/postgres" > "$dir/diff"; then
  echo "migrations/sqlite and migrations/postgres differ (< sqlite only, > postgres only):"
  grep '^[<>]' "$dir/diff"
  status=1
fi
# Changed files from `axl check`; a deleted one is listed too, so only existing files count.
list=${AXL_CHANGED_FILES_FILE:-/dev/null}
grep -E '^migrations/(sqlite|postgres)/[^/]+$' "$list" | while read -r f; do
  [ -e "$f" ] || continue
  if ! basename "$f" | grep -qE '^[0-9]{12}_[a-z0-9_]+\.sql$'; then
    echo "$f: a new migration is named YYYYMMDDHHMM_name.sql (UTC), and a shipped one is never edited"
    exit 1
  fi
done || status=1
exit $status
