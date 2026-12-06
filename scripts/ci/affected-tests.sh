#!/usr/bin/env bash
# Decides what CI runs for a set of changed paths.
#
#   git diff --name-only origin/main...HEAD | scripts/ci/affected-tests.sh
#   scripts/ci/affected-tests.sh --all
#
# Reads one changed path per line on stdin and prints GitHub Actions outputs:
#
#   code=true|false     a Rust build is needed: lint, the test archive and the test shards
#   filter=<filterset>  the nextest filterset the test shards run (`all()` for everything)
#   helm=true|false     run the Helm chart job
#   docker=true|false   run the Docker smoke test
#
# `--all` (merge queue, pushes to main, the `ci:full` label) turns everything on and ignores
# stdin. A path this map does not know turns everything on too, so the map only has to be
# right about what it lists. Pull requests run the affected subset; the merge queue always
# runs the whole suite, so a dependency the map misses bounces a queue entry instead of
# breaking main. Widen the map from real misses, not up front.
#
# The table test is scripts/ci/affected-tests.test.sh; it runs in CI.
set -euo pipefail

all=false
case "${1:-}" in
  --all) all=true ;;
  "") ;;
  *)
    echo "usage: $0 [--all] < changed-paths" >&2
    exit 2
    ;;
esac

code=false
helm=false
docker=false
# Filterset terms, one per line, in first-seen order.
terms=""

add() {
  local t
  for t in "$@"; do
    case $'\n'"$terms" in
      *$'\n'"$t"$'\n'*) ;;
      *) terms+="$t"$'\n' ;;
    esac
  done
}

# Rust code whose tests are mapped: build, smoke, and run these test binaries.
rust() {
  code=true
  docker=true
  add "$@"
}

if [[ $all == false ]]; then
  while IFS= read -r path || [[ -n $path ]]; do
    [[ -z $path ]] && continue
    case $path in
      # Shared test helpers and fixtures: any binary may use them.
      tests/common/* | tests/fixtures/*) all=true ;;

      # Nightly harness checks (harness-compat.yml): no Rust; the `changes` job shellchecks them.
      tests/harness/*) ;;
      # A test file runs its own binary; a directory with a `main.rs` (`tests/ui/`,
      # `tests/store_isolation/`) is one binary named after the directory.
      tests/*/*)
        name=${path#tests/}
        rust "binary(${name%%/*})"
        ;;
      tests/untrusted_inputs.rs) rust 'binary(untrusted_inputs)' ;;
      tests/*.rs)
        name=${path#tests/}
        rust "binary(${name%.rs})"
        ;;
      tests/helm.sh | deploy/helm/*) helm=true ;;
      tests/smoke.sh | Dockerfile | .dockerignore) docker=true ;;

      src/store/* | migrations/*)
        rust 'binary(store_*)' 'binary(migrations)' 'binary(pg_round_trips)'
        ;;
      src/service/wake/*)
        rust 'binary(wake_*)' 'binary(autonomy_*)' 'binary(hook*)'
        ;;
      # The served installer script has its own test binary.
      templates/install.sh)
        rust 'binary(install_script)'
        ;;
      # Release helpers that tests run against fixtures.
      scripts/release/*)
        rust 'binary(brew_formula)'
        ;;
      src/ui/* | templates/* | static/*)
        rust 'binary(ui*)'
        ;;
      src/bridge/* | src/hook/*)
        rust 'binary(bridge)' 'binary(hook*)' 'binary(adapter*)' 'binary(driver_*)'
        ;;
      src/install/*)
        rust 'binary(install_*)'
        ;;

      # The rest of src/ (service, http, mcp, cli, delivery, …), including Markdown there.
      src/*) all=true ;;

      # Docs. Checked after src/ and templates/, which hold Markdown the binary embeds
      # (src/install/instructions.md).
      docs/* | *.md | LICENSE | .github/ISSUE_TEMPLATE/*) ;;

      # Cargo.*, build.rs, .github/, .config/, scripts/ci/ and anything unmapped.
      *) all=true ;;
    esac
  done
fi

if [[ $all == true ]]; then
  echo "code=true"
  echo "filter=all()"
  echo "helm=true"
  echo "docker=true"
  exit 0
fi

filter=""
if [[ $code == true ]]; then
  # Unit tests in the library and the binary are fast; always run them with any subset.
  filter="kind(lib) | kind(bin)"
  while IFS= read -r t; do
    if [[ -n $t ]]; then filter+=" | $t"; fi
  done <<<"$terms"
fi

echo "code=$code"
echo "filter=$filter"
echo "helm=$helm"
echo "docker=$docker"
