#!/usr/bin/env bash
set -euo pipefail

die() {
  echo "upgrade test: $*" >&2
  exit 1
}

: "${OLD_AXL:?set OLD_AXL to the last stable release binary}"
: "${NEW_AXL:?set NEW_AXL to the current axl binary}"
: "${DATABASE_URL:?set DATABASE_URL to an empty SQLite or PostgreSQL database}"
: "${BACKEND:?set BACKEND to sqlite or postgres}"
: "${AXL_ADMIN_SECRET:?set AXL_ADMIN_SECRET}"
: "${PREVIOUS_RELEASE:?set PREVIOUS_RELEASE to the latest stable release tag}"

case "$BACKEND" in
  sqlite|postgres) ;;
  *) die "BACKEND must be sqlite or postgres" ;;
esac

BASE_URL=${BASE_URL:-http://127.0.0.1:7420}
RUN_DIR=$(mktemp -d "${TMPDIR:-/tmp}/axl-upgrade.XXXXXX")
OLD_LOG="$RUN_DIR/old-server.log"
NEW_LOG="$RUN_DIR/new-server.log"
OLD_PID=""
NEW_PID=""
TOKEN=""
PROJECT=github.com/axle/upgrade-fixture
MAIN_SESSION=019a0000-0000-7000-8000-000000000001
TARGET_SESSION=019a0000-0000-7000-8000-000000000002
MAIN_MCP_SESSION=""
TARGET_MCP_SESSION=""

stop_server() {
  local pid=${1:-}
  [[ -n "$pid" ]] || return 0
  kill "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true
}

on_exit() {
  local status=$?
  stop_server "$OLD_PID"
  stop_server "$NEW_PID"
  if [[ $status -ne 0 ]]; then
    echo "--- previous server log: $OLD_LOG ---" >&2
    [[ -f "$OLD_LOG" ]] && cat "$OLD_LOG" >&2
    echo "--- current server log: $NEW_LOG ---" >&2
    [[ -f "$NEW_LOG" ]] && cat "$NEW_LOG" >&2
  fi
  rm -rf "$RUN_DIR"
  return "$status"
}
trap on_exit EXIT

PREVIOUS_VERSION=${PREVIOUS_RELEASE#v}
OLD_VERSION=$("$OLD_AXL" --version)
[[ "$OLD_VERSION" == *"$PREVIOUS_VERSION"* ]] \
  || die "downloaded binary version does not match $PREVIOUS_RELEASE: $OLD_VERSION"

start_server() {
  local binary=$1 log=$2
  DATABASE_URL="$DATABASE_URL" AXL_ADMIN_SECRET="$AXL_ADMIN_SECRET" \
    AXL_BIND="${AXL_BIND:-127.0.0.1:7420}" "$binary" serve >"$log" 2>&1 &
  SERVER_PID=$!
  for _ in {1..60}; do
    if curl --silent --show-error --fail "$BASE_URL/readyz" >/dev/null 2>&1; then
      return 0
    fi
    if ! kill -0 "$SERVER_PID" 2>/dev/null; then
      cat "$log" >&2
      die "server exited before readiness: $binary"
    fi
    sleep 1
  done
  cat "$log" >&2
  die "server did not become ready within 60 seconds: $binary"
}

admin_get() {
  curl --silent --show-error --fail --retry 3 --retry-delay 1 \
    -H "X-Axl-Admin-Secret: $AXL_ADMIN_SECRET" "$BASE_URL$1"
}

api_post() {
  local path=$1 body=$2
  curl --silent --show-error --fail --retry 3 --retry-delay 1 \
    -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
    --data "$body" "$BASE_URL$path"
}

request_handoff() {
  local cookie_jar="$RUN_DIR/ui.cookies" html_file="$RUN_DIR/ui.html" csrf
  curl --silent --show-error --fail -c "$cookie_jar" -o /dev/null \
    -H 'Content-Type: application/x-www-form-urlencoded' \
    --data-urlencode "secret=$AXL_ADMIN_SECRET" "$BASE_URL/ui/login"
  curl --silent --show-error --fail -b "$cookie_jar" "$BASE_URL/ui/" >"$html_file"
  csrf=$(grep -o 'name="csrf" value="[^"]*"' "$html_file" | head -n 1 \
    | sed 's/.*value="\([^"]*\)"/\1/')
  [[ -n "$csrf" ]] || die "signed-in overview did not include a CSRF token"
  curl --silent --show-error --fail -b "$cookie_jar" -o /dev/null \
    -H 'Content-Type: application/x-www-form-urlencoded' \
    --data-urlencode "csrf=$csrf" --data-urlencode 'back=/ui/' \
    "$BASE_URL/ui/sessions/$MAIN_SESSION/handoff"
}

rpc_body() {
  if grep -q '^data: ' "$1"; then
    sed -n 's/^data: //p' "$1" | tail -n 1
  else
    cat "$1"
  fi
}

mcp_request() {
  local person=$1 payload=$2 headers="$RUN_DIR/mcp-$1.headers" body="$RUN_DIR/mcp-$1.body"
  local session protocol=2025-06-18
  case "$person" in
    main)
      session=$MAIN_MCP_SESSION
      ;;
    target)
      session=$TARGET_MCP_SESSION
      ;;
    *) die "unknown MCP persona: $person" ;;
  esac
  local args=(--silent --show-error --fail --retry 3 --retry-delay 1 \
    -D "$headers" -o "$body" -X POST "$BASE_URL/mcp" \
    -H "Authorization: Bearer $TOKEN" \
    -H "X-Axl-Harness: codex" \
    -H "X-Axl-Host: upgrade-$person" \
    -H "X-Axl-Project: $PROJECT" \
    -H "X-Axl-Session: $MAIN_SESSION")
  if [[ "$person" == target ]]; then
    args[${#args[@]}-1]="X-Axl-Session: $TARGET_SESSION"
  fi
  args+=(-H "MCP-Protocol-Version: $protocol")
  # A stateless server (0.2.x and later) hands out no session id.
  if [[ -n "$session" ]]; then
    args+=(-H "Mcp-Session-Id: $session")
  fi
  args+=(-H 'Content-Type: application/json' -H 'Accept: application/json, text/event-stream' --data "$payload")
  curl "${args[@]}"
  rpc_body "$body"
}

mcp_init() {
  local person=$1 headers="$RUN_DIR/init-$1.headers" body="$RUN_DIR/init-$1.body" response request_id
  request_id=$(date +%s%N)
  local payload
  payload=$(jq -cn --arg id "$request_id" \
    '{jsonrpc:"2.0",id:$id,method:"initialize",params:{protocolVersion:"2025-06-18",capabilities:{},clientInfo:{name:"axl-upgrade-test",version:"1"}}}')
  local session_id=$MAIN_SESSION host=upgrade-main
  [[ "$person" == main ]] || { session_id=$TARGET_SESSION; host=upgrade-target; }
  curl --silent --show-error --fail --retry 3 --retry-delay 1 \
    -D "$headers" -o "$body" -X POST "$BASE_URL/mcp" \
    -H "Authorization: Bearer $TOKEN" -H 'X-Axl-Harness: codex' \
    -H "X-Axl-Host: $host" -H "X-Axl-Project: $PROJECT" \
    -H "X-Axl-Session: $session_id" -H 'Content-Type: application/json' \
    -H 'Accept: application/json, text/event-stream' --data "$payload"
  response=$(rpc_body "$body")
  jq -e '.result.protocolVersion == "2025-06-18"' <<<"$response" >/dev/null \
    || die "MCP initialize failed for $person: $response"
  session_id=$(awk 'tolower($1)=="mcp-session-id:" {gsub("\r", "", $2); print $2}' "$headers" | tail -n 1)
  if [[ "$person" == main ]]; then MAIN_MCP_SESSION=$session_id; else TARGET_MCP_SESSION=$session_id; fi
  mcp_request "$person" '{"jsonrpc":"2.0","method":"notifications/initialized"}' >/dev/null
}

mcp_call() {
  local person=$1 tool=$2 arguments=$3 response text request_id
  request_id=$(date +%s%N)
  local payload
  payload=$(jq -cn --arg id "$request_id" --arg name "$tool" --argjson args "$arguments" \
    '{jsonrpc:"2.0",id:$id,method:"tools/call",params:{name:$name,arguments:$args}}')
  response=$(mcp_request "$person" "$payload")
  if jq -e '.result.isError == true or .error != null' <<<"$response" >/dev/null; then
    die "MCP $tool failed for $person: $(jq -r '.result.content[]?.text // .error.message // .' <<<"$response")"
  fi
  text=$(jq -r '.result.content[] | select(.type == "text") | .text' <<<"$response" | tail -n 1)
  jq -e . <<<"$text" >/dev/null || die "MCP $tool returned invalid JSON: $text"
  printf '%s\n' "$text"
}

start_server "$OLD_AXL" "$OLD_LOG"
OLD_PID=$SERVER_PID
TOKEN=$(DATABASE_URL="$DATABASE_URL" "$OLD_AXL" token create --label upgrade-test 2>/dev/null)
[[ -n "$TOKEN" ]] || die "could not create test token with previous release"

mcp_init main
mcp_init target

CLAIMED=$(mcp_call main task_create "$(jq -cn --arg project "$PROJECT" '{project:$project,title:"upgrade claimed task marker",body:"upgrade-marker-claimed",requires_plan:false}')")
CLAIMED_TASK=$(jq -r '.id // empty' <<<"$CLAIMED")
[[ -n "$CLAIMED_TASK" ]] || die "task_create returned no id: $CLAIMED"
mcp_call main task_claim "$(jq -cn --arg id "$CLAIMED_TASK" '{id:$id}')" >/dev/null

TARGET_TASK_JSON=$(mcp_call main task_create "$(jq -cn --arg project "$PROJECT" '{project:$project,title:"upgrade pending wake marker",body:"upgrade-marker-pending-wake",requires_plan:false}')")
TARGET_TASK=$(jq -r '.id // empty' <<<"$TARGET_TASK_JSON")
[[ -n "$TARGET_TASK" ]] || die "target task creation returned no id: $TARGET_TASK_JSON"
mcp_call target task_claim "$(jq -cn --arg id "$TARGET_TASK" '{id:$id}')" >/dev/null
api_post /v1/heartbeat "$(jq -cn --arg session_id "$TARGET_SESSION" '{session_id:$session_id,turn_state:"busy",wake_channel:"codex-app-server"}')" >/dev/null
mcp_call main task_post "$(jq -cn --arg id "$TARGET_TASK" '{id:$id,body:"upgrade-marker-pending-wake-post"}')" >/dev/null

api_post /v1/activity "$(jq -cn --arg session_id "$MAIN_SESSION" --arg task "$CLAIMED_TASK" \
  '{session_id:$session_id,event:"pre_tool_use",tool_name:"Agent",tool_use_id:"upgrade-delegation",dispatch:{description:"upgrade-marker-delegation",prompt:("Task ID: " + $task),subagent_type:"Explore",model:"upgrade-test",isolation:"worktree"}}')" >/dev/null

request_handoff
HANDOFF=$(mcp_call main session_handoff "$(jq -cn '{action:"save",body:"upgrade-marker-handoff\n\nKeep this fixture across restart."}')")
HANDOFF_ID=$(jq -r '.id // empty' <<<"$HANDOFF")
[[ -n "$HANDOFF_ID" && $(jq -r '.state' <<<"$HANDOFF") == saved ]] \
  || die "session_handoff did not save the requested handoff: $HANDOFF"

OBSERVED=$(date -u +%Y-%m-%dT%H:%M:%SZ)
RESET=$(date -u -d '+5 hours' +%Y-%m-%dT%H:%M:%SZ)
api_post /v1/limits "$(jq -cn --arg session_id "$TARGET_SESSION" --arg observed "$OBSERVED" --arg reset "$RESET" \
  '{session_id:$session_id,harness:"codex",account_ref:"default",source:"codex_app_server",plan:"upgrade-test",observed_at:$observed,windows:[{minutes:300,used_percent:41.5,resets_at:$reset},{minutes:10080,used_percent:73.25,resets_at:$reset}]}')" >/dev/null

heartbeat_target() {
  api_post /v1/heartbeat "$(jq -cn --arg session_id "$TARGET_SESSION" '{session_id:$session_id,turn_state:"busy",wake_channel:"codex-app-server"}')" >/dev/null
}

validate_export() {
  local file=$1 result
  [[ -s "$file" ]] || die "admin export is empty"
  result=$(jq -s -e '
    length >= 2 and
    .[0].type == "manifest" and
    .[-1].type == "end" and
    (.[-1].rows == (length - 2)) and
    (.[0].counts | to_entries | map(.value) | add // 0) == .[-1].rows
  ' "$file") || die "admin export is missing a valid terminal record or has truncated rows"
  [[ "$result" == true ]] || die "admin export terminal record validation failed"
}

snapshot_export() {
  local file=$1
  admin_get /v1/admin/export >"$file"
  validate_export "$file"
}

validate_fixture_export() {
  local file=$1
  jq -s -e --arg claimed "$CLAIMED_TASK" --arg target "$TARGET_TASK" --arg session "$TARGET_SESSION" '
    any(.[]; .type == "row" and .table == "tasks" and .row.id == $claimed and .row.status == "claimed") and
    any(.[]; .type == "row" and .table == "tasks" and .row.id == $target and .row.status == "claimed") and
    any(.[]; .type == "row" and .table == "delegations" and .row.description == "upgrade-marker-delegation" and .row.task_id == $claimed) and
    any(.[]; .type == "row" and .table == "pending_wakes" and .row.session_id == $session and .row.task_id == $target) and
    any(.[]; .type == "row" and .table == "session_handoffs" and .row.body == "upgrade-marker-handoff\n\nKeep this fixture across restart.")
  ' "$file" >/dev/null || die "fixture rows are missing or have unexpected status in $file"
}

validate_autonomy() {
  local response=$1
  jq -e --arg project "$PROJECT" '
    [.projects[] | select(.project.key == $project) | .accounts[] | select(.harness == "codex") | .windows[] | select(.kind == "5h" or .kind == "week") | .used_percent] | sort == [41.5,73.25]
  ' <<<"$response" >/dev/null || die "Codex account limit reading did not survive: $response"
}

snapshot_export "$RUN_DIR/before.ndjson"
validate_fixture_export "$RUN_DIR/before.ndjson"
AUTONOMY_BEFORE=$(curl --silent --show-error --fail --retry 3 --retry-delay 1 \
  -H "Authorization: Bearer $TOKEN" "$BASE_URL/v1/autonomy?project=$PROJECT")
validate_autonomy "$AUTONOMY_BEFORE"

stop_server "$OLD_PID"
OLD_PID=""

start_server "$NEW_AXL" "$NEW_LOG"
NEW_PID=$SERVER_PID
CURRENT_VERSION=$("$NEW_AXL" --version)
SERVER_VERSION=$(curl --silent --show-error --fail -I "$BASE_URL/healthz" | awk 'tolower($1)=="x-axl-server-version:" {gsub("\r", "", $2); print $2}')
[[ -n "$SERVER_VERSION" && "$CURRENT_VERSION" == *"$SERVER_VERSION"* ]] \
  || die "current binary/server version mismatch: $CURRENT_VERSION vs $SERVER_VERSION"
INFO=$(admin_get /v1/admin/info)
jq -e --arg backend "$BACKEND" '.backend == $backend and (.migrations | length) > 0' \
  <<<"$INFO" >/dev/null || die "admin info does not show the expected backend and applied migrations: $INFO"

for _ in {1..5}; do
  heartbeat_target
  sleep 2
done
snapshot_export "$RUN_DIR/after.ndjson"
validate_fixture_export "$RUN_DIR/after.ndjson"
AUTONOMY_AFTER=$(curl --silent --show-error --fail --retry 3 --retry-delay 1 \
  -H "Authorization: Bearer $TOKEN" "$BASE_URL/v1/autonomy?project=$PROJECT")
validate_autonomy "$AUTONOMY_AFTER"

normalize_export() {
  jq -sc '
    [.[] | select(.type == "row" and (.table == "projects" or .table == "tasks" or .table == "task_events" or .table == "delegations" or .table == "pending_wakes" or .table == "session_handoffs"))
      | {table, row: (.row | with_entries(select(.key | test("(_at|_until|heartbeat|last_.*)$") | not)))}]
    | sort_by(.table, .row.id // .row.session_id // .row.task_id)
  ' "$1"
}
normalize_export "$RUN_DIR/before.ndjson" >"$RUN_DIR/before.json"
# A migration may add columns (expand only): compare just the columns each table had before.
normalize_export "$RUN_DIR/after.ndjson" \
  | jq -c --slurpfile before "$RUN_DIR/before.json" '
      ($before[0] | map({key: .table, value: (.row | keys)}) | from_entries) as $cols
      | map(.table as $t | .row |= with_entries(select(.key as $k | ($cols[$t] // []) | any(. == $k))))
    ' >"$RUN_DIR/after.json"
diff -u "$RUN_DIR/before.json" "$RUN_DIR/after.json" \
  || die "durable fixture records changed during the database upgrade"

echo "Upgrade test passed for $BACKEND: $CURRENT_VERSION started on previous-release data"
