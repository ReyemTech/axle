#!/usr/bin/env bash
# Decides whether a merge group holds nothing but a release-plz version bump.
#
#   scripts/ci/release-only.sh <base-sha> <head-sha>
#
# Exits 0 (release-only) when every one of these holds between the two commits, and 1
# otherwise:
#
#   - the changed files are a subset of CHANGELOG.md, Cargo.toml and Cargo.lock;
#   - in Cargo.toml, the only changed line is `version = "..."` in `[package]`;
#   - in Cargo.lock, the only changed line is the `version = "..."` of this crate's own
#     `[[package]]` entry (the name comes from Cargo.toml).
#
# Each file is compared with that one version line blanked out on both sides, so any other
# change (a dependency bump, another crate's version, a new section) counts. Anything
# unexpected, including a git error, is "not release-only": the caller then runs everything.
#
# The table test is scripts/ci/release-only.test.sh; it runs in CI.
set -euo pipefail

if [[ $# -ne 2 ]]; then
  echo "usage: $0 <base-sha> <head-sha>" >&2
  exit 2
fi
base=$1
head=$2

no() {
  echo "not release-only: $*"
  exit 1
}

changed=$(git diff --no-renames --name-only "$base" "$head") || no "git diff failed"
[[ -n $changed ]] || no "no changed files"

while IFS= read -r path; do
  case $path in
    CHANGELOG.md | Cargo.toml | Cargo.lock) ;;
    *) no "$path changed" ;;
  esac
done <<<"$changed"

# The file at a commit, or a failure when it does not exist there.
show() { git show "$1:$2" 2>/dev/null; }

# Cargo.toml with the `version` line of `[package]` blanked.
blank_manifest() {
  awk '
    /^[[:space:]]*\[/ { section = $0; sub(/[[:space:]]*(#.*)?$/, "", section) }
    section == "[package]" && !done && /^version[[:space:]]*=[[:space:]]*"[^"]*"[[:space:]]*$/ {
      print "version = <blanked>"; done = 1; next
    }
    { print }
  '
}

# Cargo.lock with the `version` line of the `[[package]]` entry named $1 blanked.
blank_lock() {
  awk -v crate="$1" '
    /^\[\[package\]\]$/ { target = 0 }
    $0 == "name = \"" crate "\"" { target = 1 }
    target && /^version = "[^"]*"$/ { print "version = <blanked>"; target = 0; next }
    { print }
  '
}

# A changed manifest or lock must exist on both sides (an added or deleted one is not a bump).
for rev in "$base" "$head"; do
  for file in Cargo.toml Cargo.lock; do
    if grep -qx "$file" <<<"$changed"; then
      show "$rev" "$file" >/dev/null || no "$file missing at $rev"
    fi
  done
done

# Compared byte for byte through cmp, not $(...), which would drop trailing newlines.
if grep -qx 'Cargo.toml' <<<"$changed"; then
  cmp -s <(show "$base" Cargo.toml | blank_manifest) <(show "$head" Cargo.toml | blank_manifest) ||
    no "Cargo.toml changed beyond the package version"
fi

if grep -qx 'Cargo.lock' <<<"$changed"; then
  crate=$(awk '
    /^[[:space:]]*\[/ { section = $0; sub(/[[:space:]]*(#.*)?$/, "", section) }
    section == "[package]" && /^name[[:space:]]*=/ {
      sub(/^name[[:space:]]*=[[:space:]]*"/, ""); sub(/".*/, ""); print; exit
    }
  ' < <(show "$head" Cargo.toml))
  [[ -n $crate ]] || no "no package name in Cargo.toml"
  cmp -s <(show "$base" Cargo.lock | blank_lock "$crate") <(show "$head" Cargo.lock | blank_lock "$crate") ||
    no "Cargo.lock changed beyond the $crate version"
fi

echo "release-only: $(paste -sd ' ' - <<<"$changed")"
