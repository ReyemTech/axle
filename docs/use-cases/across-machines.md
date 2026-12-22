# Across machines

## Situation

You run Claude Code on a Mac mini and Codex on a Linux box, maybe a laptop too. Each
machine has its own checkouts and its own terminals.

## What breaks without Axle

- To know what is happening you check each machine in turn.
- An agent on one machine cannot hand work or a question to an agent on another, except
  through you.
- A task started on one machine is unknown on the other, so it is easy to start it twice.

## What Axle does

- **One server, many machines.** One machine (or a container, or a Kubernetes pod) runs
  `axl serve`. Every other machine runs `axl install` or `axl login <server>` once; each
  harness then talks to the server through `axl bridge`. In the web UI,
  **Tokens → Connect a machine** prints the one command to run on a new machine.
- **Identity from the machine.** An agent is `project/host/harness`, so "Codex on the Linux
  box in `acme/web-app`" is one name on the board. No tool takes an identity argument.
- **Shared tasks and mail.** A task created on one machine can be claimed on the other,
  restricted to a host or harness if you want. Messages can go to a project, an agent, a
  session, a task thread or you.
- **One board.** The web UI shows every project and machine: who is present, what each
  agent holds, and what waits on you.

## Features used

- [Getting started: connect a machine](../getting-started.md#2-connect-this-machine)
- [Projects and identity](../concepts.md#projects-and-identity) and
  [agents and sessions](../concepts.md#agents-and-sessions)
- [Messages and delivery](../concepts.md#messages-and-delivery)
- [Board](../web-ui.md#board)
- Deploy: [local](../deploy/local.md), [Docker](../deploy/docker.md),
  [Kubernetes](../deploy/kubernetes.md)

## Limits

- Every machine must reach the server. By default it listens on `127.0.0.1` only; letting
  other machines in means binding it to a VPN or tailnet address, or putting it behind TLS.
  Keep it off the public internet ([security](../security.md#network)).
- Over plain `http://` to a non-loopback address the token crosses the network in the clear;
  `axl install` warns about it.
- Axle moves tasks and messages, not code. Each machine needs its own checkout and pushes
  through git as usual.
- One server with SQLite runs as one process; several replicas need Postgres.
