# Agent context sources

Axle stores one source per repository in each workspace. A source records its repository,
subdirectory, ref and resolved commit, update policy (`pin`, `review`, or `auto`), delivery
mode (`auto`, `serve`, or `install`), project applicability, audience, and the live and seen
commits. Subscription requests must provide a full resolved commit SHA. Adding the same repo
again updates its ref, path and mode and widens a project list (`all` covers every project),
or with `--replace` sets it to exactly the new list ([narrowing a source](#narrowing-a-source));
it keeps its policy and commit, and the ref's head goes through the poll below, so it lands
only with a card or as an `auto` update may. Once it follows another ref or path, the open update cards
written for the old one are superseded, and approving one that is still on screen is refused
("this update was for ref main; the source now follows dev").

## The official marketplace

Every workspace subscribes to the official marketplace, `ReyemTech/axle-plugins`, as a source
for all projects, at its default branch's head, with the `review` policy and `auto` mode.
Nothing from it is enabled by default: it serves no skill and installs nothing until you
approve its pinned commit. Its install card on **Needs you** names the official marketplace
and the commit, and lists its contents whatever they are; **Approve install** is the one
click that makes that commit live, and plugins install from this marketplace at that commit.
If the subscription moves to another commit before you decide (it is removed and made again),
the card for the new commit replaces the old one, which closes as superseded. Later commits
follow the `review` policy; an update card for it is refused until its install card is approved.
Removing any source closes its open update and install cards as superseded.

Two [settings](configuration.md#agent-context-source-updates), both lockable from
`axle.toml`, control it: `registry.official` (`on` or `off`) and `registry.official_repo`
(another `owner/repo` to treat as official). The server reconciles them at start and hourly.
The subscription it makes is marked as the official one (its `origin`); a marked
subscription whose repository is no longer the official one and was never approved is
removed, so it never turns into an ordinary served source. An approved one stays as an
ordinary source. A repository you subscribed yourself is never marked, even when the setting
names it. The Agent context page and the Registry tab label
the official repository **official** and every other one **untrusted**.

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
`axl sources refresh` on an `auto` source runs the same poll now, under the same rules: the
update is applied with a revert card, or an update card opens for review. Its answer's
`check.update` says which: `applied`, `review`, `at_head` (the source serves its ref's head),
`unchanged_path` (the ref moved, but nothing under the source's path changed), `decided` (the
owner already rejected or reverted that head), or `gone` (the repository moved or is gone: the
source is pinned, with a card to follow it again; the refresh still succeeds). The save is
guarded: a pin, revert or poll that lands while the refresh reads wins, and the refresh answers
409.

Sessions are served the skills of each source that applies to their project, at the source's
pinned commit: `whoami` lists them (see [`skill_get`](mcp-tools.md#skill_get)) and the
SessionStart text ends with the list; a harness with the
[MCP Skills extension](mcp-tools.md#the-mcp-skills-extension) lists them natively, and
then its SessionStart text leaves them out. A project can turn a source or a skill off on its Agent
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
version, `gitCommitSha` and whether its marketplace auto-updates (`autoUpdate`). A `user`-scope install has no project (it covers every project on
the machine). The Codex SessionStart hook reports `codex plugin list --json` (Codex
installs are machine-wide), and the OpenCode bridge reports the npm packages in OpenCode's
global `plugin` list, once a session. See [`POST /v1/plugin-installs`](http-api.md#post-v1plugin-installs).

## Installing expected plugins

When the owner approved a source's install card at the commit Axle serves, and the machine's
last report says one of its plugins is missing, Claude Code sessions are asked to install it.
The SessionStart text (a `## Plugins to install or update` section) and `whoami`'s `plugin_asks` carry,
per plugin: its name, repo, approved commit, what the source runs (counted by kind, in Axle's
words), the question and the exact command. At most three a session.

| Source applies to | Question | Command |
|---|---|---|
| `all` | **Install for all your projects on this machine** / Not now / Never (it loads in every repository on the machine) | `claude plugin install <plugin> --marketplace '<owner/repo>#<commit>' --scope user --json` |
| A project list | **Install for this project** / Not now / Never | the same with `--scope local`, run from the project's folder |

The command is built from the validated `owner/repo` and plugin name (ASCII letters, digits,
`-`, `_`, `.`) and the approved commit: `owner/repo#<commit>` is Claude Code's GitHub
marketplace source pinned to a ref, so the install reads the commit the owner reviewed, not
the default branch. A name with anything else, or a commit that is not a full SHA, is never
asked about. The source is quoted because `#` is a glob operator under zsh's `extendedglob`.
The marketplace pin cannot hold a plugin that lives in another repository, or a marketplace
already added from the same repository unpinned; the commit check below catches both. Plugin names come from the
manifests recorded on the install card, so a card approved before this release asks nothing
until the source's next approved commit. After the install the agent tells the user to run
`/reload-plugins` and records the answer with [`plugin_answer`](mcp-tools.md#plugin_answer)
and the question's `id` (`<plugin>@<owner/repo>`):
`installed`, `later` (asked again after 7 days or at a newly approved commit) or `never`. An
answer to an `all` question is stored per host and harness; a project question's per host,
harness and project. So a Never to an `all` question does not cover the source once it is
narrowed to a project list: each listed project asks once, and a project's own Never quiets
it there.

**Codex and OpenCode** install plugins for the whole machine, so their question's first
option is **Install on this machine (all projects)**, for a source set for all projects or
for a project list alike (a project question's answer is still stored for the project):

| Harness | Command |
|---|---|
| Codex | `codex plugin marketplace add <owner/repo> --ref <commit> && codex plugin add <plugin>@<marketplace>` |
| OpenCode | `opencode plugin add <package>@<version>` |

The Codex marketplace is pinned to the approved commit with `--ref`, and installed by the
marketplace's `name` (from `.agents/plugins/marketplace.json`, else the first
`marketplace.json`, as the install card recorded it). OpenCode is asked only about a plugin
whose marketplace entry fetches it from npm (`"source": {"source": "npm", "package": …,
"version": …}`), with an exact version; an entry without one is not asked about. Install
cards approved before this release recorded neither the marketplace name nor the packages,
so Codex and OpenCode are asked nothing until the source's next approved commit. Only
Claude Code installs are compared for updates and checked for their commit.

Axle refuses to ask about the plugins of a source whose contents list a marketplace entry
fetched by a command (`"source": "command"`, or a `command` in the entry's `source`) or a
`headersHelper` anywhere in a manifest; `whoami` lists them under `plugin_asks.refused`. Both
show on the install card (**Command source**, **Headers helper**). The official
marketplace (`axl install` sets up Axle's plugin), `serve` sources and sources the project
turned off are not asked about.

## Narrowing a source

A plain re-add only widens: `all` stays `all`. To narrow a source, add it again with
`--replace` (`axl sources add acme/market --replace --project github.com/acme/web`, or
`"replace": true` on `POST /v1/admin/sources`). Where it applies becomes exactly the new
list. Projects dropped from it stop getting its skills and its install questions. The
install approval is kept, since it is for the commit, not the projects. Narrowing from `all`
turns auto-install off (it is for workspace sources only), and each kept project asks once,
because a machine-wide answer to the `all` question does not cover a project question.

## Updating installed plugins

At session start an installed expected plugin is compared with the approved one: by the
manifest `version` when the approved install card recorded one (its `plugin.json` or
marketplace entry sets it, and the harness reports one), otherwise by the commit. A plugin
that lives in another repository is compared with its marketplace entry's approved commit.
A manifest version is behind only when it is numerically older, so a newer install is not
asked to go back. When it is behind, the session is asked (an update question in the same
section and `plugin_asks`, with `kind` `update`, `installed` and `version`): **Update** /
Not now / Skip this version.

The update pins the marketplace at the approved commit, as the install does, whether the
marketplace was pinned or tracks a branch: a plain `claude plugin marketplace update` keeps a
pinned marketplace at its old commit, and moves a branch-tracking one to the branch head,
past the approval. Claude Code refuses to add a marketplace again from another source while
its `extraKnownMarketplaces` entry in user settings names the old one, and
`claude plugin marketplace remove` uninstalls its plugins and deletes their options. So the
question names one settings change, made first with the agent's file edit tool: in
`~/.claude/settings.json` (`$CLAUDE_CONFIG_DIR/settings.json` when set), set
`extraKnownMarketplaces.<marketplace>.source.ref` to the approved commit. Then:

```sh
claude plugin marketplace add '<owner/repo>#<commit>' --json && claude plugin update <plugin>@<marketplace> --scope <user|project|local> --json
```

A project or local install is updated from the project's folder. The agent records the answer
with [`plugin_answer`](mcp-tools.md#plugin_answer): `updated` (not asked again for 7 days at
that version), `later` (Not now: asked again next session) or `skip` (Skip this version:
remembered per machine, project, plugin and version, so a newer approved version asks
again). When the marketplace auto-updates (`autoUpdate` on in `known_marketplaces.json`)
nothing is asked: the section and `plugin_asks.updating` only report the update. Install
cards approved before this release recorded no versions, so their plugins compare by commit.

Each report also checks the installed `gitCommitSha` against the approved commit (or an
external entry's pinned commit). An installed commit the owner approved earlier is only
behind (the update question covers it); any other mismatch raises **Installed commit not approved** on
*Needs you*, once per machine, plugin and installed commit, with **Mark resolved**.

The [Agent context page](web-ui.md#settings) lists every machine's plugins from expected
sources (**Plugin installs**), with the answer each gave and **Ask again**.

**Fleet runs** have no one to ask. For a source that applies to all projects, the owner can
turn on **Install on fleet runs** (`auto_install`) on the Agent context page; it is set
there only, never by an MCP tool or the CLI, and a source for a project list never takes it.
A Claude Code fleet run then installs each approved plugin of that source itself, pinned to
the approved commit, and fails if the installed commit is not the approved one (or an
approved external entry's). Refused sources and sources the run's project turned off are left
out. See [Skills and plugins on a run](fleets.md#skills-and-plugins-on-a-run).

## Switching off a plugin a project turned off

When a project turns a source off and this machine reports one of its plugins installed
machine-wide, the project's sessions are asked once: **Switch off here** / Leave on (a
`switch_off` question in the same section and `plugin_asks`, counted in the three a session).

| Harness | Switch off here |
|---|---|
| Claude Code | `claude plugin disable <plugin>@<marketplace> --scope local`, run from the project's folder |
| Codex | no per-project disable command: the question names the edit, `[plugins."<plugin>@<marketplace>"]` with `enabled = false` in the project's `.codex/config.toml` |
| OpenCode | no per-project switch: nothing is asked, the section and `plugin_asks.stays_on` only tell the user |

The agent records `switched_off` or `left_on` with [`plugin_answer`](mcp-tools.md#plugin_answer);
either is kept per machine, harness, project and plugin, so the question is not asked again
(**Ask again** on the Agent context page clears it). It shares the row an install or update answer for the
same machine, project and plugin uses, so a project that turns the source back on and off
again may be asked again.

## Sources from config files

The workspace repo can declare agent context too, read with its `axle.toml` at the bound
branch's head (see [The workspace config repo](configuration.md#the-workspace-config-repo)):

```toml
# axle.toml
version = 1
lock = ["source:obra/superpowers"]

[[sources]]
repo = "obra/superpowers"
rev = "<full 40-character commit SHA>"   # required: the commit served
ref = "main"                             # optional: an update PR when it moves
path = ""                                # optional subdirectory
mode = "auto"                            # auto | serve | install
applies_to = "all"                       # or a list of project keys or ids
```

- **`instructions.md`** at the repo root becomes `agent.instructions` (setting it in
  `axle.toml` too refuses the commit).
- **`skills/`** at the repo root is served to every project as a source of the workspace repo
  itself, at the commit its directory last changed in.
- A project's `.axle/config.toml` may list `[[sources]]` the same way, without `applies_to`
  (refused there: they apply to that project only), its own skills in `.axle/skills/<name>/`,
  and what it turns off:

  ```toml
  [context]
  disable = ["pbakaus/impeccable"]     # sources
  disable_skills = ["critique"]        # skills, by name
  ```

  The server reads these from the project's repo on a push to its default branch and hourly
  (see [A project's own repo](configuration.md#a-projects-own-repo)).

Every change to sources from a file waits on **Needs you** as a config change, even from a
workspace repo that trusts merges: adding, removing or moving a source (a new `rev`, or a
changed skills directory), and a disable. Until you approve, the approved list keeps serving.
A changed `instructions.md` waits like any `agent.instructions` change (at once only when the
binding trusts merges). A file source is pinned at its `rev`. One that names a `ref` follows it
through the file: when the ref's head moves past `rev`, Axle opens a pull request in the file's
repo that changes that `rev` line, at most one open per entry (see [Update PRs for sources that
follow a ref](configuration.md#update-prs-for-sources-that-follow-a-ref)). `axl sources list`
and the Agent context page show "follows `<ref>`" with the open PR's number (`follows`,
`update_pr` and `warning` in the `--json` answer), or a warning when Axle can't write there. A repo added with `axl sources` or
on the Agent context page takes the place of a file's source for the same repo in a project
when it applies to that project and is not personal (its audience is empty); an `install`
one still takes its place, so the harness installs it and Axle does not serve the file's
copy. A personal source, which is not served yet, leaves the file's source served. Sources
from files are served to sessions (`whoami`, `skill_get`) and listed, read-only, on the Agent
context page and by `axl sources list` with the file they come from (`from` in its `--json`
answer, `null` for a source added with the CLI or on the page). The list holds every entry
of the workspace repo's `axle.toml`, also one for projects not registered yet, and says where
an added source takes a file source's place (`shadowed_in`: `null`, `"all"`, or the project
keys where it is not served). `axl sources remove` and
`refresh` refuse a repo only a file names. A project file's `[context] disable` turns off any
source for that project, one added with the CLI or on the page too, unless the workspace
repo's `axle.toml` locks it.

## Sources from registries

A [registry](extensions.md#skill-sources) may list `skill-source` entries. Approving one for a
project in the Registry tab reads the repository at the entry's `rev` and subscribes that
project to it, pinned, exactly as a source added on the Agent context page would be, with its
install card when the contents need one. The approval pins the entry's checksum, which covers
the commit, so a new commit is a new entry version and needs a new approval. The entry's kill
switch turns the source off for that project. A repository already subscribed at another
commit or path, or one that follows its ref (not `pin`), is refused; remove it on the Agent
context page first.
