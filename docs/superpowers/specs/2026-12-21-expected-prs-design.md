# Expected PRs for multi-PR tasks

An owner or creator can declare a positive total before the first PR lands. Omission
keeps the current behavior. A plan-only PR counts toward this total. Distinct
repository and PR number pairs contribute only after the existing landing checks
verify their work reached the default branch. This minimum is additional to all
existing stack, policy and delivery rules.

In PR stays visible immediately. Automatic completion, Merged and later stages and
the dependencies they satisfy wait for the minimum. Editing the total, including
clearing it, is allowed before Merged and completion. Explicit completion by an
owner closes the declaration. The store checks current links and landing evidence
under the task lock so a concurrent edit cannot let an old decision through.
