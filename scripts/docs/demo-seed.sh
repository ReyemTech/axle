#!/usr/bin/env bash
# Seeds a throwaway Axle server with synthetic demo data for the docs screenshots and GIF.
# Never point it at a real server: it starts its own on a temporary SQLite file.
#
#   scripts/docs/demo-seed.sh start   start `axl serve` on a spare port; prints the env file
#   scripts/docs/demo-seed.sh base    the board, Needs you, chat and pipeline state
#   scripts/docs/demo-seed.sh beat1   both agents claim the same task: the second is refused
#   scripts/docs/demo-seed.sh beat2   two tasks push changes to the same function: "Same code"
#   scripts/docs/demo-seed.sh stop    stop the server and delete its files
#
# AXL (default: axl on PATH) is the binary; DEMO_DIR (default: a fixed temp dir) holds the
# database, the tokens and the server's pid. Needs curl and jq.
set -euo pipefail

AXL=${AXL:-axl}
DEMO_DIR=${DEMO_DIR:-${TMPDIR:-/tmp}/axl-demo}
ENV="$DEMO_DIR/env"
WEB=github.com/acme/web-app
API=github.com/acme/api
BASE=9c1d0e2f3a4b5c6d7e8f9a0b1c2d3e4f5a6b7c8d

start() {
  rm -rf "$DEMO_DIR" && mkdir -p "$DEMO_DIR"
  local port
  port=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')
  export DATABASE_URL="sqlite://$DEMO_DIR/axl.db?mode=rwc"
  "$AXL" serve --bind "127.0.0.1:$port" >"$DEMO_DIR/serve.log" 2>&1 &
  echo $! >"$DEMO_DIR/pid"
  for _ in $(seq 1 100); do
    curl -fs "http://127.0.0.1:$port/readyz" >/dev/null 2>&1 && break
    sleep 0.2
  done
  curl -fs "http://127.0.0.1:$port/readyz" >/dev/null
  {
    echo "URL=http://127.0.0.1:$port"
    echo "TOKEN=$("$AXL" token create --label demo | tail -n1)"
  } >"$ENV"
  cat "$ENV" | sed 's/^TOKEN=.*/TOKEN=…/'
}

stop() {
  [ -f "$DEMO_DIR/pid" ] && kill "$(cat "$DEMO_DIR/pid")" 2>/dev/null || true
  rm -rf "$DEMO_DIR"
}

# mcp <agent> <tool> <json args> -> the tool's result text (an error's text too).
# Agents: mac (Claude Code) and linux (Codex). PROJECT (default acme/web-app) and SESSION pick
# the session; WORKTREE and BRANCH, when set, are where it works.
mcp() {
  local who=$1 tool=$2 args=$3 host harness
  case $who in
    mac) host=mac harness=claude-code ;;
    linux) host=linux-box harness=codex ;;
  esac
  local headers=(-H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json'
    -H 'Accept: application/json, text/event-stream' -H "X-Axl-Host: $host"
    -H "X-Axl-Harness: $harness" -H "X-Axl-Project: ${PROJECT:-$WEB}" -H "X-Axl-Session: $(session "$who")")
  if [ -n "${BRANCH:-}" ]; then
    headers+=(-H "X-Axl-Worktree: $WORKTREE" -H "X-Axl-Cwd: $WORKTREE" -H "X-Axl-Branch: $BRANCH")
  fi
  jq -n --arg tool "$tool" --argjson args "$args" \
    '{jsonrpc:"2.0",id:1,method:"tools/call",params:{name:$tool,arguments:$args}}' |
    curl -fsS "$URL/mcp" "${headers[@]}" --data-binary @- |
    sed -n 's/^data: //; /^{/p' | jq -r '.result.content[0].text // .error.message'
}

# A session id per agent, project and SESSION name, so each beat runs in fresh sessions.
session() {
  printf '%s' "$1 ${PROJECT:-$WEB} ${SESSION:-main}" | shasum | sed 's/^\(.\{8\}\)\(.\{4\}\).\(.\{3\}\).\(.\{3\}\)\(.\{12\}\).*/\1-\2-7\3-8\4-\5/'
}

id_of() { jq -r '.id // .task.id'; }

# turn <agent session> busy|idle: what the hooks report, so Chat shows the state.
turn() {
  curl -fsS "$URL/v1/turn" -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
    -d "{\"session_id\":\"$1\",\"state\":\"$2\"}" >/dev/null || true
}

# push <agent> <worktree> <branch> <file> <start> <end>: the push report a hook sends, with
# the changed lines (as SESSION's session).
push() {
  local head
  head=$(printf '%s' "$3$4" | shasum | cut -c1-40)
  jq -n --arg s "$(session "$1")" --arg p "$2" --arg b "$3" --arg h "$head" --arg base "$BASE" \
    --arg f "$4" --argjson a "$5" --argjson z "$6" \
    '{session_id:$s,path:$p,branch:$b,head:$h,unpushed:false,watched:false,
      hunks:{base:$base,files:[{path:$f,status:"modified",ranges:[[$a,$z]]}],truncated:false}}' |
    curl -fsS "$URL/v1/push" -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
      --data-binary @- >/dev/null
}

# ui_post <path> <form fields…>: a web UI form post as the human (loopback: no sign-in).
ui_post() {
  local path=$1 jar="$DEMO_DIR/cookies" csrf
  shift
  csrf=$(curl -fsS -c "$jar" -b "$jar" "$URL/ui/" | sed -n 's/.*name="csrf" value="\([^"]*\)".*/\1/p' | head -n1)
  [ -n "$csrf" ] || csrf=$(curl -fsS -c "$jar" -b "$jar" "$URL/ui/" | sed -n 's/.*name="csrf-token" content="\([^"]*\)".*/\1/p' | head -n1)
  local args=(-fsS -o /dev/null -c "$jar" -b "$jar" -H "X-CSRF-Token: $csrf" --data-urlencode "csrf=$csrf")
  for f in "$@"; do args+=(--data-urlencode "$f"); done
  curl "${args[@]}" "$URL$path"
}

project_id() {
  curl -fsS -c "$DEMO_DIR/cookies" -b "$DEMO_DIR/cookies" "$URL/ui/projects" |
    grep -o "href=\"/ui/projects/[^\"/]*\"[^>]*>[^<]*$1" | head -n1 | sed 's#href="/ui/projects/\([^"]*\)".*#\1#'
}

base() {
  # The agents introduce themselves (this registers the projects and sessions).
  mcp mac whoami '{}' >/dev/null
  mcp linux whoami '{}' >/dev/null
  PROJECT=$API mcp mac whoami '{}' >/dev/null
  PROJECT=$API mcp linux whoami '{}' >/dev/null

  # Delivery stages In PR and Merged on acme/api, as the human sets them on Projects.
  local pid t
  pid=$(project_id "acme/api")
  [ -n "$pid" ] && ui_post "/ui/projects/$pid/delivery" "stage=in_pr" "stage=merged" \
    "back=/ui/projects/$pid#delivery" "release_source=none" || echo "demo-seed: could not turn stages on" >&2

  # Open work in acme/web-app, where the beats run.
  mcp linux task_create '{"title":"Translate the checkout page","body":"German and French strings for /checkout.","requires_plan":false}' >/dev/null

  export PROJECT=$API
  # The PR pipeline: a task completed into Shipping with its pull request linked.
  t=$(mcp linux task_create '{"title":"Upgrade the date library","body":"Move to the next major; fix the two call sites.","requires_plan":false}' | id_of)
  mcp linux task_claim "{\"id\":\"$t\",\"paths\":[\"Cargo.toml\",\"src/dates.rs\"]}" >/dev/null
  mcp linux task_update "{\"id\":\"$t\",\"pr\":\"https://github.com/acme/api/pull/42\"}" >/dev/null
  mcp linux task_post "{\"id\":\"$t\",\"body\":\"PR #42 is open: tests green locally, two call sites updated.\"}" >/dev/null
  mcp linux task_complete "{\"id\":\"$t\",\"summary\":\"Date library upgraded in PR #42.\",\"links\":[\"https://github.com/acme/api/pull/42\"]}" >/dev/null

  # A plan waiting for the human.
  t=$(mcp mac task_create '{"title":"Paginate the orders endpoint","body":"Cursor pagination for GET /orders, 50 a page.","requires_plan":true}' | id_of)
  mcp mac task_claim "{\"id\":\"$t\"}" >/dev/null
  mcp mac task_propose_plan "{\"id\":\"$t\",\"model\":\"fable\",\"plan\":\"1. Add an opaque cursor (created_at, id) to GET /orders.\\n2. Return next_cursor; keep the old offset parameter working for a release.\\n3. Tests for an empty page, the last page and a bad cursor.\"}" >/dev/null

  # A question with quick replies, about work the Mac agent holds.
  t=$(mcp mac task_create '{"title":"Harden the session cookie","body":"Set SameSite and the __Host- prefix.","requires_plan":false}' | id_of)
  SESSION=cookie mcp mac task_claim "{\"id\":\"$t\"}" >/dev/null
  SESSION=cookie mcp mac send_message '{"to":{"human":true},"subject":"Cookie name","body":"Renaming the session cookie to `__Host-session` logs everyone out once. Keep the old name, or rename it now?","options":["Keep the old name","Rename it now","Rename it after Friday"]}' >/dev/null
  unset PROJECT

  # A cross-repo work request from acme/web-app, waiting for approval.
  mcp linux task_request "{\"project\":\"$API\",\"title\":\"Expose /v2/orders\",\"body\":\"The account page needs the v2 orders endpoint with status.\"}" >/dev/null
  turn "$(PROJECT=$API SESSION=cookie session mac)" idle
}

beat1() {
  local t
  export SESSION=beat1
  t=$(mcp mac task_create '{"title":"Add rate limiting to /login","body":"10 attempts a minute per client, then 429 with Retry-After.","requires_plan":false}' | id_of)
  sleep "${PAUSE:-0}"
  echo "mac:   $(mcp mac task_claim "{\"id\":\"$t\"}" | jq -c '{status, owner}' 2>/dev/null || true)"
  sleep "${PAUSE:-0}"
  echo "linux: $(mcp linux task_claim "{\"id\":\"$t\"}")"
}

beat2() {
  local a b
  export SESSION=beat2
  a=$(mcp linux task_create '{"title":"Refactor the session middleware","body":"Split refresh from validation.","requires_plan":false}' | id_of)
  b=$(mcp mac task_create '{"title":"Log out idle sessions after 30 minutes","body":"Expire sessions idle for 30 minutes.","requires_plan":false}' | id_of)
  sleep "${PAUSE:-0}"
  WORKTREE=/home/dev/web-app/.worktrees/a BRANCH=feat/session-refactor \
    mcp linux task_claim "{\"id\":\"$a\",\"paths\":[\"src/http/session.ts\"]}" >/dev/null
  WORKTREE=/Users/dev/web-app/.worktrees/b BRANCH=feat/idle-logout \
    mcp mac task_claim "{\"id\":\"$b\",\"paths\":[\"src/http/session.ts\"]}" | jq -r '.overlap_note // empty'
  sleep "${PAUSE:-0}"
  push linux /home/dev/web-app/.worktrees/a feat/session-refactor src/http/session.ts 40 80
  sleep "${PAUSE:-0}"
  push mac /Users/dev/web-app/.worktrees/b feat/idle-logout src/http/session.ts 60 72
  echo "second task's thread:"
  mcp mac task_get "{\"id\":\"$b\"}" | jq -r '[.. | strings | select(test("Same code as task"))] | first // empty'
}

cmd=${1:?usage: demo-seed.sh start|base|beat1|beat2|stop}
if [ "$cmd" != start ] && [ "$cmd" != stop ]; then
  # shellcheck disable=SC1090
  . "$ENV"
fi
"$cmd"
