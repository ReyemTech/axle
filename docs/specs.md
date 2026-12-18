# Acceptance specs

An acceptance spec is one behaviour a task's work must show, written as Given/When/Then, with
the command that checks it. The agent proposes specs with its plan; you read them under the
plan and approve them with it. They say, before the work starts, what "done" will mean.

Specs are optional. A plan without them works as before.

## Proposing specs

Pass `specs` to [`task_propose_plan`](mcp-tools.md#task_propose_plan) with the plan:

```json
{
  "id": "01a21e49-40a5-7705-a660-7c73118af37c",
  "plan": "1. Add a token bucket on /login. 2. Return 429 past the limit.",
  "specs": [
    {
      "name": "login-rate-limit",
      "given": "a client that sent 10 logins in the last minute",
      "when": "it sends an 11th",
      "then": "the server answers 429 with a Retry-After header",
      "run": "cargo test --test http login_rate_limit"
    }
  ]
}
```

## The format

| Field | Rule |
|---|---|
| `name` | 1 to 60 characters of `a-z`, `0-9` and `-`; unique in the plan. |
| `given` | The starting state. One line, 1 to 500 characters. |
| `when` | The action. One line, 1 to 500 characters. |
| `then` | The expected outcome. One line, 1 to 500 characters. |
| `run` | The shell command that checks it: exit 0 means it holds. One line, 1 to 500 characters. |

One line means no line breaks, tabs, other control characters or invisible formatting
characters (zero-width, bidi), so what you read is what runs. A plan has at most 20 specs. Leading and trailing spaces are trimmed. A spec that breaks a
rule refuses the whole plan with `invalid specs: <why>`.

## Where they live

- Specs are stored with the plan (in its `plan_submitted` event). A new plan replaces them:
  resubmit the plan with the full list each time.
- The human sees them as an **Acceptance specs** table under the plan, on the task page and on
  the *Needs you* card, marked as agent-written. Approving the plan approves its specs.
- [`task_get`](mcp-tools.md#task_get) lists the latest plan's `specs` and the
  `approved_specs` of the plan the human approved last.
