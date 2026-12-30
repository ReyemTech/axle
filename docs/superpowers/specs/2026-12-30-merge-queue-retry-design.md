# Merge queue admission retries (axl-aefe0644)

## Intent and scope

Give GitHub time to admit a ready PR and tell the owner why it still cannot
join the queue. PR #867 (468ffc6c) already counts temporary and unexplained
refusals, backs off, and shows one **Ready to merge** card in **Needs you**
during cooldown. Extend that flow and recover eligible pre-#867 sends like
#870. A second retry loop or card would duplicate existing work.

## New decisions

Add a validated positive project setting under `delivery` for total admission
attempts per cycle. Three includes the first enqueue. One escalates on the
first refusal. Keep the durable queue-only count across unrelated readiness
checks, the existing cooldown and fresh checks after it. Apply the same
limit to automatic single-PR and stack merges.

Preserve GitHub's final enqueue reason through the client, merge effect and
action record. Bound, redact and escape untrusted text before display, keep
it out of retry and card control markers, and use a clear fallback if absent.
Explicit permission, rules or configuration refusals take precedence over
generic pending wording and surface immediately. Temporary and unexplained
refusals surface at the limit with the count and final reason. Retain the
current-head card, Merge action, and normal clearing on recovery. Do not
change head-moved handling, uncertain-send reconciliation, label timing,
owner requests, task-page merges or removal from a queue.

## Recovering legacy sends

Before #867, both QueueRequired and QueueRefused used `queue_refused`.
Only the latter produced this exact stored reason for #870's reported case.

> failed for good: GitHub did not add the pull request to its merge queue. Nothing was merged; open the PR on GitHub to see what its merge queue needs.

Also recognize `queue_pending` only with the exact old exhaustion reason.

> gave up after 3 queue attempts: GitHub is still processing the pull request's merge queue request. Nothing was merged; open the PR on GitHub to see what its merge queue needs.

Either a skipped ledger row or a done effect ends a claim. A class-wide
migration risks replaying unrelated work. Instead, on a fresh eligible live
automatic merge decision, atomically reclaim the matching skipped
`engine_sends` row and done `effects_queue` engine-send effect under the
normal lease in both stores. Require matching scope, send key, PR, head,
task, rule, action and exact historical class/reason pair. Exclude backfills,
manual and owner intents, mismatches, successes and all other outcomes.
Only one claimant may resume. Run the usual readiness, stack, permission
and expected-head checks before sending. Keep action history intact.

## Builder decisions

Choose the setting name and upper bound, safe representation of GitHub
detail, and shared eligibility predicate. Document the setting, cooldown and
recovery behavior. Validate both stores, competing claims and card rendering.
