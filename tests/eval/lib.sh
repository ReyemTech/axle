# shellcheck shell=bash
# MCP helpers shared by scripts/docs/demo-seed.sh and the eval runner (tests/eval/run.sh):
# tool calls as a chosen agent session, straight to a server's /mcp with curl and jq.
#
# Globals: URL and TOKEN (the server and a token), PROJECT and SESSION (which session).

# mcp <agent> <tool> <json args> -> the tool's result text (an error's text too).
# Agents: mac (Claude Code) and linux (Codex); any other name is a Claude Code agent on the
# host of that name (MCP_HARNESS names another harness). PROJECT (default $WEB, the demo's acme/web-app) and SESSION pick the
# session; WORKTREE and BRANCH, when set, are where it works.
mcp() {
  local who=$1 tool=$2 args=$3 host harness
  case $who in
    mac) host=mac harness=claude-code ;;
    linux) host=linux-box harness=codex ;;
    *) host=$who harness=${MCP_HARNESS:-claude-code} ;;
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

# turn <agent session> busy|idle: what the hooks report, so Chat shows the state.
turn() {
  curl -fsS "$URL/v1/turn" -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
    -d "{\"session_id\":\"$1\",\"state\":\"$2\"}" >/dev/null || true
}

# What the harnesses' CLIs print when they cannot sign in (tests/fixtures/fleet/
# {claude,codex}-{invalid-api-key,not-logged-in}.*; grade.test.sh checks each matches): the
# agent never ran, so run.sh counts the run as infrastructure, not a finding.
# shellcheck disable=SC2034 # read by run.sh
EVAL_AUTH_ERROR_RE='Not logged in|Invalid API key|invalid_api_key|401 Unauthorized'
