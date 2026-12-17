# Plan: Review thread replies through Axle

1. Add the `review.reply_as` setting, default, validation, reader, and project UI/docs surface.
2. Add GitHub GraphQL thread lookup/reply/resolve support with App/PAT credential selection and permission classification.
3. Add a service guard for caller-owned active tasks and linked PR threads; expose it through MCP and `/v1`.
4. Add visible attribution and a trusted hidden marker; exclude marked replies from review ingestion and wake/round logic.
5. Update install guidance and user docs; add stub-backed tests for success, partial failure, guards, and fallbacks.
6. Run focused checks, formatting, clippy, and diff validation; review the diff against the assigned base.
