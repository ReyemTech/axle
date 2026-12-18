#!/usr/bin/env bash
# Lists the integration test units and the test binary each one is compiled into.
#
#   scripts/ci/test-units.sh    # one `<unit> <binary>` line per unit
#
# A unit is a file `tests/<unit>.rs` or a directory `tests/<unit>/main.rs`. The files are not
# test binaries of their own (`autotests = false`): each is a module of one area binary,
# `tests/areas/<binary>.rs`, or of `ui` (`tests/ui/main.rs`), declared there with
# `#[path = "../<unit>.rs"]`. A unit's tests are named `<unit>::…` in its binary, except
# `ui`'s own modules, which are the `ui` binary's root. The CI scripts select, attest and
# report units; cargo and nextest see the binaries.
set -euo pipefail
# Byte order for the area glob, so macOS and Linux list `store` before `store_ship`.
export LC_ALL=C
root=${AFFECTED_TESTS_ROOT:-$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)}

[[ -e $root/tests/ui/main.rs ]] && echo "ui ui"
for f in "$root"/tests/areas/*.rs "$root"/tests/ui/main.rs; do
  [[ -e $f ]] || continue
  case $f in
    */ui/main.rs) bin=ui ;;
    *) bin=${f##*/} bin=${bin%.rs} ;;
  esac
  sed -nE 's@^#\[path = "\.\./([A-Za-z0-9_]+)(\.rs|/main\.rs)"\]$@\1@p' "$f" |
    while IFS= read -r unit; do echo "$unit $bin"; done
done
