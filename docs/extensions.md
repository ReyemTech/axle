# Extensions and registries

Axle can list extensions published in **registries**: GitHub repositories with an
`axle-registry.toml` at their root. This page covers what exists today: subscribing to a
registry with [`axl registry`](cli.md#axl-registry), the index format, and the egress guard
every remote extension call will go through. Approving and enabling extensions, and the
Registry tab in the web UI, come in later releases; until then a subscribed registry's
entries are listed and nothing from them runs.

The design is in
[`docs/superpowers/specs/2026-12-19-config-as-code-and-registry.md`](superpowers/specs/2026-12-19-config-as-code-and-registry.md).

## Subscribing

```sh
axl registry add acme/axle-extensions@v1   # a branch, tag or commit; default branch without one
axl registry list
axl registry refresh acme/axle-extensions
axl registry disable acme/axle-extensions  # the kill switch
axl registry remove acme/axle-extensions
```

- **A registry is a repository read at one commit.** `add` resolves the revision to a commit
  and stores that commit with the subscription; `refresh` resolves the same revision again.
- **Adding installs nothing.** Every entry is listed as *untrusted · from owner/repo* until
  it is approved (a later release).
- **Checksums.** Axle computes a checksum for each entry from its fields (the key order in
  the file does not matter); the index does not carry one. A published version never
  changes: a read in which an entry's name and version match any earlier read of the
  registry (the last 200) but its checksum differs is refused, even if that version was
  dropped in between, and the last good read stays. Publish a new version instead.
- **The revision** given to `add` is recorded only when the read succeeds; `refresh` reads
  that revision again.
- **Refresh never undoes the kill switch.** A `disable` or `remove` that lands while a
  refresh is reading wins; the refresh only moves the commit.
- **Reads go through the forge.** The server reads the repository with the scope's GitHub
  read credential, or anonymously for a public repository when it has none (60 requests an
  hour per server address).
- **Audit.** Every add, refresh, disable and remove appends a row to an append-only
  extension audit log, refused attempts included.

## The index: `axle-registry.toml`

```toml
version = 1

[[extension]]
name = "acme.strict-review"         # <owner>.<name>, unique in the registry
version = "1.2.0"
description = "Three rounds, P2 blocks."
kind = "settings"
set = { "review.max_rounds" = 3, "review.blocking_severity" = "P2" }

[[extension]]
name = "acme.licence-scan"
version = "0.4.0"
description = "Reports denied licences."
kind = "fact"
source = "https://api.acme.dev/axle/facts"
permissions = ["pr.read_meta", "pr.read_files", "net:api.acme.dev"]
```

An index is refused whole, with every problem listed, when:

- it is not valid TOML, is larger than 256 KiB, has more than 500 entries, or `version`
  is not `1`;
- a `name` is not `<owner>.<name>` in lower case (letters, digits, `-`, `_`), or appears
  twice;
- a `version` is missing, or a `kind` is not one of `tier-preset`, `settings`, `prices`,
  `check-rules`, `instructions`, `rule`, `fact`, `action`, `mcp-tool`, `event-sink`,
  `task-source`, `link`, `source`;
- a permission is not one of `pr.read_meta`, `pr.read_files`, `pr.read_diff`, `pr.comment`,
  `pr.label`, `task.note` or `net:<host>` (one exact host, no wildcard, no port);
- a remote kind (`fact`, `action`, `mcp-tool`, `event-sink`, `task-source`) has no `source`,
  or its `source` is not `https` on port 443, or its host is not one of its `net:`
  permissions, or it is a literal address that is not public;
- a `link` has no `https` source.

Other fields (`set`, `when`, `action`, `events`, `needs`, …) are kept with the entry as
written and count toward the checksum.

## The egress guard

Axle's server usually sits on a private network or tailnet, so an extension that could make
the server call any address would be a way into it. Every call to a remote extension will be
made with a client from one module, `src/egress.rs`, and from nowhere else:

| Check | Rule |
|---|---|
| Scheme and port | `https`, port 443; no user or password in the URL |
| Host | Must equal one of the extension's `net:<host>` permissions. No wildcards |
| Redirects | Never followed |
| Address | The name is resolved once and **every** address must be public. Refused: loopback, RFC 1918 (`10/8`, `172.16/12`, `192.168/16`), link-local (`169.254/16`, the cloud metadata address included; `fe80::/10`), CGNAT and the tailnet (`100.64.0.0/10`), unique-local `fc00::/7` (the tailnet's `fd7a:115c:a1e0::/48` included), unspecified, multicast, broadcast and reserved ranges, and the IPv4-mapped and NAT64 forms of those |
| Rebinding | The connection goes to the addresses that were checked, never to the name again |
| Proxy env | `HTTP_PROXY` and `HTTPS_PROXY` are ignored |
| Timeout | 10 seconds a call |

Reading a registry's index is not an extension call: it goes through the forge client, like
every other GitHub read.

## HTTP routes

The owner routes behind `axl registry`. They take the admin secret
(`X-Axl-Admin-Secret`) or a `github` or `move` owner grant, never an agent token.

| Route | Body | Does |
|---|---|---|
| `GET /v1/admin/registry` | | The subscribed registries (removed ones left out) with their entries |
| `POST /v1/admin/registry` | `{"repo": "owner/repo[@rev]"}` | Subscribe, or read again and turn back on |
| `POST /v1/admin/registry/refresh` | `{"repo": "owner/repo"}` | Read again at the stored revision |
| `POST /v1/admin/registry/disable` | `{"repo": "owner/repo"}` | Kill switch |
| `POST /v1/admin/registry/remove` | `{"repo": "owner/repo"}` | Unsubscribe |

A registry answers as `{id, host, repo, rev, commit, state, entries, updated_at}`, each entry
as `{name, version, description, kind, source, permissions, checksum}` plus the kind's own
fields as written (`set`, `when`, …). Errors answer
`{"error": class, "detail": text}`: `bad_spec` or `invalid_index` (422), `not_found` (404),
`checksum_changed` or `superseded` (409: the registry was added again at another revision
while a refresh read it), `forge` (502).
