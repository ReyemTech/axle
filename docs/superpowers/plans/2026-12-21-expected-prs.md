# Expected PRs implementation

1. Capture regression cases for a partial stack, the final landing, duplicate and
   non-merged observations, and stale writes alongside existing legacy coverage.
2. Persist a nullable count in both backends, task edits, events and archives.
   Expose it on task creation, update, reads and the task page.
3. Gate automatic completion and forward stage writes, including the release
   sweep, under the task lock. Exercise stage and dependency behavior on both stores.
4. Update the tool catalog and documentation, then run the affected suites.
