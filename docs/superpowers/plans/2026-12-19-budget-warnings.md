# Budget warnings implementation plan

1. Derive typed usage warning snapshots from account limit rows and the effective autonomy threshold. Test freshness, reset, threshold, ambiguity, and safe account labeling.
2. Expose the caller's snapshot through an authenticated session read, including fresh low windows and opaque crossing IDs.
3. Coordinate shared crossing state with bridge notices and eligible hook outputs after the bridge formatter contract is established.
4. Document user-visible wording and once-per-crossing behavior alongside the shared delivery implementation.
5. Verify formatting and focused tests; CI runs the full suite.

## Coordination

Bridge notice formatting and delivery belong to `axl-ad00049f`; nudge scheduling belongs to `axl-ea6cffdb`. This change supplies usage data only until their shared interfaces are ready.
