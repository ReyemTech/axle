# Spec: Owner question settlement

## Objective

Questions an agent has asked the human should stop appearing as unresolved after the answer is already known. A newer task plan settles the previous plan and linked quick-reply questions; an agent can record an answer it received elsewhere and settle its own question directly.

## Interface contract

- Add optional top-level `task` to `send_message` for linking a message addressed to the human to a task.
- Add optional `reply_to` and boolean `settles` (default false) for an agent's answer to its own earlier question.
- A settling reply must be addressed to the human, name an existing open question authored by the same agent, include an answer body, and omit quick-reply options. Store the answer as a reply to the question.
- A question may be settled only once. Reject invalid recipient, author, target kind, task mismatch, or already settled state with the existing validation/conflict error conventions.
- A task link is valid only for a task visible to the sending agent in its active project scope. Plan messages already carry their task link.

## Settlement behavior

- On plan version N submission, atomically archive the previous plan and the submitting agent's open, task-linked human questions with quick-reply options. Record the note `Settled by plan version N` for each archived question.
- On `send_message settles: true`, atomically store the answer reply and archive the original with the answer as its settlement note.
- Archiving hides an item from the human inbox and Needs you, while retaining the question and its settlement note in history.
- Settlement applies only to the question author's own messages; it never archives another agent's questions.

## Testing strategy

- Service/API validation: allowed and rejected combinations of recipient, task, reply target, sender and settlement state.
- Store matrix coverage: atomic settlement, duplicate settlement rejection, and plan resubmission archiving only the submitter's linked open questions.
- UI coverage: archived questions leave inbox/Needs you and history retains the settlement note.
- Run the normal SQLite suite and PostgreSQL store matrix; GitHub CI is the final check.

## Boundaries

- Preserve existing `send_message`, human reply, and plan approval behavior when the new fields are omitted.
- Use the existing scoped store, task ownership checks, message receipt archive semantics, and both SQLite/PostgreSQL backends.
- Do not delete message history.
- Assumption for review: explicit `settles` targets ordinary human messages with quick-reply options; plan messages are settled by submitting a new plan version.
