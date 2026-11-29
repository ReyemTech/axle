# Version handshake and `axl upgrade`

Status: design calls by the owner's coordinating agent (task `axl-c38c760f`), built in
`feat/axl-c38c760f-version-handshake`. Implementation plan:
[`docs/superpowers/plans/2026-11-29-version-handshake.md`](../plans/2026-11-29-version-handshake.md).

## The ask

"A server tells the CLI it needs to update (match versions? block usage if there's breaking
changes). Possibly offer to run brew upgrade or whatever."

## Decisions

1. **The server advertises two versions.** Its own (`CARGO_PKG_VERSION`) and `MIN_CLIENT`, a
   semver constant in `src/version.rs`, bumped by hand in the change that ships a protocol
   break. It starts at `0.1.0`: every released client is compatible.
2. **Where.** Every response from the server (probes, `/v1`, `/mcp`, `/ui`, `/install.sh`)
   carries `X-Axl-Server-Version` and `X-Axl-Min-Client`, added by one outer middleware layer
   on the router. That puts them on the existing unauthenticated probes (`/healthz`,
   `/readyz`) without changing their `ok` bodies, which Kubernetes probes, the Helm chart
   tests and `tests/smoke.sh` read. `GET /v1/whoami` also returns `min_client` next to its
   existing `version`. No new route: one layer is the smallest change that covers the probe,
   `/v1` and `/mcp` at once.
3. **Clients send** `X-Axl-Client-Version` on every request: the bridge (presence, wake and
   its `/mcp` connection), the hook, usage reports, and the CLI (`login`, `install`,
   `status`, `logout`, `host rename`, `move`). Each `reqwest` client is built with
   `version::client_headers()` as default headers; the bridge's MCP transport adds it to its
   identity headers.
4. **Rejection.** `/v1` (including the unauthenticated enroll, login and admin routes) and
   `/mcp` answer **426 Upgrade Required** with
   `{"error":"client_too_old","detail":"…axl upgrade…","server_version","min_client"}` when the
   client header parses and is below `MIN_CLIENT`. The check runs before the token check, so
   an old client learns why even with a revoked token. A request without the header, or with
   an unparseable one, is let through: scripts, `curl`, the web UI and clients from before
   this change. Older clients can therefore only be blocked by a server that also breaks
   their protocol, which is the case `MIN_CLIENT` exists for anyway.
5. **No allowlist to update.** There is no CORS layer and the Helm chart sets no header
   rules; `X-Axl-*` headers pass through unchanged. `docs/http-api.md` lists them.
6. **Interactive CLI notice, from the server the command talks to.** There is no up-front
   probe in `main`: which server a command uses is only known once it has resolved its
   mode (`install --local` uses the local service; `host rename` reads only
   `~/.axl/config.toml`; `logout` / `uninstall` without `--revoke` use none). Instead the
   CLI's HTTP clients (`client::Api`, `cli/host.rs`) read the two headers on every reply
   and print the notice once per process (`version::notice_once`). The server's 426 is the
   block. `axl move` additionally checks its resolved source and target
   (`upgrade::preflight`) before any owner approval. A command that talks to no server is
   never blocked, so an old client can always log out and uninstall. `axl status` is a
   diagnostic that must always print its report, so it does not fail up front: its existing
   `version` line uses the same comparison and carries the fix `axl upgrade`.
   - client older than the server, still compatible: one line on **stderr**, naming
     `axl upgrade`, and the command runs;
   - client below `min_client`: the server's 426 fails the command, naming `axl upgrade`;
   - client newer than the server: one line on stderr suggesting the server be upgraded
     (for this machine's local service, `axl service restart`); never blocks;
   - no server, no headers, unparseable versions: silent.
   A 426 from any later call is also turned into the same "run `axl upgrade`" error.
7. **Bridge.** Never prints a notice (stdout is the MCP stream). When `/v1/register`,
   heartbeat or `/mcp` meets a 426, or a failed `/mcp` connect is followed by a `/healthz`
   probe saying the client is below `min_client`, every tool call returns an `isError`
   result: `axle unavailable: this axl (X) is older than the server at URL accepts (it needs
   Y or newer). Ask the human to run `axl upgrade`, then restart this session.` The bridge
   keeps running (fail-open, as today) and clears the state as soon as a register or heartbeat succeeds.
   It is an `isError` tool result rather than a JSON-RPC error, like every other outage the
   bridge reports, so harnesses show it to the model as text.
8. **Hooks stay fail-open.** A 426 becomes the hook's one stderr line ("axl is older than the
   server accepts; run `axl upgrade`"), exit 0, and SessionStart still prints the rules. No
   notice for the compatible case.
9. **`axl upgrade`.** Detects how this binary was installed, from the canonical path of the
   running executable:
   - **Homebrew**: the path is in a `Cellar` (`/opt/homebrew/Cellar`, `/usr/local/Cellar`,
     `/home/linuxbrew/.linuxbrew/Cellar`) or under `/opt/homebrew/`:
     `brew upgrade reyemtech/tap/axle` (the tap-qualified name, so another `axle` formula can
     never be picked).
   - **Shell installer (dist)**: the binary is in `$CARGO_HOME/bin` and dist's receipt
     `$XDG_CONFIG_HOME/axle-mcp/axle-mcp-receipt.json` (default `~/.config/…`) exists: re-run
     the release installer (`curl … axle-mcp-installer.sh | sh`).
   - **cargo install / binstall**: the binary is in `$CARGO_HOME/bin` and
     `$CARGO_HOME/.crates.toml` or `.crates2.json` lists `axle-mcp`:
     `cargo install axle-mcp --locked`.
   - **Unknown** (a source build, a copied binary): prints the install channels from
     `docs/getting-started.md` and runs nothing.
   It prints the method and the command, asks "Run it now?" (`--yes` skips the question;
   without a terminal and without `--yes` it only prints), runs it with the terminal
   attached, and afterwards reminds the user to restart harness sessions and, when this
   machine's background service is installed, to run `axl service restart` (the unit points
   at the `axl` path, which now holds the new binary). It also shows the configured server's
   version when it can reach it.
10. **Version comparison** is semver `major.minor.patch` with an optional `-pre` (lower than
    the release) and ignored `+build`; a leading `v` is accepted. Anything else does not
    parse and never blocks.
