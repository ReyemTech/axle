#!/usr/bin/env bash
# Turns the harness check results into GitHub issues: one open issue per harness, at most.
#
#   GH_TOKEN=... GITHUB_REPOSITORY=owner/repo bash tests/harness/report.sh out/harness
#   REPORT_DRY_RUN=1 bash tests/harness/report.sh out/harness    # print, change nothing
#
# Reads <dir>/<harness>/{status,version.txt,snapshot-version.txt,checks.txt,diff.txt}, as the
# check scripts write them, and for each harness:
#
#   finding, no open issue                -> opens one (labels harness-compat, harness:<name>)
#   finding, open issue, same finding     -> nothing (the finding's hash is in the issue body)
#   finding, open issue, another finding  -> one comment, and the body takes the new hash
#   pass, open issue                      -> comments "passes again on <version>", closes it
#   error, or no result                   -> nothing: the leg failed, and the run is red
#
# The finding's hash covers the snapshot diff and the names of the failed checks, not their
# details (temp paths, ports), so the same change does not comment every night.
set -euo pipefail

dir=${1:?usage: report.sh <results dir>}
dry=${REPORT_DRY_RUN:-}
repo=${GITHUB_REPOSITORY:-}
run_url=""
if [[ -n ${GITHUB_RUN_ID:-} && -n $repo ]]; then
  run_url="${GITHUB_SERVER_URL:-https://github.com}/$repo/actions/runs/$GITHUB_RUN_ID"
fi

gh_() {
  if [[ -n $dry ]]; then
    echo "DRY RUN: gh $*" >&2
  else
    gh "$@"
  fi
}

# The Axle code that reads each harness's interface: where to look when it changes.
consumers() {
  case $1 in
    codex)
      echo "src/bridge/adapters/codex.rs (initialize, thread/resume, turn/start, turn/steer, turn notifications, rate limits)"
      echo "src/bridge/codex_rpc.rs (JSON-RPC framing, \`app-server proxy\`, unsupported-method detection)"
      echo "src/usage/limits.rs (rate-limit windows and plan)"
      echo "src/install/codex.rs (\`[mcp_servers.axle]\`, \`[[hooks.*]]\` in config.toml)"
      echo "src/cli/codex.rs (\`codex app-server --listen\`)"
      echo "src/hook/mod.rs (Codex hook payloads: \`session_id\` is the thread id)"
      ;;
    claude-code)
      echo "src/hook/mod.rs (hook payloads: source, cwd, session_id, stop_hook_active, notification_type, tool_name, tool_input, tool_response, agent_id)"
      echo "src/hook/rewake.rs (Stop payload: transcript_path, agent_id)"
      echo "src/install/claude_code.rs (plugin layout, hook events and matchers)"
      echo "src/service/delegations.rs (Agent tool input and output)"
      ;;
    *) echo "(no map for $1)" ;;
  esac
}

title_of() {
  case $1 in
    codex) echo "Codex" ;;
    claude-code) echo "Claude Code" ;;
    *) echo "$1" ;;
  esac
}

ensure_labels() {
  local h=$1
  [[ -n $dry ]] && return 0
  gh label create harness-compat --color d93f0b \
    --description "A harness release changed an interface Axle uses" 2>/dev/null || true
  gh label create "harness:$h" --color c5def5 --description "Harness: $(title_of "$h")" \
    2>/dev/null || true
}

# body HARNESS RESULT_DIR HASH: the issue body or comment for a finding.
body() {
  local h=$1 d=$2 hash=$3 diff_text
  diff_text=$(head -c 40000 "$d/diff.txt" 2>/dev/null || true)
  cat <<EOF
<!-- harness-compat-hash: $hash -->
The nightly harness compatibility check found a change in an interface Axle uses.

| | |
|---|---|
| Harness | $(title_of "$h") |
| Version checked | \`$(cat "$d/version.txt" 2>/dev/null || echo unknown)\` |
| Snapshot taken from | \`$(cat "$d/snapshot-version.txt" 2>/dev/null || echo unknown)\` |
| Run | ${run_url:-local} |

### Checks

\`\`\`
$(cat "$d/checks.txt")
\`\`\`
EOF
  if [[ -n $diff_text ]]; then
    cat <<EOF

### Snapshot diff (\`tests/harness/snapshots/\`)

\`\`\`diff
$diff_text
\`\`\`
EOF
  fi
  cat <<EOF

### Axle code that reads this interface

$(consumers "$h" | sed 's/^/- /')

### What to do

Check whether Axle still works with this version. Then update the snapshot
(\`bash tests/harness/update-snapshots.sh $h\`) in the same PR as any fix, or alone with a
note that none is needed. The next nightly run that passes closes this issue.
EOF
}

open_issue() { # HARNESS -> "number" or empty
  [[ -n $dry ]] && return 0
  gh issue list --repo "$repo" --state open --label harness-compat --label "harness:$1" \
    --json number --jq '.[0].number // empty'
}

for d in "$dir"/*/; do
  d=${d%/}
  h=$(basename "$d")
  status=$(cat "$d/status" 2>/dev/null || echo error)
  version=$(cat "$d/version.txt" 2>/dev/null || echo unknown)
  case $status in
    pass | finding) ;;
    *)
      echo "$h: the checks did not run ($status); nothing reported"
      continue
      ;;
  esac
  number=$(open_issue "$h")
  if [[ $status == pass ]]; then
    if [[ -n $number ]]; then
      echo "$h: passes again on $version; closing #$number"
      gh_ issue comment "$number" --repo "$repo" \
        --body "Passes again on $(title_of "$h") \`$version\`${run_url:+ ($run_url)}."
      gh_ issue close "$number" --repo "$repo"
    else
      echo "$h: pass"
    fi
    continue
  fi

  hash=$({
    cat "$d/diff.txt" 2>/dev/null || true
    grep '^FAIL' "$d/checks.txt" | cut -d: -f1
  } | sed '/^[-+][-+][-+] /d' | (sha256sum 2>/dev/null || shasum -a 256) | cut -c1-16)
  text=$(body "$h" "$d" "$hash")
  if [[ -z $number ]]; then
    echo "$h: new finding ($hash); opening an issue"
    ensure_labels "$h"
    gh_ issue create --repo "$repo" \
      --title "harness-compat: $(title_of "$h") $version changed an interface Axle uses" \
      --label harness-compat --label "harness:$h" --body "$text"
    continue
  fi
  current=$(gh issue view "$number" --repo "$repo" --json body --jq .body |
    sed -n 's/.*<!-- harness-compat-hash: \([0-9a-f]*\) -->.*/\1/p' | head -1)
  if [[ $current == "$hash" ]]; then
    echo "$h: same finding as #$number ($hash); nothing to add"
    continue
  fi
  echo "$h: the finding changed ($current -> $hash); commenting on #$number"
  gh_ issue comment "$number" --repo "$repo" --body "The finding changed on \`$version\`:

$text"
  gh_ issue edit "$number" --repo "$repo" --body "$text"
done
