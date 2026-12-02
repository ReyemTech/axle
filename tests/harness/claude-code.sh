#!/usr/bin/env bash
# Claude Code compatibility check: the latest @anthropic-ai/claude-code and Agent SDK types
# against what Axle uses.
#
#   bash tests/harness/claude-code.sh
#   AXL_BIN=target/debug/axl bash tests/harness/claude-code.sh   # plus the install checks
#   UPDATE_SNAPSHOT=1 bash tests/harness/claude-code.sh          # rewrite the snapshot
#
# CLAUDE_BIN uses an installed claude instead of the latest release (the SDK types are
# always the latest).
#
# 1. Snapshot: the Agent SDK's sdk.d.ts and sdk-tools.d.ts (the published hook input types
#    and the Agent tool's input and output), reduced by claude-types.cjs to the hook events
#    and payload fields in SPEC below, compared with snapshots/claude-hooks.json.
# 2. With AXL_BIN: `axl install --harness claude-code` in a throwaway HOME, then
#    `claude plugin validate` on the Axle plugin (no errors; it provides the hooks, the
#    `axle` MCP server and the skill) and `claude mcp list` (the plugin's `axle` server
#    connects to a local `axl serve`). Neither needs a login.
#
# Not covered (no published schema): the statusline's stdin JSON (src/statusline.rs) and
# `~/.claude.json`'s `oauthAccount`; tests/fixtures/claude/ pins those.
# shellcheck source=lib.sh source-path=SCRIPTDIR
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
hc_init claude-code
need jq npm node timeout
# Run as a fresh, top-level Claude Code: not as a child of a session this script runs in.
for v in $(compgen -e | grep -E '^(CLAUDE|ANTHROPIC_)' || true); do unset "$v"; done

# Where Axle uses each part (for the report): src/hook/mod.rs (session-start source and
# cwd, stop_hook_active, notification_type, activity: tool_name, tool_use_id, agent_id,
# agent_type, the Agent tool's tool_input and tool_response), src/hook/rewake.rs
# (transcript_path, agent_id), src/install/claude_code.rs (the events it registers).
SPEC='{
  "consts": {
    "HOOK_EVENTS": ["SessionStart", "UserPromptSubmit", "PreToolUse", "PostToolUse", "Stop",
                    "Notification", "SessionEnd", "PreCompact", "SubagentStart", "SubagentStop"]
  },
  "types": {
    "BaseHookInput": ["session_id", "transcript_path", "cwd", "agent_id", "agent_type"],
    "SessionStartHookInput": ["hook_event_name", "source"],
    "UserPromptSubmitHookInput": ["hook_event_name"],
    "PreToolUseHookInput": ["hook_event_name", "tool_name", "tool_input", "tool_use_id"],
    "PostToolUseHookInput": ["hook_event_name", "tool_name", "tool_input", "tool_response", "tool_use_id"],
    "StopHookInput": ["hook_event_name", "stop_hook_active"],
    "NotificationHookInput": ["hook_event_name", "notification_type"],
    "SessionEndHookInput": ["hook_event_name"],
    "PreCompactHookInput": ["hook_event_name"],
    "SubagentStartHookInput": ["hook_event_name", "agent_id", "agent_type"],
    "SubagentStopHookInput": ["hook_event_name", "stop_hook_active", "agent_id", "agent_type"],
    "AgentInput": ["description", "prompt", "subagent_type", "model?", "isolation?"],
    "AgentOutput": ["status", "agentId", "outputFile", "worktreePath"]
  }
}'

# TypeScript 6 is the last release with the JavaScript compiler API claude-types.cjs uses
# (TypeScript 7 is the native port).
pkgs=(@anthropic-ai/claude-agent-sdk@latest typescript@6)
[[ -n ${CLAUDE_BIN:-} ]] || pkgs+=(@anthropic-ai/claude-code@latest)
npm_latest "${pkgs[@]}"
if [[ -n ${CLAUDE_BIN:-} ]]; then
  PATH="$(dirname "$CLAUDE_BIN"):$PATH"
  export PATH
fi
command -v claude >/dev/null || infra "claude is not on PATH after the install"
claude_v=$(claude --version 2>/dev/null | awk '{print $1}') || infra "claude --version failed"
sdk=$WORK/npm/node_modules/@anthropic-ai/claude-agent-sdk
sdk_v=$(jq -r .version "$sdk/package.json")
echo "$claude_v (agent-sdk $sdk_v)" >"$OUT/version.txt"
log "claude $claude_v, agent-sdk $sdk_v"

# 1. Hook types snapshot.
dts=()
for f in sdk.d.ts sdk-tools.d.ts; do
  if [[ -f $sdk/$f ]]; then dts+=("$sdk/$f"); fi
done
if ((${#dts[@]} == 0)); then
  fail "agent-sdk types" "no sdk.d.ts in @anthropic-ai/claude-agent-sdk $sdk_v: $(find "$sdk" -maxdepth 1 | tr '\n' ' ')"
  echo '{}' >"$OUT/snapshot.json"
else
  echo "$SPEC" >"$WORK/spec.json"
  node "$HARNESS_ROOT/claude-types.cjs" "$WORK/npm/node_modules/typescript" "$WORK/spec.json" \
    "${dts[@]}" >"$WORK/claude-hooks.json" || infra "claude-types.cjs failed"
  ok "agent-sdk types" "${dts[*]##*/}"
  compare claude-hooks "$WORK/claude-hooks.json"
fi

# 2. Install, validate the plugin, list MCP servers.
if start_axl; then
  mkdir -p "$HOME/.claude"
  if axl_install claude-code; then
    plugin=$HOME/.axl/integrations/claude-code
    if ! claude plugin validate --help >/dev/null 2>&1; then
      skip "claude plugin validate" "this claude has no \`plugin validate\`"
    else
      claude plugin validate --json "$plugin" >"$WORK/validate.json" 2>"$WORK/validate.err" || true
      if ! jq -e . "$WORK/validate.json" >/dev/null 2>&1; then
        fail "claude plugin validate" "no JSON report: $(head -c 300 "$WORK/validate.json" "$WORK/validate.err" | tr '\n' ' ')"
      else
        # What the plugin must provide: every hook handler Axle writes, the MCP server, the
        # skill. Read from the installed hooks.json, so a new Axle hook needs no edit here.
        want_hooks=$(jq -c '[.hooks | to_entries[] | .key as $e | .value[] | .hooks[] | "\($e) \(.command | sub("^.* hook "; "hook "))"] | sort' "$plugin/hooks/hooks.json")
        got_hooks=$(jq -c '[.provides.hooks[]? | "\(.event) \(.command | sub("^.* hook "; "hook "))"] | sort' "$WORK/validate.json")
        errors=$(jq -c '[.manifest.errors[]?, (.contents[]?.errors[]?)] | map(.message // .)' "$WORK/validate.json")
        problems=()
        [[ $(jq -r '.success' "$WORK/validate.json") == true ]] || problems+=("success is not true")
        [[ $errors == "[]" ]] || problems+=("errors: $errors")
        [[ $want_hooks == "$got_hooks" ]] || problems+=("hooks: wrote $want_hooks, Claude Code reads $got_hooks")
        jq -e '[.provides.mcpServers[]?.name] | index("axle")' "$WORK/validate.json" >/dev/null ||
          problems+=("no axle MCP server in $(jq -c '[.provides.mcpServers[]?.name]' "$WORK/validate.json")")
        jq -e '[.provides.skills[]?] | index("axle:axle")' "$WORK/validate.json" >/dev/null ||
          problems+=("no axle:axle skill in $(jq -c '.provides.skills' "$WORK/validate.json")")
        if ((${#problems[@]} == 0)); then
          ok "claude plugin validate" "$(jq -r '.provides.hooks | length' "$WORK/validate.json") hooks, axle server, axle:axle skill; warnings: $(jq -c '[.manifest.warnings[]?.path]' "$WORK/validate.json")"
        else
          fail "claude plugin validate" "$(printf '%s; ' "${problems[@]}")"
        fi
      fi
    fi

    if (cd "$HOME" && timeout 120 claude mcp list) >"$WORK/mcp.txt" 2>&1 &&
      grep -Eq '(^|:)axle:.*Connected' "$WORK/mcp.txt"; then
      ok "claude mcp list" "$(grep -E '(^|:)axle:' "$WORK/mcp.txt" | head -1)"
    else
      fail "claude mcp list" "axle not listed as connected: $(tr '\n' ' ' <"$WORK/mcp.txt" | cut -c1-400)"
    fi
  fi
fi

finish claude-hooks
