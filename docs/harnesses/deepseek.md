# DeepSeek Harness

DeepSeek Harness (`dsh`) connects to Axle through its native `@deepseek-ai/dsh-mcp-client`
plugin and gets all [21 tools](../mcp-tools.md) plus a short instructions block. It is
**pull only**: no hooks, no wake-up. The agent reads mail with `fetch_inbox` or `whoami`
during a turn.

## Set up

```sh
axl install --harness deepseek
```

It appends one row to `$DSH_HOME/cordis.patch.yml` (default `~/.dsh/`) and the instructions
block to `$DSH_HOME/AGENTS.md`. The patch file is edited as text, as one block between
`# >>> axle >>>` and `# <<< axle <<<` lines at the end of the patch list. Your other
patches, comments and `!!js` expressions are never parsed or evaluated. If the file is not a
block list at column 0, has YAML document markers, or already has an `axle-mcp` row axl did
not write, it prints the row to add by hand instead. A `<file>.axl-backup-<UTC timestamp>`
copy is saved first, and `axl uninstall --harness deepseek` removes the block.

The row runs `axl bridge --harness deepseek` in the directory where you launched `dsh`, so
the project comes from that directory.

## Identity: one host, one session

`dsh` runs one MCP process for every chat on a host and passes no per-request session id.
Axle never merges those chats into one session, so the bridge is one process session and
DeepSeek is **pull only**: nothing reserves or wakes it, and no hook speaks for one of its
chats. Use a separate `dsh` host for each independent agent. Revisit if `dsh` adds a
per-request session id.

## Support

| Install | Hooks | Wake | Delivery | Minimum version |
|---|---|---|---|---|
| `$DSH_HOME/cordis.patch.yml` | none | none (pull only) | `fetch_inbox` inside a turn | DeepSeek Harness 0.2.2-rc.1 (Node 24.9 or later) |

## Manual setup

```yaml
- insert:
    - id: axle-mcp
      name: '@deepseek-ai/dsh-mcp-client'
      config:
        serverName: axle
        transport: stdio
        command: axl
        args:
          - bridge
          - --harness
          - deepseek
        cwd: !!js process.cwd()
```

## Not verified

The `args` key of the plugin's stdio config and a live turn reading mail with `fetch_inbox`
have not been checked against a real `dsh`.
