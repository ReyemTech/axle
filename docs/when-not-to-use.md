# When not to use Axle

Axle adds a server, a bridge and hooks to every machine. That is only worth it when several
agents work at the same time. Skip it when:

- **You run one agent in one repository.** There is nobody to collide with and nothing to
  coordinate. Your harness's own history and a branch per change are enough.
- **The work is throwaway.** A spike, a one-off script, an experiment you will delete:
  tasks, leases and review rounds are overhead there.
- **Your harness cannot use MCP.** Agents reach Axle through MCP tools (over the stdio
  `axl bridge`, or `/mcp` over HTTP). A tool that speaks neither cannot claim tasks or read
  mail. The [harness guides](harnesses/claude-code.md) list what is supported.

## Compared with what you may already use

| | Does | Does not | Use together? |
|---|---|---|---|
| [Git worktrees](https://git-scm.com/docs/git-worktree) alone | Give each session its own working directory and branch, so two sessions never edit the same checkout. | Tell one session what another is doing, which task is taken, or that two branches change the same function. | Yes. Axle's rules ask agents to work each task in its own worktree; Axle adds the claim, the overlap warnings and the board. |
| Built-in subagents ([Claude Code](https://code.claude.com/docs/en/sub-agents), [Codex](https://developers.openai.com/codex/multi-agent)) | Split work inside one session, on one machine, under one vendor. | Coordinate separate sessions, other vendors or other machines. | Yes. Axle tracks Claude Code subagents as delegations and asks agents to run each task's work in one. |
| [Linear](https://linear.app/docs) or [GitHub Issues](https://docs.github.com/en/issues) | Track work for people: backlog, status, discussion. | Give agents an atomic claim with a lease, or wake an idle agent session. | Yes. Axle can import GitHub Issues as tasks by label, Projects status or every new issue ([task sources](task-sources.md)). It has no Linear import. |

Still unsure? [Why Axle](why-axle.md) lists the problems it solves, and each
[use case](use-cases.md) states its limits.
