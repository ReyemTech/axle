# Plan: Owner question settlement

## Sequence

1. **Extend the message API and service contract**
   - Add optional task link, reply target, and `settles` to `SendMessageParams`.
   - Add typed service inputs/errors; validate task scope and that a settling reply targets this agent's own open human question.
   - Preserve behavior when the fields are omitted.

2. **Make settlement durable and atomic**
   - Add the settlement note to the human recipient/archive record in a new mirrored migration.
   - Add store operations in the trait and both backends that insert an agent reply and archive its original in one transaction.
   - Extend guarded plan replacement so it archives the previous plan plus the submitter's linked open quick-reply questions, with a plan-version note.
   - Update the pause/test store and shared row mappers.

3. **Expose the result**
   - Return task links and settlement notes in message/history representations.
   - Keep settled questions out of the human inbox and Needs you; show the reason in retained history.
   - Update MCP tool docs and Needs you docs.

4. **Verify behavior**
   - Add message service/tool tests for accepted and rejected settlements.
   - Add store-matrix tests for archive-note persistence, duplicate settlement, plan version archiving and transaction atomicity.
   - Add UI checks for hiding settled cards and preserving history notes.
   - Run formatting, targeted SQLite tests, PostgreSQL store tests, then GitHub CI.

## Risks and controls

- **Race between two settlements:** include the unarchived receipt guard in the transaction; exactly one reply archives successfully.
- **Cross-agent closure:** validate the original's sender against the resolved agent and require a human recipient.
- **Scope leakage:** validate any supplied task id against the active scope before storing it.
- **Migration order:** add a timestamped SQLite/PostgreSQL pair with no dependency on another pending migration.
- **Overlapping documentation:** other active work touches `docs/**`; keep docs edits to the two named files and coordinate before push.

## Review gate

The spec and plan need owner review before implementation because they add a public MCP contract and durable store state. The exact question-target behavior is called out as an assumption in the spec.
