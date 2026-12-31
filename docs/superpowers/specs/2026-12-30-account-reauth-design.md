# Named account re-authentication

`axl account reauth <claude|codex> <name> [-- <login args…>]` signs in through a unique
0700 staging directory beside the account. The live account is unchanged until the harness
returns success and its file-backed credential marker can be verified. Promotion uses
same-filesystem renames and restores previous credential files if a rename fails. Existing
history, shared config links, account settings and defaults remain in place.

Claude's macOS Keychain mode is rejected before login because its credential item is not
scoped to the staging path. Claude file-backed credentials and Codex `auth.json` are promoted
only after the staging directory proves the credential is present. Unknown storage modes fail
closed. No credential contents are read, printed or persisted by Axle.

Duplicate detection is a local advisory. Claude account UUIDs are compared in memory and only
account names are displayed. Unknown identities are not grouped. Codex currently exposes no
stable identity in its bounded noninteractive `codex login status` output, so Codex identities
remain unknown. Identity values are never logged or saved.
