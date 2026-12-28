# Plan: Webhook B (async webhook processing)

Design: `docs/superpowers/specs/2026-12-28-webhook-async-design.md`. Task `axl-d150e2e1`.

1. Acceptance specs `.axle/specs/axl-d150e2e1.toml`, each `expect = "fail"` (a `test:`
   commit first).
2. Migration `202612281453_webhook_delivery_queue.sql` in `migrations/sqlite/` and
   `migrations/postgres/`: the six columns and the partial index.
3. Store: `WebhookEnqueue`, `QueuedWebhook`, `WebhookSettle`, `WEBHOOK_LEASE`,
   `WEBHOOK_MAX_ATTEMPTS` in `src/store/webhooks.rs`; the three trait methods; bodies in
   each backend's `webhooks.rs`; delegates in each backend's `mod.rs`, `metered.rs` and
   `tests/common/pausing_store.rs`. The legacy claim and the log prune skip rows with a body.
4. `store_matrix!` tests in `tests/store_webhooks.rs` (dedupe while queued and after done,
   legacy takeover, order, lease expiry and the attempts fence, retry, dead) and scope
   isolation in `tests/store_isolation/webhooks.rs`.
5. `src/http/forge.rs`: the request enqueues and answers `queued`; the work body moves
   unchanged into `work`; `drain_webhook_deliveries` and `work_queued` settle and record
   health and the metric.
6. `AppState::webhook_wake`, the `webhook-deliveries` job in `src/embed/builtin.rs` (and
   `RESERVED`), `axl_webhook_process_seconds` in `src/metrics.rs`.
7. `tests/http_forge_webhook.rs`: expect `queued`, drain, assert the same end state; the
   three HTTP acceptance tests.
8. Docs: `delivery.md`, `engine.md`, `architecture.md`, `embedding.md`, the metric in
   `configuration.md` and `monitoring.md`.
