#!/bin/sh
# Guardrail: every `Store` trait method has a timed delegate in src/store/metered.rs
# (AGENTS.md: a new store method gets "a one-line timed delegate in src/store/metered.rs").
set -eu
store=${1:-src/store/mod.rs}
metered=${2:-src/store/metered.rs}
names() { grep -oE '^    (async )?fn [a-z_0-9]+' | sed -E 's/.*fn //' | sort -u; }
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
awk '/^pub trait Store[: ]/{on=1} on{print} on&&/^}/{exit}' "$store" | names > "$dir/trait"
names < "$metered" > "$dir/metered"
if [ ! -s "$dir/trait" ]; then
  echo "no Store trait methods found in $store"
  exit 1
fi
missing=$(comm -23 "$dir/trait" "$dir/metered")
if [ -n "$missing" ]; then
  echo "Store methods with no delegate in $metered:"
  printf '  %s\n' $missing
  exit 1
fi
