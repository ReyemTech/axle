# Local Cargo build cache

`just install-cargo-sweeper` configures Cargo for this user account and installs an hourly
cleanup job. It is intended for developer machines that use several Axle worktrees. It changes
the global Cargo build output location, so builds for every Rust project use the shared cache.

The installer creates `~/.cargo/config.toml` with slot 0 as the default target and build
directory. `scripts/axl-cargo` leases another slot for wrapped builds, allowing several builds
to run without sharing intermediates. The default cache root is
`~/.cache/axle/cargo`; set `AXLE_CARGO_CACHE_ROOT` or `XDG_CACHE_HOME` before installing to
choose another root. Re-run the installer after changing these variables so Cargo's generated
config points to the same root used by the wrapper and sweeper. `AXLE_CARGO_SLOTS` controls the
number of slots used by `axl-cargo` (default 3, including direct-build slot 0).

The installed scheduler uses the `.worktrees` directory next to the repository from which you
ran the installer. It sweeps Axle's stale package build units and incremental caches after 24
hours. It also removes an entire per-worktree `target` directory only when every file is older
than 24 hours. It does not remove source worktrees. Active Cargo builds are skipped. Preview the work
with `just sweep-cargo-cache`; run the installed job manually with
`~/.local/libexec/axle-cargo-sweeper/scripts/sweep-cargo-cache.sh --dry-run`.

On Linux the scheduler is a systemd user timer. On macOS it is a launchd user agent. Both run
as the current user and operate on that user's cache and worktrees; Full Disk Access is not
needed for files in the user's home directory. `axl-cargo` is installed as a symlink at
`~/.local/bin/axl-cargo`; add that directory to `PATH` to use the wrapper directly.

To disable scheduled cleanup, run the matching command:

```sh
# Linux
systemctl --user disable --now axle-cargo-sweep.timer

# macOS
launchctl disable "gui/$(id -u)/com.reyemtech.axle-cargo-sweep"
launchctl bootout "gui/$(id -u)/com.reyemtech.axle-cargo-sweep"
```

To restore the previous Cargo routing, remove the managed `~/.cargo/config.toml` and restore
the file you backed up before installing (if one existed). The installer refuses to overwrite
an unmanaged Cargo config. Removing the generated file returns Cargo to its default output
location. The cache and worktree contents are left in place; remove the cache manually only
after confirming no build is using it.
