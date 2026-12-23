# Public operator API (plan)

Design: `docs/superpowers/specs/2026-12-23-public-operator-api-design.md`. Parent task
`axl-05e86aeb`; owner chose option C.

## PR 1 (`axl-31f50f57`): operator tokens, phone pairing and the device list

1. Commit `.axle/specs/axl-31f50f57.toml` with the four acceptance specs, each
   `expect = "fail"`.
2. Migrations `202612232000_rebuild_token_kinds` (rebuild marker; SQLite table rebuilds,
   Postgres CHECK swaps) and `202612232001_operator_tokens` (nullable `role` columns).
   Test: `migrations::token_kinds_rebuild_keeps_every_row`.
3. Domain: `TokenKind::Operator`, `EnrollmentPurpose::Operator`, `OperatorRole`.
4. Store: `check_token_scopes` returns `VerifiedToken`; `decide_device` takes the role;
   consuming an operator enrollment sets the token's kind and role;
   `list_operator_tokens`. Both backends, metered and pausing delegates.
   Tests: `store_tokens::revoked_operator_token_is_refused`,
   `store_tokens::an_operator_login_keeps_the_approved_role`.
5. HTTP: `fleet::admit` for the operator kind; `require_token` sets `Operator`;
   `src/http/operator/` with `require_operator` and `GET /v1/operator/me`; the enroll and
   login `purpose: "operator"`; `embed::auth` refuses operator tokens;
   `AutonomyService::changing`. Tests: `http_operator::*`, `fleet::tests`.
6. UI: Pair a phone (QR via `qrcode`, SVG only) and Paired devices on `/ui/tokens`; the
   operator wording and role choice on `/ui/connect`. Tests:
   `tokens::pair_a_phone_mints_one_device_token`, `tokens::pair_a_phone_needs_a_name`.
7. Docs: this plan, the design, the threat model, `web-ui.md`, `http-api.md`.
8. Full suite, `just lint`, `cargo check -p axl --all-targets`, `axl check`, local review.

## PR 2: the operator routes

1. Move the UI handlers' logic for each operator action into services.
2. DTOs and about 30 `/v1/operator` routes with their least roles (option C: `device` also
   writes settings and project autonomy).
3. `HUMAN_VIA` task-local: human writes record the device's `token_id`; "via <device>" on
   the timeline. Audit the `token_id` readers first.
4. Route-table OpenAPI at `/v1/openapi.json` (schemars); `docs/operator-api.md`.

## PR 3: the event stream

1. `GET /v1/operator/events` (SSE, `id` = outbox seq, `Last-Event-ID` replay through
   `relay_outbox_since`, `reset` on a too-old id, a liveness recheck every 30 s).
2. Docs and tests for replay, reset and revoke-ends-stream.
