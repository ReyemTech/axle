#!/usr/bin/env bash
# Table test for scripts/ci/release-only.sh. Runs in CI (the `changes` job).
#
#   bash scripts/ci/release-only.test.sh
#
# Each case builds a throwaway git repository with a base commit shaped like this crate,
# applies one change as the head commit, and checks the script's verdict.
set -euo pipefail

script="$(cd "$(dirname "$0")" && pwd)/release-only.sh"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
failures=0

manifest() { # VERSION DEP_VERSION
  cat <<EOF
[package]
name = "axle-mcp"
version = "$1"
edition = "2024"

[dependencies]
serde = { version = "$2", features = ["derive"] }
EOF
}

lock() { # VERSION SERDE_VERSION
  cat <<EOF
version = 4

[[package]]
name = "axle-mcp"
version = "$1"
dependencies = [
 "serde",
]

[[package]]
name = "serde"
version = "$2"
EOF
}

# A fresh repository at its base commit; prints its path.
base_repo() {
  local dir
  dir=$(mktemp -d "$work/repo.XXXXXX")
  git -C "$dir" init -q
  git -C "$dir" config user.email ci@example.invalid
  git -C "$dir" config user.name ci
  git -C "$dir" config commit.gpgsign false
  manifest 0.1.0 1.0.0 >"$dir/Cargo.toml"
  lock 0.1.0 1.0.0 >"$dir/Cargo.lock"
  printf '# Changelog\n' >"$dir/CHANGELOG.md"
  mkdir -p "$dir/src"
  printf 'fn main() {}\n' >"$dir/src/main.rs"
  git -C "$dir" add -A
  git -C "$dir" commit -qm base
  echo "$dir"
}

# check NAME EXPECTED CHANGE
#   EXPECTED is yes (exit 0) or no (exit 1). CHANGE is a shell snippet run in the repo.
check() {
  local name=$1 expected=$2 change=$3 dir got out
  dir=$(base_repo)
  (cd "$dir" && eval "$change")
  git -C "$dir" add -A
  git -C "$dir" commit -qm head --allow-empty
  if out=$(cd "$dir" && bash "$script" HEAD~1 HEAD 2>&1); then
    got=yes
  else
    got=no
  fi
  if [[ $got != "$expected" ]]; then
    echo "FAIL $name"
    echo "  expected: $expected"
    echo "  got:      $got ($out)"
    failures=$((failures + 1))
  else
    echo "ok   $name ($out)"
  fi
}

RELEASE='manifest 0.1.1 1.0.0 >Cargo.toml; lock 0.1.1 1.0.0 >Cargo.lock;
  printf "# Changelog\n\n## 0.1.1\n" >CHANGELOG.md'

check "release bump" yes "$RELEASE"
check "changelog only" yes 'printf "# Changelog\n\n## 0.1.1\n" >CHANGELOG.md'
check "manifest and lock version only" yes 'manifest 0.1.1 1.0.0 >Cargo.toml; lock 0.1.1 1.0.0 >Cargo.lock'
check "source file too" no "$RELEASE; printf 'fn main() { }\n' >src/main.rs"
check "new file too" no "$RELEASE; printf x >notes.txt"
check "dependency bump in Cargo.toml" no \
  'manifest 0.1.1 1.0.1 >Cargo.toml; lock 0.1.1 1.0.0 >Cargo.lock'
check "other package version in Cargo.lock" no \
  'manifest 0.1.1 1.0.0 >Cargo.toml; lock 0.1.1 1.0.1 >Cargo.lock'
check "new line in [package]" no \
  'manifest 0.1.1 1.0.0 | sed "/^edition/a\\
publish = false" >Cargo.toml; lock 0.1.1 1.0.0 >Cargo.lock'
check "trailing blank line in Cargo.toml" no \
  '{ manifest 0.1.1 1.0.0; echo; } >Cargo.toml; lock 0.1.1 1.0.0 >Cargo.lock'
check "Cargo.lock deleted" no 'rm Cargo.lock'
check "no changes" no ':'

# A bad argument is a usage error, not a skip.
if bash "$script" onlyone </dev/null >/dev/null 2>&1; then
  echo "FAIL bad argument exits 0"
  failures=$((failures + 1))
else
  echo "ok   bad argument"
fi

if ((failures > 0)); then
  echo "$failures failure(s)"
  exit 1
fi
echo "all passed"
