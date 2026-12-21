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
`~/.local/libexec/axle-cargo-sweeper/run-sweeper.sh --dry-run`.

On Linux the scheduler is a systemd user timer. On macOS it is a launchd user agent with a
small native launcher at `~/.local/libexec/axle-cargo-sweeper/axle-cargo-sweeper-launcher`.
The fixed executable path lets macOS associate privacy permissions with the scheduled job;
the launcher delegates to the installed shell wrapper. It uses a fixed ad-hoc signing
identifier so repeated installer runs do not replace an identical launcher with a different
code identity and invalidate its Full Disk Access grant. The macOS installer requires `clang`
and `codesign` (provided by Xcode Command Line Tools). The installer runs its protected-path
preflight and setup as a temporary one-shot launchd agent, then reports the child result in
the terminal.

The job runs as the current user. When both configured roots are inside your home directory,
Full Disk Access is not needed. For roots that need protected-file access, the installer opens
the Full Disk Access pane if its read/write/search preflight fails, before it creates cache
directories. Click **+**, press **Command-Shift-G** in the file picker, paste the
exact launcher path printed by the installer, click **Open**, then turn on its switch. Axle
cannot grant Full Disk Access from a script on an unmanaged Mac. After enabling it, run the
printed `axle-cargo-sweeper-launcher --dry-run` command to check the scheduled job's paths and
permissions.
Re-run the installer after moving the home directory or changing the install path, then update
the Full Disk Access entry to the new launcher path.

Linux keeps its systemd user timer setup. AppArmor is not configured by this installer: the
sweeper only removes stale build output from explicitly configured user cache and worktree
directories, and a machine-wide profile would need site-specific policy and review. Hosts
without AppArmor continue to use the existing systemd setup unchanged.

`axl-cargo` is installed as a symlink at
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
