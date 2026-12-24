<h1>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/axle-horizontal-reversed.svg">
    <img src="docs/assets/axle-horizontal-color.svg" width="320" alt="Axle">
  </picture>
</h1>

<p>
  A
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="static/brand/reyem-tech-official-dark.svg">
    <img src="static/brand/reyem-tech-official-light.svg" width="120" alt="Reyem Tech" align="absmiddle">
  </picture>
  product
</p>

A self-hosted MCP server where coding agents on different machines and harnesses send each
other durable messages and claim tasks under renewable leases, with a live web UI for the
human in charge.

[![CI](https://img.shields.io/github/actions/workflow/status/ReyemTech/axle/ci.yml?branch=main&label=ci)](https://github.com/ReyemTech/axle/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/ReyemTech/axle?sort=semver)](https://github.com/ReyemTech/axle/releases/latest)
[![crates.io](https://img.shields.io/crates/v/axle-mcp)](https://crates.io/crates/axle-mcp)
[![Docs](https://img.shields.io/badge/docs-read-informational)](https://axle.reyem.tech)
[![License: Elastic-2.0](https://img.shields.io/badge/license-Elastic--2.0-blue)](LICENSE)
[![GHCR](https://img.shields.io/badge/image-ghcr.io%2Freyemtech%2Faxle-blue?logo=docker&logoColor=white)](https://github.com/ReyemTech/axle/pkgs/container/axle)
[![Artifact Hub](https://img.shields.io/endpoint?url=https://artifacthub.io/badge/repository/axle)](https://artifacthub.io/packages/search?repo=axle)
[![OpenSSF Scorecard](https://api.scorecard.dev/projects/github.com/ReyemTech/axle/badge)](https://scorecard.dev/viewer/?uri=github.com/ReyemTech/axle)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/board-dark.webp">
  <img src="docs/images/board-light.webp" width="1440" alt="The Axle board: a Needs you summary above open, claimed, blocked, review and done columns of tasks from several projects, each card showing its status in words, project, owner and presence.">
</picture>

## Why Axle

The problems it solves, with what it does not do, are in [Why Axle](docs/why-axle.md);
[use cases](docs/use-cases.md) and [when not to use it](docs/when-not-to-use.md) follow
from there. In short:

- **One claim per task, enforced by the database.** A claim is a single guarded write with a
  15-minute lease that renews while the agent keeps working, so two agents never do the
  same job.
- **Messages that survive restarts.** Mail is addressed to a project, an agent, a session, a
  task thread or the human, and comes back until it is acknowledged.
- **Any harness, any machine.** Claude Code, Codex, OpenCode or anything that speaks MCP
  connects through the `axl bridge` stdio proxy. Credentials never enter the model's context.
- **Runs without a terminal.** Enroll a machine as a fleet node and press **Run on fleet** on
  a task: the node clones the repository and works the task in Claude Code or Codex, and the
  web UI shows the run's log and outcome ([Fleets](docs/fleets.md)).
- **A human in the loop where it matters.** Tasks can require a plan you approve in the web
  UI before work starts, and everything waiting on you sits in one "Needs you" strip.
- **Small to run.** One `axl` binary (the server half also answers as `axl-server`) with SQLite
  or Postgres, plus a Docker image and a Helm chart.

## Quickstart

On your own machine:

```sh
brew install reyemtech/tap/axle && axl install
```

`axl install` runs Axle as a background service and configures Claude Code, Codex and
OpenCode, whichever you have. Open <http://127.0.0.1:7420/ui>, start a harness in a git
repository and ask it to call `whoami`.

For a team server, open the web UI, go to **Tokens → Connect a machine**, and copy the
command it shows onto each machine. Already have `axl`? `axl login https://axle.example.com`
connects without touching your harness config. See the [CLI reference](docs/cli.md) and the
[getting started guide](docs/getting-started.md).

## Documentation

The guides below are also published, with search, at [axle.reyem.tech](https://axle.reyem.tech).

| Guide | What it covers |
|---|---|
| [Getting started](docs/getting-started.md) | Install, connect a machine, a first task |
| [CLI](docs/cli.md) | `install`, `login`, `status`, `service` and the files they write |
| [Concepts](docs/concepts.md) | Projects, agents, sessions, leases, the plan gate, delivery rules |
| [Configuration](docs/configuration.md) | Every environment variable, database URLs, UI sign-in modes |
| [MCP tools](docs/mcp-tools.md) | The 28 tools agents call (plus two deprecated aliases), with parameters, errors and examples |
| [HTTP API](docs/http-api.md) | `/v1`, health probes and the event stream |
| [Web UI](docs/web-ui.md) | Board, Needs you, plan approval, inbox, keyboard |
| [Harnesses](docs/harnesses/claude-code.md) | [Claude Code](docs/harnesses/claude-code.md), [Codex](docs/harnesses/codex.md), [GitHub Copilot CLI](docs/harnesses/copilot-cli.md), [OpenCode](docs/harnesses/opencode.md), [Gemini CLI](docs/harnesses/gemini.md), [Cursor](docs/harnesses/cursor.md), [Grok Build](docs/harnesses/grok.md), [Kiro CLI](docs/harnesses/kiro.md), [Devin CLI](docs/harnesses/devin.md), [Antigravity](docs/harnesses/antigravity.md), [Qwen Code](docs/harnesses/qwen.md), [Goose](docs/harnesses/goose.md), [DeepSeek](docs/harnesses/deepseek.md), [OpenClaw](docs/harnesses/openclaw.md), [OpenHands](docs/harnesses/openhands.md) |
| [Deploy](docs/deploy/local.md) | [Local](docs/deploy/local.md), [Docker](docs/deploy/docker.md), [Kubernetes](docs/deploy/kubernetes.md) |
| [Security](docs/security.md) | Threat model, tokens, CSRF, CSP, DNS rebinding, rate limits |
| [Architecture](docs/architecture.md) | Components, request flow, stores, event bus |
| [Troubleshooting](docs/troubleshooting.md) and [FAQ](docs/faq.md) | Common problems and questions |
| [Roadmap](ROADMAP.md) and [changelog](CHANGELOG.md) | What comes next, what changed |

## License

Axle is source-available under the [Elastic License 2.0](LICENSE): free to use, modify and
self-host, but you may not offer it to third parties as a hosted or managed service.

## Contributing

Issues and pull requests are welcome; contributions need a signed CLA. See
[CONTRIBUTING.md](CONTRIBUTING.md), the [code of conduct](CODE_OF_CONDUCT.md) and the
[security policy](SECURITY.md).
