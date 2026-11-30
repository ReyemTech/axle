# Board Shipping column — plan

Spec: `docs/superpowers/specs/2026-11-30-board-shipping-column-design.md`. Task `axl-e4ef9e57`.

1. **Setting.** Register `ui.board_delivery_layout` (`Choice(["single", "stages"])`, default
   `single`, per project, enforced) in `src/settings.rs` after `ui.board_column_cap`; add
   `Effective::board_stage_columns()`; Settings page labels for both values
   (`src/ui/settings.rs`). Unit tests: default, validation, project override.
2. **Tag.** `ShipTag` in `src/ui/views.rs`: from a project's enabled stages and the task's
   furthest stage; text, chip key, rank, needs-you. `CardView.ship`.
3. **Shipping column.** In `columns()`, read the layout; in single mode `StageBoard` yields
   one capped `delivering` column (stranded tasks included, not sent to Review), sorted
   need-you first then stage rank (stable). `Expand` accepts `delivering`.
4. **Templates and CSS.** Tag chip in `_card.html` (compact and detailed); `data-shipping` on
   the column; `.ship-tag` shown only inside it; Key panel rows for the tags.
5. **Live.** `decorate_one` (SSE card frame) and `card_fragment` (compact refetch) set the tag.
6. **Tests** (`tests/ui/board.rs`): default single column with order and tags, stages mode
   unchanged, setting validation, stranded in Shipping, cap and expand. Existing stage column
   tests (`tests/ui/stage_board.rs`) switch to `stages`.
6a. **Claimed with an open PR** (owner addition). `StageBoard::load` also reads top-level
   claimed tasks with an open PR in projects with stages: tagged `AgentWorking` for Shipping,
   or placed in the In PR column with stage columns; `columns()` drops them from Claimed.
   The live card tag covers them too. Tests in both layouts.
7. **Docs.** `docs/web-ui.md` (board, Key, settings table), `docs/configuration.md`,
   `DESIGN.md` (Shipping column), `docs/mcp-tools.md` if it lists keys.
8. fmt, clippy, targeted tests, the full suite with Postgres, PR.
