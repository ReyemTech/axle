#!/usr/bin/env bash
# Decides whether a merge group holds nothing but a release-plz version bump.
#
#   scripts/ci/release-only.sh <base-sha> <head-sha>
#
# Exits 0 (release-only) when every one of these holds between the two commits, and 1
# otherwise:
#
#   - the changed files are a subset of CHANGELOG.md, Cargo.toml and Cargo.lock;
#   - in Cargo.toml, the only changed lines are `version = "..."` in `[package]` and in
#     `[workspace.package]`;
#   - in Cargo.lock, the only changed lines are the `version = "..."` of the workspace's own
#     `[[package]]` entries (the root package and each `members` path's package).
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

# Cargo.toml with the `version` line of `[package]` and of `[workspace.package]` blanked
# (the workspace's members inherit the latter, which release-plz bumps).
blank_manifest() {
  awk '
    /^[[:space:]]*\[/ { section = $0; sub(/[[:space:]]*(#.*)?$/, "", section) }
    (section == "[package]" || section == "[workspace.package]") && !done[section] &&
      /^version[[:space:]]*=[[:space:]]*"[^"]*"[[:space:]]*$/ {
      print "version = <blanked>"; done[section] = 1; next
    }
    { print }
  '
}

# Cargo.lock with the `version` line of each `[[package]]` entry named in $1 (space-separated)
# blanked.
blank_lock() {
  awk -v crates="$1" '
    BEGIN { n = split(crates, list, " "); for (i = 1; i <= n; i++) own[list[i]] = 1 }
    /^\[\[package\]\]$/ { target = 0 }
    /^name = "[^"]*"$/ { name = $0; sub(/^name = "/, "", name); sub(/"$/, "", name); if (name in own) target = 1 }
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
  # The `[package]` name of a manifest on stdin.
  package_name() {
    awk '
      /^[[:space:]]*\[/ { section = $0; sub(/[[:space:]]*(#.*)?$/, "", section) }
      section == "[package]" && /^name[[:space:]]*=/ {
        sub(/^name[[:space:]]*=[[:space:]]*"/, ""); sub(/".*/, ""); print; exit
      }
    '
  }
  crates=$(show "$head" Cargo.toml | package_name)
  [[ -n $crates ]] || no "no package name in Cargo.toml"
  # Workspace members other than the root (`members = [".", "crates/axl"]` on one line).
  members=$(show "$head" Cargo.toml |
    sed -n 's/^members[[:space:]]*=[[:space:]]*\[\(.*\)\][[:space:]]*$/\1/p' | tr ',' '\n' |
    sed 's/^[[:space:]]*"//; s/"[[:space:]]*$//' | grep -vx '\.' || true)
  for member in $members; do
    name=$(show "$head" "$member/Cargo.toml" | package_name) || no "no $member/Cargo.toml"
    [[ -n $name ]] || no "no package name in $member/Cargo.toml"
    crates="$crates $name"
  done
  cmp -s <(show "$base" Cargo.lock | blank_lock "$crates") <(show "$head" Cargo.lock | blank_lock "$crates") ||
    no "Cargo.lock changed beyond the $crates versions"
fi

echo "release-only: $(paste -sd ' ' - <<<"$changed")"
