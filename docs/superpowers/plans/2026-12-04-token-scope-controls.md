# Token Scope Controls Implementation Plan

> **For agentic workers:** implement this plan in the task worktree and follow the approved Axle plan.

**Goal:** Let owners review and change the scope grants on a token from the Tokens page.

**Architecture:** Use the existing server-rendered Askama page, CSRF-protected POST actions, and `AuthService` scope methods. The handler validates IDs, then delegates grant rules to the service/store; the page reloads from persisted state after each action.

**Tech Stack:** Rust, Axum, Askama, SQLx-backed `Store` and `AuthService`.

**Spec:** Axle task `01a24288-fa99-72f0-9ae9-f792b55c620f`, approved approach “Server-rendered forms (recommended)”.

## Global Constraints

- Web UI POST requests require the existing CSRF token.
- Keep the UI server-rendered and follow the existing token rename/revoke form patterns.
- Never reveal token plaintext; it is only available at creation time.
- The final scope grant cannot be revoked; tell the owner to revoke the token instead.
- Do not change storage schema or CLI behavior.

## Review Focus

- Invalid token IDs and scope IDs must return a normal UI error response.
- Duplicate grants or revoking a grant that is absent must not corrupt token state.
- Revoking the last grant must preserve the store invariant and show an actionable error.
- Revoked tokens must not offer scope mutation controls.
- A token with one grant must retain its existing simple Tokens page presentation.

---

### Task 1: Add scope controls to the existing token rows

**Files:**
- Modify: `src/ui/admin.rs`
- Modify: `src/ui/actions.rs`
- Modify: `src/ui/mod.rs`
- Modify: `templates/tokens.html`
- Modify: `docs/web-ui.md`

**Interfaces:**
- Consume `AuthService::scopes(TokenId) -> Result<Vec<ScopeInfo>, AuthError>`.
- Consume `AuthService::grant(TokenId, ScopeId) -> Result<bool, AuthError>`.
- Consume `AuthService::ungrant(TokenId, ScopeId) -> Result<bool, AuthError>`.
- Use `ScopeInfo.id` and `.name` to render grants. Parse submitted scope IDs into `ScopeId` before invoking service methods.

- [ ] Add grant names to the token row view model and load them with `state.auth.scopes`.
- [ ] Add CSRF-protected POST routes/forms for granting a scope by its ID and revoking a listed scope; return the user to the relevant token row.
- [ ] Render current grant names and mutation controls for active tokens with more than one grant; hide controls on revoked and single-grant tokens.
- [ ] Document scope controls and note that scope IDs can be found with `axl scope list`.
- [ ] Run `cargo fmt --check` and inspect the resulting route and template conditions.

**Dependencies:** None.
