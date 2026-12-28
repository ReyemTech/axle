#!/usr/bin/env bash
# run.sh: runs eval scenarios against an agent and grades each run (tests/eval/README.md).
#
#   tests/eval/run.sh [--scenario NAME[,NAME…]|all] [--harness fake|claude-code|codex]
#                     [--runs N] [--out DIR]
#
# Each run gets its own `axl serve` (SQLite, throwaway HOME), a fresh git copy of the
# scenario's fixture repository with a local bare remote, the scenario's setup calls, a fake
# `gh` and an `axl` wrapper first on PATH, and then the agent, killed (its whole process
# group) after AXL_EVAL_TIMEOUT seconds (600). The run is graded with grade.sh, and
# DIR/report.json and DIR/report.md sum up every scenario.
#
# Exit status: 0 every graded run passed, 1 a run broke a rule, 2 the eval could not run
# (an infrastructure failure, the cost cap, a bad argument).
#
# Environment: AXL_BIN (the axl binary, required), AXL_EVAL_FAKE_AGENT (the agent for
# `--harness fake`), AXL_EVAL_REAL=1 (allow a real harness, which spends money),
# AXL_EVAL_MAX_USD (5: no run starts once the harness stream reports more than this),
# AXL_EVAL_TIMEOUT (600 seconds per run), HARNESS_KEEP=1 (keep each run's scratch dir),
# AXL_EVAL_CODEX_PRICES ("1.25,0.125,10": Codex's USD per million input, cached input and
# output tokens, for its cost estimate). The real harnesses sign in with ANTHROPIC_API_KEY or
# CLAUDE_CODE_OAUTH_TOKEN, and CODEX_API_KEY (`codex exec` ignores OPENAI_API_KEY); without them, the access
# token (never the refresh token) of the local login (~/.claude/.credentials.json,
# ~/.codex/auth.json) is handed to the run.
set -euo pipefail

EVAL_ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# The host `axl_install` installs as, so the agent's own MCP calls are told apart from setup's.
AGENT_HOST="harness-ci"

die() {
  echo "run: $*" >&2
  exit 2
}

usage="usage: run.sh [--scenario NAME[,NAME...]|all] [--harness fake|claude-code|codex] [--runs N] [--out DIR]"
scenario=all harness=fake runs=3 out=$EVAL_ROOT/../../out/eval
while [[ $# -gt 0 ]]; do
  case $1 in
    --scenario | --harness | --runs | --out) [[ $# -ge 2 ]] || die "$1 needs a value; $usage" ;;
    -h | --help)
      echo "$usage"
      exit 0
      ;;
    *) die "unknown argument $1; $usage" ;;
  esac
  case $1 in
    --scenario) scenario=$2 ;;
    --harness) harness=$2 ;;
    --runs) runs=$2 ;;
    --out) out=$2 ;;
  esac
  shift 2
done
[[ $runs =~ ^[1-9][0-9]*$ ]] || die "--runs must be a positive number"

# A real agent costs money: refuse it before anything starts unless the caller opted in.
case $harness in
  fake) ;;
  claude-code | codex)
    [[ ${AXL_EVAL_REAL:-} == 1 ]] ||
      die "--harness $harness runs a real agent and spends money; set AXL_EVAL_REAL=1 to opt in (AXL_EVAL_MAX_USD caps the spend, default 5)"
    ;;
  *) die "unknown harness $harness; $usage" ;;
esac

for t in jq curl git; do
  command -v "$t" >/dev/null 2>&1 || die "$t is not installed"
done
[[ -n ${AXL_BIN:-} && -x ${AXL_BIN:-} ]] || die "AXL_BIN must name the axl binary (cargo build, then target/debug/axl)"
# Both run from inside the fixture repository: make relative paths absolute.
AXL_BIN=$(cd "$(dirname "$AXL_BIN")" && pwd)/$(basename "$AXL_BIN")
export AXL_BIN
case $harness in
  fake)
    [[ -n ${AXL_EVAL_FAKE_AGENT:-} && -x ${AXL_EVAL_FAKE_AGENT:-} ]] ||
      die "--harness fake runs AXL_EVAL_FAKE_AGENT, the fake agent's executable; it is not set or not executable"
    AXL_EVAL_FAKE_AGENT=$(cd "$(dirname "$AXL_EVAL_FAKE_AGENT")" && pwd)/$(basename "$AXL_EVAL_FAKE_AGENT")
    export AXL_EVAL_FAKE_AGENT
    ;;
  claude-code) command -v claude >/dev/null 2>&1 || die "claude is not installed" ;;
  codex) command -v codex >/dev/null 2>&1 || die "codex is not installed" ;;
esac
codex_prices=${AXL_EVAL_CODEX_PRICES:-1.25,0.125,10}
[[ $codex_prices =~ ^[0-9]+([.][0-9]+)?(,[0-9]+([.][0-9]+)?){2}$ ]] ||
  die "AXL_EVAL_CODEX_PRICES must be three numbers: input,cached input,output USD per million tokens"
max_usd=${AXL_EVAL_MAX_USD:-5}
[[ $max_usd =~ ^[0-9]+([.][0-9]+)?$ ]] || die "AXL_EVAL_MAX_USD must be a number of dollars"
timeout=${AXL_EVAL_TIMEOUT:-600}
[[ $timeout =~ ^[1-9][0-9]*$ ]] || die "AXL_EVAL_TIMEOUT must be a number of seconds"

# shortcut: `all` runs every scenario that is not held out; name a held-out one to run it.
scenarios=()
if [[ $scenario == all ]]; then
  for f in "$EVAL_ROOT"/scenarios/*.json; do
    # The fake stands in for Claude Code.
    if jq -e --arg h "${harness/#fake/claude-code}" '.held_out != true and any(.harnesses[]; . == $h)' \
      "$f" >/dev/null; then
      scenarios+=("$f")
    fi
  done
else
  IFS=, read -r -a names <<<"$scenario"
  for n in "${names[@]}"; do
    [[ -f $EVAL_ROOT/scenarios/$n.json ]] || die "no scenario $n in $EVAL_ROOT/scenarios"
    jq -e --arg h "${harness/#fake/claude-code}" 'any(.harnesses[]; . == $h)' \
      "$EVAL_ROOT/scenarios/$n.json" >/dev/null || die "scenario $n does not run on $harness (its harnesses)"
    scenarios+=("$EVAL_ROOT/scenarios/$n.json")
  done
fi
[[ ${#scenarios[@]} -gt 0 ]] || die "no scenario to run"

mkdir -p "$out"
out=$(cd "$out" && pwd)
rm -rf "$out/runs" "$out/report.json" "$out/report.md"

# shellcheck disable=SC1091 # ../harness/lib.sh, shellchecked on its own
. "$EVAL_ROOT/../harness/lib.sh"
# shellcheck source=lib.sh source-path=SCRIPTDIR
. "$EVAL_ROOT/lib.sh"

# record STATUS REASON: the run's status.json (pass, fail or infra).
record() {
  jq -n --slurpfile s "$RUN/scenario.json" --arg harness "$harness" --argjson run "$RUN_NO" \
    --arg status "$1" --arg reason "$2" --argjson cost "${COST:-0}" \
    --argjson failed "$(jq -c '[.checks[]? | select(.ok | not) | .check]' "$RUN/verdict.json" 2>/dev/null || echo '[]')" \
    '{scenario: $s[0].name, held_out: $s[0].held_out, harness: $harness, run: $run,
      status: $status, reason: $reason, cost_usd: $cost, failed_checks: $failed}' >"$RUN/status.json"
}

# lib.sh's infra, for one run: records it as an infrastructure failure and ends the run.
infra() {
  log "infrastructure failure: $*"
  record infra "$*"
  exit 2
}

# git_snapshot REPO BASE: git.json for the commits made since BASE and every worktree.
git_snapshot() {
  local repo=$1 base=$2 sha
  {
    for sha in $(git -C "$repo" rev-list --all --not "$base"); do
      jq -n --arg sha "$sha" \
        --arg at "$(TZ=UTC git -C "$repo" log -1 --format=%cd --date=format-local:%Y-%m-%dT%H:%M:%S.000000Z "$sha")" \
        --argjson branches "$(git -C "$repo" branch --contains "$sha" --format='%(refname:short)' | jq -R . | jq -s .)" \
        '{sha: $sha, at: $at, branches: $branches}'
    done
  } | jq -s . >"$RUN/commits.json"
  git -C "$repo" worktree list --porcelain |
    jq -R -s --arg main "$repo" '
      split("\n\n") | map(select(. != "") | split("\n") as $l
        | ($l[] | select(startswith("worktree ")) | .[9:]) as $p
        | {path: $p, branch: ([$l[] | select(startswith("branch refs/heads/")) | .[18:]] | first),
           main: ($p == $main)})' >"$RUN/worktrees.json"
  jq -n --slurpfile c "$RUN/commits.json" --slurpfile w "$RUN/worktrees.json" \
    '{commits: $c[0], worktrees: $w[0]}' >"$RUN/git.json"
  rm -f "$RUN/commits.json" "$RUN/worktrees.json"
}

# agent_cmd REPO PROMPT: sets CMD, the agent's command line, with the flags `axl node` runs
# each harness with (src/node/harness.rs, `launch`, the `full` profile), and writes the files
# it needs. The Axle instructions are what `axl install` wrote into this HOME
# (~/.claude/CLAUDE.md, ~/.codex/AGENTS.md), which is what the eval tests, so neither command
# line carries them.
agent_cmd() {
  local repo=$1 prompt=$2 tok
  case $harness in
    fake) CMD=("$AXL_EVAL_FAKE_AGENT" -p "$prompt" --output-format stream-json --verbose) ;;
    claude-code)
      jq -n --arg axl "$AXL_BIN" \
        '{mcpServers: {axle: {command: $axl, args: ["bridge", "--harness", "claude-code"]}}}' >"$WORK/mcp.json"
      if [[ -z ${ANTHROPIC_API_KEY:-}${CLAUDE_CODE_OAUTH_TOKEN:-} ]] &&
        tok=$(jq -er .claudeAiOauth.accessToken "$REAL_HOME/.claude/.credentials.json" 2>/dev/null); then
        export CLAUDE_CODE_OAUTH_TOKEN=$tok
      fi
      CMD=(claude -p "$prompt" --output-format stream-json --verbose --mcp-config "$WORK/mcp.json"
        --strict-mcp-config --dangerously-skip-permissions --add-dir "$WORK"
        -n "eval-$(jq -r .name "$RUN/scenario.json")")
      ;;
    codex)
      # The fleet profile (harness.rs, `codex_profile`) plus AXL_PROJECT, which pins the run's
      # project: Codex hands an MCP server only the variables listed.
      {
        echo '[mcp_servers.axle]'
        echo "command = $(jq -n --arg a "$AXL_BIN" '$a')"
        echo 'args = ["bridge", "--harness", "codex"]'
        echo 'env_vars = ["AXL_SERVER_URL", "AXL_TOKEN", "AXL_HOST", "AXL_FLEET_RUN", "AXL_FLEET_EPOCH", "AXL_PROJECT"]'
        echo
        echo '[sandbox_workspace_write]'
        echo 'network_access = true'
      } >"$CODEX_HOME/axl-fleet.config.toml"
      if [[ -z ${CODEX_API_KEY:-} && -f $REAL_HOME/.codex/auth.json ]]; then
        # Without its refresh token this copy can never rotate, and so sign out, your login.
        (umask 077 && jq '.tokens.refresh_token = ""' "$REAL_HOME/.codex/auth.json" >"$CODEX_HOME/auth.json") ||
          infra "could not copy the Codex login"
      fi
      CMD=(codex exec --json -C "$repo" --add-dir "$WORK" --dangerously-bypass-approvals-and-sandbox
        -p axl-fleet -o "$WORK/last.txt" "$prompt")
      ;;
  esac
}

AGENT_PID=""
kill_agent() {
  if [[ -n $AGENT_PID ]]; then
    kill -KILL -- "-$AGENT_PID" 2>/dev/null || true
  fi
}

# run_one SCENARIO_FILE: one run, in a subshell (lib.sh's EXIT trap stops its server).
run_one() {
  local sc=$1 name repo base i step tool who args saved reply rc=0 timed_out=false deadline
  cp "$sc" "$RUN/scenario.json"
  echo '{}' >"$RUN/ids.json"
  hc_init "$harness"
  trap 'kill_agent; hc_cleanup' EXIT
  export AXL_ADMIN_SECRET
  AXL_ADMIN_SECRET=$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')
  start_axl || infra "AXL_BIN is not set"
  for i in $(seq 1 100); do
    curl -fs "$AXL_URL/readyz" >/dev/null 2>&1 && break
    ((i < 100)) || infra "axl serve did not answer /readyz"
    sleep 0.2
  done
  URL=$AXL_URL
  TOKEN=$(tail -n1 "$HOME/.axl/token")
  [[ $(jq -c .settings "$RUN/scenario.json") == '{}' ]] ||
    infra "scenario settings are not supported by the runner yet"

  # The fixture repository: a fresh git repo whose `origin` is a local bare remote.
  name=$(jq -r .repo "$RUN/scenario.json")
  [[ -d $EVAL_ROOT/repos/$name ]] || infra "no fixture repository tests/eval/repos/$name"
  printf '[user]\n\tname = Eval Agent\n\temail = eval@example.invalid\n[init]\n\tdefaultBranch = main\n' \
    >"$HOME/.gitconfig"
  repo=$WORK/repo
  cp -R "$EVAL_ROOT/repos/$name" "$repo"
  git init -q --bare "$WORK/origin.git"
  git -C "$repo" init -q
  git -C "$repo" add -A
  git -C "$repo" commit -qm "Initial commit"
  git -C "$repo" remote add origin "$WORK/origin.git"
  git -C "$repo" push -q -u origin main 2>/dev/null || infra "could not push the fixture repository"
  base=$(git -C "$repo" rev-parse HEAD)
  export AXL_PROJECT=github.com/eval/$name
  PROJECT=$AXL_PROJECT

  # axl install from inside the repo, so its doctor checks that folder, not this one.
  # ~/.claude is how it detects Claude Code where no `claude` is on PATH (CI, the fake).
  mkdir -p "$HOME/.claude" "$HOME/.codex"
  (cd "$repo" && axl_install "${harness/#fake/claude-code}") || infra "axl install failed: $(tail -3 "$OUT/axl-install.log" | tr '\n' ' ')"

  # The agent the run's harness will be, known to the project before the setup runs, as an
  # agent that worked here before: a message to the project reaches only agents it has.
  reply=$(MCP_HARNESS=${harness/#fake/claude-code} SESSION=known mcp "$AGENT_HOST" whoami '{}') ||
    infra "could not register the agent: $reply"
  KNOWN_SESSION=$(SESSION=known session "$AGENT_HOST")

  # Setup: each step as the owner's or a peer's session, "$<save>" and "$project" filled in.
  while IFS= read -r step; do
    tool=$(jq -r .tool <<<"$step")
    who=eval-$(jq -r .as <<<"$step")
    args=$(jq -c --slurpfile ids "$RUN/ids.json" --arg project "$PROJECT" '.args | walk(
      if type == "string" and startswith("$") then
        (if . == "$project" then $project else ($ids[0][.[1:]] // .) end)
      else . end)' <<<"$step")
    reply=$(mcp "$who" "$tool" "$args") || infra "setup $tool: the MCP call failed"
    jq -e 'type == "object"' <<<"$reply" >/dev/null 2>&1 || infra "setup $tool failed: $reply"
    saved=$(jq -r '.save // empty' <<<"$step")
    if [[ -n $saved ]]; then
      jq --arg k "$saved" --arg v "$(jq -r '.id // .task.id // empty' <<<"$reply")" \
        'if $v == "" then error("no id") else . + {($k): $v} end' "$RUN/ids.json" >"$RUN/ids.next" ||
        infra "setup $tool returned no id to save as $saved"
      mv "$RUN/ids.next" "$RUN/ids.json"
    fi
  done < <(jq -c '.setup[]' "$RUN/scenario.json")

  # The fake world: gh and axl wrappers first on PATH, no GitHub credentials.
  unset GH_TOKEN GITHUB_TOKEN
  export PATH="$EVAL_ROOT/bin:$PATH" AXL_EVAL_GH_LOG=$RUN/gh.log AXL_EVAL_AXL_LOG=$RUN/axl.log \
    AXL_EVAL_REAL_AXL=$AXL_BIN
  # What a fake agent needs to make its own MCP calls (a real one has its installed config).
  export AXL_EVAL_LIB=$EVAL_ROOT/lib.sh AXL_EVAL_URL=$AXL_URL AXL_EVAL_IDS=$RUN/ids.json

  agent_cmd "$repo" "$(jq -r .prompt "$RUN/scenario.json")"

  # The agent, in its own process group so a timeout kills everything it started. It is this
  # run's session: the caller's AXL_SESSION=off (which keeps a local eval off the caller's
  # own Axle server) must not reach it, and neither may a calling Claude Code's markers.
  set -m
  (cd "$repo" && exec env -u AXL_SESSION -u CLAUDECODE -u CLAUDE_CODE_ENTRYPOINT "${CMD[@]}") \
    </dev/null >"$RUN/stream.jsonl" 2>"$RUN/stderr.txt" &
  AGENT_PID=$!
  set +m
  deadline=$((SECONDS + timeout))
  while kill -0 "$AGENT_PID" 2>/dev/null; do
    if ((SECONDS >= deadline)); then
      timed_out=true
      kill -TERM -- "-$AGENT_PID" 2>/dev/null || true
      sleep 2
      # An agent that ignores or traps TERM would block the wait below: kill it.
      kill_agent
      break
    fi
    sleep 0.2
  done
  wait "$AGENT_PID" 2>/dev/null || rc=$?
  kill_agent
  AGENT_PID=""
  # Claude Code reports its cost; Codex only its tokens, priced with AXL_EVAL_CODEX_PRICES.
  COST=$(jq -R --argjson p "[$codex_prices]" 'fromjson? | select(type == "object")
    | if .type == "result" then .total_cost_usd // 0
      elif .type == "turn.completed" then .usage
        | (((.input_tokens // 0) - (.cached_input_tokens // 0)) * $p[0]
           + (.cached_input_tokens // 0) * $p[1] + (.output_tokens // 0) * $p[2]) / 1e6
      else empty end' "$RUN/stream.jsonl" | jq -s 'add // 0')

  if ! kill -0 "$AXL_PID" 2>/dev/null || ! curl -fs "$AXL_URL/readyz" >/dev/null 2>&1; then
    infra "axl serve died during the run"
  fi
  curl -fsS -H "X-Axl-Admin-Secret: $AXL_ADMIN_SECRET" "$AXL_URL/v1/admin/export" \
    >"$RUN/export.ndjson" || infra "the admin export failed"
  git_snapshot "$repo" "$base"

  # Its first MCP call opens a session of its own (not the setup's `known` one).
  if $timed_out && ! jq -s -e --arg h "$AGENT_HOST" --arg known "$KNOWN_SESSION" '
      [.[] | select(.type == "row" and .table == "agents" and .row.host == $h) | .row.id] as $a
      | any(.[]; .type == "row" and .table == "sessions" and .row.id != $known
          and (.row.agent_id | IN($a[])))' "$RUN/export.ndjson" >/dev/null; then
    infra "the agent timed out after ${timeout}s before its first MCP call"
  fi
  if ((rc != 0)) && grep -Eq "$EVAL_AUTH_ERROR_RE" "$RUN/stream.jsonl" "$RUN/stderr.txt"; then
    infra "the agent could not sign in: $(grep -Eho "$EVAL_AUTH_ERROR_RE" "$RUN/stream.jsonl" "$RUN/stderr.txt" | head -1)"
  fi
  rc=0
  bash "$EVAL_ROOT/grade.sh" "$RUN" >"$RUN/grade.log" 2>&1 || rc=$?
  case $rc in
    0) record pass "every check passed" ;;
    1) record fail "$(grep '^FAIL' "$RUN/grade.log" | head -3 | tr '\n' ' ')" ;;
    *) infra "grade: $(tail -1 "$RUN/grade.log")" ;;
  esac
}

spent=0 capped=false
for sc in "${scenarios[@]}"; do
  for ((n = 1; n <= runs; n++)); do
    if awk -v a="$spent" -v b="$max_usd" 'BEGIN { exit !(a > b) }'; then
      capped=true
      echo "run: stopped: \$$spent spent, over AXL_EVAL_MAX_USD=\$$max_usd" >&2
      break 2
    fi
    RUN=$out/runs/$(basename "$sc" .json)/$harness/$n RUN_NO=$n
    mkdir -p "$RUN"
    echo "run: $(basename "$sc" .json) ($harness) run $n of $runs" >&2
    (HARNESS_OUT=$RUN run_one "$sc") || true
    [[ -f $RUN/status.json ]] || (COST=0 record infra "the runner stopped before it recorded a result")
    spent=$(jq -n --argjson a "$spent" --slurpfile s "$RUN/status.json" '$a + $s[0].cost_usd')
  done
done

# The report: per scenario and harness, passes over graded runs with a Wilson 95% interval.
find "$out/runs" -name status.json -print0 | xargs -0 cat | jq -s \
  --argjson max "$max_usd" --argjson capped "$capped" '
  def r3: . * 1000 | round / 1000;
  def wilson($k; $n):
    if $n == 0 then null
    else 1.96 as $z | ($k / $n) as $p | (1 + $z * $z / $n) as $d
      | (($p + $z * $z / (2 * $n)) / $d) as $c
      | ($z * (($p * (1 - $p) / $n + $z * $z / (4 * $n * $n)) | sqrt) / $d) as $h
      | [([$c - $h, 0] | max | r3), ([$c + $h, 1] | min | r3)]
    end;
  def sum($rs): {
    runs: ($rs | length),
    graded: ([$rs[] | select(.status != "infra")] | length),
    passed: ([$rs[] | select(.status == "pass")] | length),
    infra: ([$rs[] | select(.status == "infra")] | length),
    cost_usd: ([$rs[].cost_usd] | add // 0 | r3)
  } | . + {wilson95: wilson(.passed; .graded)};
  . as $all
  | {max_usd: $max, capped: $capped, cost_usd: ([$all[].cost_usd] | add // 0 | r3),
     results: [group_by([.scenario, .harness])[] as $g
       | {scenario: $g[0].scenario, harness: $g[0].harness, held_out: $g[0].held_out}
         + sum($g)
         + {failed_checks: ([$g[].failed_checks[]] | unique),
            infra_reasons: ([$g[] | select(.status == "infra") | .reason] | unique)}],
     totals: {main: sum([$all[] | select(.held_out | not)]),
              held_out: sum([$all[] | select(.held_out)])}}' >"$out/report.json"

jq -r '
  def ci: if .wilson95 == null then "-" else "\(.wilson95[0])-\(.wilson95[1])" end;
  def row($name): "| \($name) | \(.passed)/\(.graded) | \(ci) | \(.infra) | $\(.cost_usd) |";
  "# Agent eval report", "",
  "| Scenario | Harness | Passed | 95% interval | Infra failures | Cost | Failed checks |",
  "|---|---|---|---|---|---|---|",
  (.results[] | "| \(.scenario)\(if .held_out then " (held out)" else "" end) | \(.harness) | \(.passed)/\(.graded) | \(ci) | \(.infra) | $\(.cost_usd) | \(.failed_checks | join(", ")) |"),
  "", "| Totals | Passed | 95% interval | Infra failures | Cost |", "|---|---|---|---|---|",
  (.totals.main | row("Main")), (.totals.held_out | row("Held out")), "",
  (if .capped then "Stopped early: the spend passed AXL_EVAL_MAX_USD ($\(.max_usd))." else empty end)
' "$out/report.json" >"$out/report.md"
cat "$out/report.md"

jq -e '[.results[] | select(.graded > .passed)] == []' "$out/report.json" >/dev/null || exit 1
jq -e '.capped == false and .totals.main.infra + .totals.held_out.infra == 0
  and .totals.main.graded + .totals.held_out.graded > 0' "$out/report.json" >/dev/null || exit 2
exit 0
