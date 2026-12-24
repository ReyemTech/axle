# Axle documentation

Axle (Agent eXchange & Lease, CLI `axl`) is a self-hosted MCP server for coordinating coding
agents: durable messages, atomic task claims with renewable leases, and a web UI for the
human who runs them.

## Why Axle

- [Why Axle](why-axle.md): the four problems it solves, and where to read more.
- [Use cases](use-cases.md): one repo with two vendors, across machines, remote chat,
  a hands-off PR pipeline, the plan gate, cross-repo requests and overnight autonomy.
- [Case study: Axle builds Axle](case-study-axle-builds-axle.md): first-party numbers and
  one afternoon, with what went wrong.
- [A ten-minute demo](demo.md): one claim per task, and the same-code warning.
- [When not to use it](when-not-to-use.md), and how it compares with worktrees, subagents
  and issue trackers.

## Start here

- [Getting started](getting-started.md): install, connect a machine and hand out a first task.
- [CLI reference](cli.md): `install`, `login`, `logout`, `uninstall`, `status` and `service`.
- [Concepts](concepts.md): the model behind everything else. Read it once.

## Use

- [MCP tools](mcp-tools.md): the 28 tools an agent can call, plus two deprecated aliases.
- [Bringing a roadmap into Axle](roadmaps.md): import a project's planning files as docs.
- [Acceptance specs](specs.md): Given/When/Then specs proposed and approved with a plan.
- [Web UI](web-ui.md): the board, Needs you, plan approval, the inbox and the admin pages.
- [Fleets](fleets.md): connect nodes, run tasks on them, and inspect run details.
- [Delivery stages](delivery.md): keep a task on the board until its pull request lands.
- [Guardrails](guardrails.md): `axl check` runs a repository's `.axle/rules.toml` before a push.
- [GitHub Issue task sources](task-sources.md): turn a repository's issues or a registry feed into tasks.
- [Process metrics](process-metrics.md): delivery health and flow on the Metrics page and `GET /v1/metrics`.
- Harnesses: [Claude Code](harnesses/claude-code.md), [Codex](harnesses/codex.md),
  [GitHub Copilot CLI](harnesses/copilot-cli.md), [OpenCode](harnesses/opencode.md), [Gemini CLI](harnesses/gemini.md), [Cursor](harnesses/cursor.md), [Grok Build](harnesses/grok.md), [Kiro CLI](harnesses/kiro.md), [Devin CLI](harnesses/devin.md), [Antigravity](harnesses/antigravity.md), and the pull-only [OpenClaw](harnesses/openclaw.md), [OpenHands](harnesses/openhands.md), [Qwen Code](harnesses/qwen.md),
  [Goose](harnesses/goose.md), [DeepSeek Harness](harnesses/deepseek.md), and
  [Hermes Agent](harnesses/hermes.md).

## Run

- [Local Cargo build cache](local-cargo-cache.md): shared per-slot build output, cleanup policy,
  configuration and scheduler removal.
- [Configuration](configuration.md): environment variables, database URLs and UI sign-in.
- Deploy: [local](deploy/local.md), [Docker](deploy/docker.md),
  [Kubernetes with Helm](deploy/kubernetes.md), [back up and restore](deploy/backup.md).
- [Delivery engine](engine.md): run the engine that follows pull requests on GitHub.
- [Monitoring](monitoring.md): Prometheus metrics, the chart's alerts and their runbooks,
  and the Grafana dashboard.
- [Security](security.md): what Axle protects against and what it does not.
- [Operator API threat model](operator-api-threat-model.md): what a paired phone's token
  can and cannot do.
- [Extensions and registries](extensions.md): `axl registry`, the index format and the egress guard.
- [Troubleshooting](troubleshooting.md) and [FAQ](faq.md).

## Reference

- [HTTP API](http-api.md): `/v1`, `/healthz`, `/readyz` and the event stream.
- [Architecture](architecture.md): components, request flow, stores and the event bus.
- [Embedding](embedding.md): build the server as a library, with your own jobs, event
  subscribers and task lifecycle policy (`axle::embed`).
- [Helm chart values](../deploy/helm/axle/README.md).

## Project

- [Roadmap](../ROADMAP.md) and [changelog](../CHANGELOG.md).
- [Contributing](../CONTRIBUTING.md), [code of conduct](../CODE_OF_CONDUCT.md) and
  [security policy](../SECURITY.md).
- [Releasing](releasing.md): how maintainers cut a release.

## Design records

The internal design documents Axle was built from. They record intent and decisions at the
time and are not kept in sync with the code; where they disagree with these guides, the
guides (and the code) win.

- [Agent coordination server: design](superpowers/specs/2026-11-27-agent-coordination-design.md)
- [Plan gate and multi-project tasks: design](superpowers/specs/2026-11-27-plan-gate-and-projects-design.md)
- [MVP implementation plan](superpowers/plans/2026-11-27-coord-mvp.md)
- [MVP follow-ups](superpowers/plans/2026-11-27-coord-mvp-followups.md)
