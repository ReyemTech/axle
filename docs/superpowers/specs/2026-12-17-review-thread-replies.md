# Review thread replies through Axle

## Goal
Let agents reply to and resolve a review thread on a PR linked to their active task through Axle. Attribution follows a new per-project `review.reply_as` setting, independent from review-request identity.

## Behavior
- `review.reply_as` defaults to `app`; supported values are `app`, `pat`, and `agent`.
- The MCP and `/v1` operation accepts the task, review thread node id, reply text, and resolve choice. It requires caller ownership of the active task and verifies the thread's PR matches a PR linked to that task.
- App/PAT modes post a reply and then resolve in separate GraphQL mutations. Responses report partial success accurately. Agent mode and missing App write permission return an explicit fallback instruction without claiming a mutation.
- Server replies include visible agent/task attribution and a trusted marker. Ingest and round logic ignore marked replies for findings, rounds, and wakes.
- `review.request_as` remains unchanged.

## Validation
Stub-backed tests cover credential choice, reply and resolve, partial resolve failure, unlinked PR rejection, agent fallback, and App permission fallback. Docs and install guidance describe the new tool.
