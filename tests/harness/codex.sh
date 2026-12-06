#!/usr/bin/env bash
# Codex compatibility check: the latest @openai/codex against what Axle uses.
#
#   bash tests/harness/codex.sh                 # checks, writes out/harness/codex/
#   AXL_BIN=target/debug/axl bash tests/harness/codex.sh   # plus the `axl install` checks
#   UPDATE_SNAPSHOT=1 bash tests/harness/codex.sh          # rewrite snapshots/codex.json
#
# CODEX_BIN uses an installed codex instead of the latest release.
#
# 1. Snapshot: `codex app-server generate-json-schema --experimental` (Axle's bridge
#    initializes with `experimentalApi`), reduced by codex-schema.jq to the methods,
#    notifications and fields in SPEC below, compared with snapshots/codex.json.
# 2. CLI: the subcommands and flags Axle runs (`app-server proxy`, `app-server --listen`,
#    `app-server daemon version`).
# 3. With AXL_BIN: `axl install --harness codex` in a throwaway HOME, then `codex mcp list`
#    must list `axle` (it fails on a hook or MCP table Codex rejects), and a live
#    `codex app-server --listen stdio://` (no login needed) must report the seven hooks under
#    the right events (`hooks/list`) and must recognise every request Axle sends, with
#    Axle's parameters, answering anything but "unknown method".
# shellcheck source=lib.sh source-path=SCRIPTDIR
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
hc_init codex
need jq npm node

# Where Axle uses each part (for the report): src/bridge/adapters/codex.rs (initialize,
# thread/resume, turn/*, rate limits), src/bridge/codex_rpc.rs (framing, proxy),
# src/usage/limits.rs (rate-limit windows), src/install/codex.rs (hooks, MCP table),
# src/cli/codex.rs (`app-server --listen`).
SPEC='{
  "methods": {
    "ClientRequest": ["initialize", "thread/resume", "turn/start", "turn/steer",
                      "account/rateLimits/read"],
    "ClientNotification": ["initialized"],
    "ServerNotification": ["turn/started", "turn/completed", "account/rateLimits/updated"]
  },
  "enums": {
    "HookEventName": ["sessionStart", "postToolUse", "stop", "sessionEnd"],
    "TurnStatus": ["inProgress"]
  },
  "paths": [
    "InitializeParams.clientInfo.name",
    "InitializeParams.clientInfo.title",
    "InitializeParams.clientInfo.version",
    "InitializeParams.capabilities.experimentalApi",
    "ThreadResumeParams.threadId",
    "ThreadResumeParams.excludeTurns",
    "ThreadResumeParams.initialTurnsPage.limit",
    "ThreadResumeParams.initialTurnsPage.sortDirection",
    "ThreadResumeParams.initialTurnsPage.itemsView",
    "ThreadResumeResponse.thread.turns",
    "ThreadResumeResponse.initialTurnsPage.data",
    "Turn.id",
    "Turn.status",
    "TurnStartParams.threadId",
    "TurnStartParams.input",
    "TurnStartParams.clientUserMessageId",
    "TurnSteerParams.threadId",
    "TurnSteerParams.expectedTurnId",
    "TurnSteerParams.input",
    "TurnSteerParams.clientUserMessageId",
    "UserInput.{type=text}.text",
    "TurnStartedNotification.threadId",
    "TurnStartedNotification.turn.id",
    "TurnCompletedNotification.threadId",
    "TurnCompletedNotification.turn.id",
    "GetAccountRateLimitsResponse.accountId",
    "GetAccountRateLimitsResponse.rateLimits",
    "AccountRateLimitsUpdatedNotification.rateLimits",
    "RateLimitSnapshot.primary",
    "RateLimitSnapshot.secondary",
    "RateLimitSnapshot.planType",
    "RateLimitWindow.usedPercent",
    "RateLimitWindow.windowDurationMins",
    "RateLimitWindow.resetsAt"
  ]
}'

if [[ -n ${CODEX_BIN:-} ]]; then
  PATH="$(dirname "$CODEX_BIN"):$PATH"
  export PATH
else
  npm_latest @openai/codex@latest
fi
command -v codex >/dev/null || infra "codex is not on PATH after the install"
codex --version 2>/dev/null | awk '{print $NF}' >"$OUT/version.txt" || infra "codex --version failed"
log "codex $(cat "$OUT/version.txt")"

# 1. Schema snapshot.
schema=$WORK/schema
if codex app-server generate-json-schema --experimental --out "$schema" >"$WORK/gen.log" 2>&1; then
  ok "generate-json-schema" "$(find "$schema" -name '*.json' | wc -l | tr -d ' ') files"
  bundles=()
  for f in "$schema"/codex_app_server_protocol.schemas.json "$schema"/codex_app_server_protocol.v2.schemas.json; do
    [[ -f $f ]] && bundles+=("$f")
  done
  if ((${#bundles[@]} == 0)); then
    fail "schema bundle" "no codex_app_server_protocol*.schemas.json in the output: $(find "$schema" -maxdepth 1 | head -20 | tr '\n' ' ')"
    echo '{}' >"$WORK/codex.json"
  else
    # Later bundles win: v2 over the v1 one.
    cat "${bundles[@]}" >"$WORK/bundles.json"
    jq -n --slurpfile b "$WORK/bundles.json" --argjson spec "$SPEC" \
      -f "$HARNESS_ROOT/codex-schema.jq" >"$WORK/codex.json" ||
      infra "codex-schema.jq failed"
  fi
  compare codex "$WORK/codex.json"
else
  fail "generate-json-schema" "$(tail -3 "$WORK/gen.log" | tr '\n' ' ')"
  echo '{}' >"$OUT/snapshot.json"
fi

# 2. The CLI surface Axle runs.
help_has() { # NAME PATTERN ARGS...
  local name=$1 pat=$2
  shift 2
  if codex "$@" --help >"$WORK/help.txt" 2>&1 && grep -q -- "$pat" "$WORK/help.txt"; then
    ok "$name"
  else
    fail "$name" "\`codex $* --help\` does not show $pat"
  fi
}
help_has "app-server --listen" "--listen" app-server
help_has "app-server proxy" "Usage: codex app-server proxy" app-server proxy
help_has "app-server daemon version" "Usage: codex app-server daemon version" app-server daemon version

# 3. Install and a live app-server.
if start_axl; then
  mkdir -p "$CODEX_HOME"
  if axl_install codex; then
    if codex mcp list >"$WORK/mcp.txt" 2>&1 && grep -q '^axle ' "$WORK/mcp.txt"; then
      ok "codex mcp list" "axle listed"
    else
      fail "codex mcp list" "$(head -5 "$WORK/mcp.txt" | tr '\n' ' ')"
    fi

    thread=00000000-0000-0000-0000-000000000000
    turn_input='[{"type":"text","text":"axle harness check"}]'
    {
      echo '{"id":1,"method":"initialize","params":{"clientInfo":{"name":"axle","title":"Axle","version":"0"},"capabilities":{"experimentalApi":true}}}'
      echo '{"method":"initialized","params":{}}'
      jq -nc --arg cwd "$HOME" '{id:2,method:"hooks/list",params:{cwds:[$cwd]}}'
      jq -nc --arg t "$thread" '{id:3,method:"thread/resume",params:{threadId:$t,excludeTurns:true,initialTurnsPage:{limit:1,sortDirection:"desc",itemsView:"notLoaded"}}}'
      jq -nc --arg t "$thread" --argjson i "$turn_input" '{id:4,method:"turn/start",params:{threadId:$t,input:$i,clientUserMessageId:"m1"}}'
      jq -nc --arg t "$thread" --argjson i "$turn_input" '{id:5,method:"turn/steer",params:{threadId:$t,expectedTurnId:"t1",input:$i,clientUserMessageId:"m2"}}'
      echo '{"id":6,"method":"account/rateLimits/read","params":{}}'
      echo '{"id":7,"method":"axle/surely-not-a-method","params":{}}'
      sleep 8
    } | (cd "$HOME" && codex app-server --listen stdio:// >"$WORK/rpc.out" 2>"$WORK/rpc.err") || true

    answer() { jq -c --argjson id "$1" 'select(.id == $id)' "$WORK/rpc.out" 2>/dev/null | head -1; }
    # Axle's rule for "the app-server does not have this" (RpcError::unsupported).
    unsupported() {
      jq -e '(.error.code == -32601) or ((.error.message // "") | ascii_downcase
        | test("method not found|unknown variant|unknown method"))' >/dev/null <<<"$1"
    }

    init=$(answer 1)
    if [[ -n $init ]] && jq -e '.result' >/dev/null <<<"$init"; then
      ok "app-server initialize"
    else
      fail "app-server initialize" "${init:-no answer} $(tail -3 "$WORK/rpc.err" | tr '\n' ' ')"
    fi

    hooks=$(answer 2)
    want='["postToolUse","preToolUse","sessionEnd","sessionStart","stop","subagentStart","subagentStop"]'
    got=$(jq -c '[.result.data[]?.hooks[]? | select((.command // "") | test("axl.* hook ")) | .eventName] | unique' <<<"${hooks:-null}" 2>/dev/null || echo null)
    errs=$(jq -c '[.result.data[]? | .errors[]?, .warnings[]?]' <<<"${hooks:-null}" 2>/dev/null || echo null)
    if [[ $got == "$want" && $errs == "[]" ]]; then
      ok "hooks/list" "Codex loads Axle's hooks for $got"
    else
      fail "hooks/list" "expected Axle hooks on $want, got $got; errors/warnings $errs; answer ${hooks:-none}"
    fi

    probe=$(answer 7)
    if [[ -n $probe ]] && unsupported "$probe"; then
      for pair in "3 thread/resume" "4 turn/start" "5 turn/steer" "6 account/rateLimits/read"; do
        id=${pair%% *} method=${pair#* }
        a=$(answer "$id")
        if [[ -z $a ]]; then
          fail "app-server $method" "no answer"
        elif unsupported "$a"; then
          fail "app-server $method" "answered as unsupported: $(jq -c .error <<<"$a")"
        elif jq -e '(.error.message // "") | test("^Invalid request: (missing|unknown) field|invalid type")' >/dev/null <<<"$a"; then
          fail "app-server $method" "rejected Axle's parameters: $(jq -c .error <<<"$a")"
        else
          ok "app-server $method" "recognised ($(jq -c '.error.message // "ok"' <<<"$a" | cut -c1-80))"
        fi
      done
    else
      fail "app-server unknown-method probe" "an unknown method was not answered as unsupported (${probe:-no answer}); the method checks would prove nothing"
    fi
  fi
fi

finish codex
