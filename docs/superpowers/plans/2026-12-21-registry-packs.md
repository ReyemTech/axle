# Project registry pack implementation

1. Add failing registry service tests with a stub forge and both store backends.
2. Resolve bounded pack files alongside the index at its pinned commit. Include file
   bytes in each checksum and retain the reviewed content in the existing snapshot.
3. Validate pack data. Add project review and apply handling, including checks for stale
   reviews, disabled entries, locks and gated settings. Show diffs in the Registry tab.
4. Resolve approved presets for the project. Apply approved prices when ingesting records
   and include the project in each backend's repricing projection.
5. Use a stable external task identity for check-rule proposals. Keep instructions out of
   the manifest catalog. Document the four formats and owner workflow.
6. Run the registry, UI and usage tests, check formatting and lint, and remove the expected
   failures as each acceptance check passes.
