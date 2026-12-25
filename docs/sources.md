# Agent context sources

Axle stores one source per repository in each workspace. A source records its repository,
subdirectory, ref and resolved commit, update policy (`pin`, `review`, or `auto`), delivery
mode (`auto`, `serve`, or `install`), project applicability, audience, and the live and seen
commits. Subscription requests must provide a full resolved commit SHA. Adding the same repo
again updates its settings and widens a project list; `all` covers every project.

The official `ReyemTech/axle-plugins` marketplace is available as a built-in source using
review policy and automatic mode.

Repository reads use the GitHub tree and contents endpoints at that exact commit. Tree size,
file count, individual files, and total downloaded bytes are bounded. Axle recognizes standalone
Agent Skills and Claude marketplace/plugin manifests, keeps valid skill text, and reports
unreadable or executable plugin parts as dropped content. Marketplace entries that name an
external Git repository are followed at their explicit commit SHA or after resolving the
configured ref once to a commit. Recursion is bounded and repeated repository commits are
skipped. Axle never runs plugin code.

When executable plugin content requires a first decision, Axle creates a pending `source_install`
change. It appears in Needs you with approve and reject actions. The decision records the pending
change state; it does not execute the plugin.

The owner adds, lists, refreshes, removes and validates sources with
[`axl sources`](cli.md#axl-sources), over the owner-only `/v1/admin/sources` routes, or on the
[Agent context page](web-ui.md) (`/ui/settings/context`), which also pins a source and shows
its open update diffs with Approve and Reject. An add or a refresh also records the licence
GitHub reports (`license`, an SPDX id) and how many commits the source's ref is ahead of the
commit it serves (`behind_by`, measured from `behind_of`); both are best effort and never fail
the add or refresh.

Axle polls each source hourly and serves the commit the owner approved until a new one is
approved: `pin` sources never move, `review` sources ask with a diff on **Needs you**, and
`auto` sources from trusted owners apply markdown-only updates with a revert. See
[Agent context source updates](configuration.md#agent-context-source-updates).
When the new commit does not contain the approved one (a force-push, or a repository deleted
and re-created under the same name, possibly by someone else), the update is never applied
automatically: its card says the history was rewritten, and the approved commit keeps serving.

Sessions are served the skills of each source that applies to their project, at the source's
pinned commit: `whoami` lists them (see [`skill_get`](mcp-tools.md#skill_get)) and the
SessionStart text ends with the list; a harness with the
[MCP Skills extension](mcp-tools.md#the-mcp-skills-extension) lists them natively. A project can turn a source or a skill off on its Agent
context page (or with [`axl sources disable`](cli.md#axl-sources)), unless the workspace repo's `axle.toml` locks the source
(`lock = ["source:<owner>/<repo>"]`).

The install card lists what the plugin runs at that commit: every hook (its event, matcher
and command), MCP and LSP server, `bin/` file, monitor, mod, agent, dependency plugin and npm
package, each linked to the file that declares it on GitHub at that commit. For an update of a
source whose live commit has a recorded decision, the card shows the entries added and
removed since that commit first.

The mode decides which plugins go to that card. `serve` never asks to install. `auto` serves
skill-only plugins (an empty contents list) and asks to install anything that runs code, or
whose file scan was cut short. `install` asks for any plugin manifest or executable part.

On a fresh start, the Claude Code SessionStart hook reports the installed plugins from
`~/.claude/plugins/installed_plugins.json` and `known_marketplaces.json`, and the server
records the expected ones in `plugin_installs`: whether each is installed, its install scope,
version and `gitCommitSha`. A `user`-scope install has no project (it covers every project on
the machine). See [`POST /v1/plugin-installs`](http-api.md#post-v1plugin-installs).
