#!/bin/sh
# Guardrail: tests make fake executables with tests/common/fake_bin.rs (`fake_bin`), never
# fs::write plus chmod / set_permissions, which fails now and then with ETXTBSY (AGENTS.md).
# Checks only lines this branch adds under tests/.
set -eu
default=$(git symbolic-ref -q refs/remotes/origin/HEAD || echo refs/remotes/origin/main)
if ! base=$(git merge-base HEAD "$default" 2>/dev/null); then
  echo "no merge-base with $default: skipped"
  exit 0
fi
pattern='set_permissions|chmod'
list=${AXL_CHANGED_FILES_FILE:-/dev/null}
found=$(grep -E '^tests/.*\.rs$' "$list" | grep -vx 'tests/common/fake_bin.rs' | while read -r f; do
  [ -e "$f" ] || continue
  if git cat-file -e "$base:$f" 2>/dev/null; then
    git diff --no-color --no-ext-diff -U0 "$base" -- "$f" | grep -E '^\+[^+]' | grep -E "$pattern" |
      sed "s|^|$f: |" || true
  else
    grep -nE "$pattern" "$f" | sed "s|^|$f:|" || true
  fi
done)
if [ -n "$found" ]; then
  echo "added permission changes under tests/ (use tests/common/fake_bin.rs \`fake_bin\`; a"
  echo "test that really checks file modes can be overridden with --reason fake_bin=\"why\"):"
  printf '%s\n' "$found"
  exit 1
fi
