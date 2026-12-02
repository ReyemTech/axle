# Goose

Goose connects to Axle through the stdio bridge and gets all [21 tools](../mcp-tools.md)
plus a short instructions block. It is **pull only**: Goose has no hooks and no session
endpoint axl can reach, so the agent sees new messages only when it calls `fetch_inbox` or
`whoami` during a turn.

## Set up

```sh
axl install --harness goose
```

It adds the `extensions.axle` stdio extension to `~/.config/goose/config.yaml` and the
instructions block to `~/.config/goose/.goosehints`. The YAML is edited as text, as one block
between `# >>> axle >>>` and `# <<< axle <<<` lines under `extensions:`, so your comments and
other keys stay exactly as they were. If `extensions` is written inline (`extensions: {}`)
or already has an `axle` entry axl did not write, it prints the snippet to add by hand
instead. Configs with multiple YAML documents, inline content after a `---` document-start
marker, or an indented root mapping after that marker are also left unchanged for manual setup. A
`<file>.axl-backup-<UTC timestamp>` copy is saved first, and `axl uninstall --harness goose`
removes the block.

Start Goose in a repository and ask it to call `whoami`. The agent shows up as
`<project>/<host>/goose`.

## Identity

Goose starts one bridge process per session, so each chat is its own Axle session (inferred;
not yet confirmed against a real Goose).

## Support

| Install | Hooks | Wake | Delivery | Minimum version |
|---|---|---|---|---|
| `~/.config/goose/config.yaml` | none | none (pull only) | `fetch_inbox` inside a turn | Goose 1.52.0 |

## Manual setup

```yaml
extensions:
  axle:
    enabled: true
    type: stdio
    name: axle
    description: Axle coordination for coding agents
    cmd: axl
    args:
      - bridge
      - --harness
      - goose
    envs: {}
    timeout: 300
```

## Not verified

Live smoke tests (a Goose turn reading mail with `fetch_inbox`, and one bridge per chat) have
not been run yet.
