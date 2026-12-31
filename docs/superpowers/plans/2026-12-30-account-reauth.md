# Account re-authentication implementation plan

1. Inspect Claude and Codex credential storage and noninteractive identity metadata. Reject unsupported storage modes before touching the live account.
2. Add `account reauth` and route repeated `account add` through isolated staging. Lock the account, run login with sanitized environment, verify file-backed credentials, and promote only credential files with rollback.
3. Compare available stable identities locally and show advisory duplicate warnings without printing or saving identities. Unknown identities remain separate.
4. Cover staging, promotion, failure, preservation, and duplicate warning behavior using fake executables.
5. Document command behavior and provider recovery paths. Run focused tests, formatting, clippy, and `axl check`.

Implementation note: on this host Codex 0.172.0's `codex login status` provides no stable identity metadata. Codex identity therefore remains unknown. Claude macOS Keychain mode is rejected before login; Linux file-backed credentials are eligible for staged promotion.
