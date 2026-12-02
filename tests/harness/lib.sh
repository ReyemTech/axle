# shellcheck shell=bash
# Shared helpers for the harness compatibility checks (tests/harness/<harness>.sh).
#
# Each check script installs the latest release of one harness into a private npm prefix,
# runs offline checks in a throwaway HOME, compares the part of the harness's published
# interface Axle uses with tests/harness/snapshots/, and writes its result to
# $HARNESS_OUT/<harness>/:
#
#   version.txt   the harness version checked
#   snapshot.json the extracted interface (the committed snapshot's shape)
#   diff.txt      `diff -u` of the committed snapshot against it, empty when equal
#   checks.txt    one line per check: `ok|FAIL|skip <name>: <detail>`
#   status        pass | finding | error
#
# Exit status: 0 pass, 1 finding (an interface change or a failed check), 2 the checks could
# not run (an install failed, a tool is missing): infrastructure, not a finding.
#
# Plain bash 3.2 (macOS) and jq; node and npm for the installs. Never runs cargo: point
# AXL_BIN at an axl binary to include the `axl install` checks, or they are skipped.

set -euo pipefail

HARNESS_ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO_ROOT=$(cd "$HARNESS_ROOT/../.." && pwd)
SNAPSHOTS=$HARNESS_ROOT/snapshots

# hc_init NAME: sets HARNESS, OUT, WORK (scratch, removed on exit) and a throwaway HOME.
hc_init() {
  HARNESS=$1
  OUT=${HARNESS_OUT:-$REPO_ROOT/out/harness}/$HARNESS
  rm -rf "$OUT"
  mkdir -p "$OUT"
  : >"$OUT/checks.txt"
  : >"$OUT/diff.txt"
  echo error >"$OUT/status"
  WORK=$(mktemp -d "${TMPDIR:-/tmp}/axl-harness-$HARNESS.XXXXXX")
  WORK=$(cd "$WORK" && pwd -P)
  AXL_PID=""
  trap hc_cleanup EXIT
  # Nothing below may read or write the real configuration of this machine.
  REAL_HOME=$HOME
  export HOME=$WORK/home
  export XDG_CONFIG_HOME=$HOME/.config XDG_DATA_HOME=$HOME/.local/share
  export CODEX_HOME=$HOME/.codex
  mkdir -p "$HOME"
  unset AXL_TOKEN AXL_SERVER_URL AXL_HOST CLAUDE_CONFIG_DIR
  # The npm cache stays in the real HOME (a cache, nothing harness-specific), so repeated
  # local runs do not download everything again.
  export npm_config_cache=${npm_config_cache:-$REAL_HOME/.npm}
  FAILED=0
}

hc_cleanup() {
  if [[ -n ${AXL_PID:-} ]]; then
    kill "$AXL_PID" 2>/dev/null || true
    wait "$AXL_PID" 2>/dev/null || true
  fi
  if [[ -n ${WORK:-} && -z ${HARNESS_KEEP:-} ]]; then
    rm -rf "$WORK"
  elif [[ -n ${WORK:-} ]]; then
    echo "kept $WORK" >&2
  fi
}

log() { echo "[$HARNESS] $*" >&2; }

# infra MESSAGE: the checks cannot run. Records it and exits 2.
infra() {
  echo "error: $*" >>"$OUT/checks.txt"
  echo error >"$OUT/status"
  log "infrastructure error: $*"
  exit 2
}

ok() {
  echo "ok   $1: ${2:-}" >>"$OUT/checks.txt"
  log "ok   $1"
}

fail() {
  echo "FAIL $1: ${2:-}" >>"$OUT/checks.txt"
  log "FAIL $1: ${2:-}"
  FAILED=1
}

skip() {
  echo "skip $1: ${2:-}" >>"$OUT/checks.txt"
  log "skip $1: ${2:-}"
}

need() {
  local t
  for t in "$@"; do
    command -v "$t" >/dev/null 2>&1 || infra "$t is not installed"
  done
}

# npm_latest PKG...: installs the packages' latest releases into $WORK/npm (three tries)
# and puts its bin directory first on PATH.
npm_latest() {
  local try
  for try in 1 2 3; do
    if npm install --prefix "$WORK/npm" --no-audit --no-fund --loglevel=error "$@" \
      >"$WORK/npm-install.log" 2>&1; then
      export PATH="$WORK/npm/node_modules/.bin:$PATH"
      return 0
    fi
    log "npm install $* failed (try $try)"
    sleep $((try * 10))
  done
  tail -20 "$WORK/npm-install.log" >&2
  infra "npm install $* failed three times"
}

# start_axl: runs `axl serve` on SQLite in $WORK, creates a token and points this HOME's
# client at it. Sets AXL_URL. Returns 1 (after a `skip`) without AXL_BIN.
start_axl() {
  if [[ -z ${AXL_BIN:-} ]]; then
    skip "axl install" "AXL_BIN is not set"
    return 1
  fi
  [[ -x $AXL_BIN ]] || infra "AXL_BIN=$AXL_BIN is not executable"
  local port=$((20000 + RANDOM % 20000)) i
  AXL_URL=http://127.0.0.1:$port
  export DATABASE_URL="sqlite://$WORK/axl.db?mode=rwc"
  AXL_BIND=127.0.0.1:$port "$AXL_BIN" serve >"$WORK/serve.log" 2>&1 &
  AXL_PID=$!
  for i in $(seq 1 60); do
    if curl -fs "$AXL_URL/healthz" >/dev/null 2>&1; then break; fi
    if ! kill -0 "$AXL_PID" 2>/dev/null; then
      cat "$WORK/serve.log" >&2
      infra "axl serve exited"
    fi
    sleep 0.5
    if ((i == 60)); then infra "axl serve did not answer /healthz"; fi
  done
  mkdir -p "$HOME/.axl"
  (umask 077 && "$AXL_BIN" token create --label harness-compat >"$HOME/.axl/token") ||
    infra "axl token create failed"
  unset DATABASE_URL
}

# axl_install HARNESS: `axl install` for one harness against the local server.
axl_install() {
  local h=$1
  if "$AXL_BIN" install --server "$AXL_URL" --force --yes --host harness-ci --harness "$h" \
    >"$OUT/axl-install.log" 2>&1; then
    ok "axl install --harness $h"
    return 0
  fi
  fail "axl install --harness $h" "$(tail -5 "$OUT/axl-install.log" | tr '\n' ' ')"
  return 1
}

# compare NAME FILE: compares FILE with snapshots/NAME.json, ignoring `source_version` (the
# harness version the snapshot was taken from). Copies FILE to $OUT/snapshot.json.
compare() {
  local name=$1 file=$2 want=$SNAPSHOTS/$1.json
  jq -S . "$file" >"$OUT/snapshot.json"
  if [[ ! -f $want ]]; then
    fail "snapshot $name" "no committed snapshot; run tests/harness/update-snapshots.sh"
    return
  fi
  jq -r '.source_version // "unknown"' "$want" >"$OUT/snapshot-version.txt"
  if diff -u --label "snapshots/$name.json (committed)" --label "$HARNESS $(cat "$OUT/version.txt")" \
    <(jq -S 'del(.source_version)' "$want") <(jq -S 'del(.source_version)' "$file") \
    >"$OUT/diff.txt"; then
    ok "snapshot $name" "matches"
  else
    fail "snapshot $name" "differs from the committed snapshot (see diff)"
  fi
}

# finish: writes the status and exits 0 (pass) or 1 (finding). With UPDATE_SNAPSHOT=1 the
# extracted snapshot replaces the committed one instead.
finish() {
  local name=$1
  if [[ ${UPDATE_SNAPSHOT:-} == 1 ]]; then
    jq -S --arg v "$(cat "$OUT/version.txt")" '. + {source_version: $v}' "$OUT/snapshot.json" \
      >"$SNAPSHOTS/$name.json"
    log "wrote snapshots/$name.json"
  fi
  echo
  cat "$OUT/checks.txt"
  if [[ -s $OUT/diff.txt ]]; then
    echo
    cat "$OUT/diff.txt"
  fi
  if ((FAILED)); then
    echo finding >"$OUT/status"
    exit 1
  fi
  echo pass >"$OUT/status"
  exit 0
}
