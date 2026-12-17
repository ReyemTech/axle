#!/usr/bin/env bash
# Resolve a merge group's single PR and its successful CI manifest. Uncertainty prints full.
set -euo pipefail
full() { echo 'mode=full'; }
[[ ${EVENT:-} == merge_group ]] || { full; exit 0; }
for v in REPO HEAD_SHA GH_TOKEN; do [[ -n ${!v:-} ]] || { full; exit 0; }; done
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
gh api "repos/$REPO/commits/$HEAD_SHA/pulls" >"$tmp/pulls.json" 2>/dev/null || { full; exit 0; }
mapfile -t prs < <(jq -r '.[].number' "$tmp/pulls.json" | sort -u)
[[ ${#prs[@]} == 1 ]] || { full; exit 0; }
pr=${prs[0]}
pr_json=$(gh api "repos/$REPO/pulls/$pr" 2>/dev/null) || { full; exit 0; }
pr_head=$(jq -r '.head.sha // empty' <<<"$pr_json")
[[ -n $pr_head ]] || { full; exit 0; }
git fetch --quiet --no-tags origin "$pr_head" 2>/dev/null || { full; exit 0; }
pr_tree=$(git rev-parse "$pr_head^{tree}" 2>/dev/null) || { full; exit 0; }
group_tree=$(git rev-parse "$HEAD_SHA^{tree}" 2>/dev/null) || { full; exit 0; }
[[ $pr_tree == "$group_tree" ]] || { full; exit 0; }
runs=$(gh api "repos/$REPO/actions/workflows/ci.yml/runs?event=pull_request&head_sha=$pr_head&per_page=100" 2>/dev/null) || { full; exit 0; }
run_id=$(scripts/ci/select-ci-run.sh "$pr_head" "$pr" <<<"$runs")
[[ -n $run_id ]] || { full; exit 0; }
jobs=$(gh api "repos/$REPO/actions/runs/$run_id/jobs?per_page=100" 2>/dev/null) || { full; exit 0; }
jq -e '[.jobs[] | select(.name == "ci-ok" and .conclusion == "success")] | length == 1' <<<"$jobs" >/dev/null || { full; exit 0; }
arts=$(gh api "repos/$REPO/actions/runs/$run_id/artifacts" 2>/dev/null) || { full; exit 0; }
artifact=$(jq -r '[.artifacts[] | select(.name == "passed-test-manifest" and .expired == false)][0].id // empty' <<<"$arts")
[[ -n $artifact ]] || { full; exit 0; }
gh api "repos/$REPO/actions/artifacts/$artifact/zip" >"$tmp/manifest.zip" 2>/dev/null || { full; exit 0; }
unzip -q "$tmp/manifest.zip" -d "$tmp/manifest" 2>/dev/null || { full; exit 0; }
manifest="$tmp/manifest/manifest.json"
[[ -f $manifest ]] || { full; exit 0; }
EXPECTED_TREE="$pr_tree" scripts/ci/select-test-delta.sh 1 true success "$manifest"
