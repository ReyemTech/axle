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
ran the installer. It sweeps Axle's stale package build units after 24 hours. It also removes
an entire per-worktree `target` directory only when every file is older than 24 hours; a
worktree target with recent files still has its stale units and incremental caches swept. It
does not remove source worktrees. Active Cargo builds are skipped. Preview the work
with `just sweep-cargo-cache`; run the installed job manually with
`~/.local/libexec/axle-cargo-sweeper/run-sweeper.sh --dry-run`.

## Incremental caches

With `CARGO_INCREMENTAL=1`, each target's `<profile>/incremental/<crate>-<hash>/` caches can
grow to tens of GB a slot (on 2026-12-02 they filled a 477 GB volume). `scripts/sweep-target.sh`
gives them their own, shorter window:

| Condition | Incremental cache kept for |
|---|---|
| Default | 6 hours since its last write |
| The target's volume has under 40 GB free | 2 hours |
| That profile's `incremental/` is over the cap (default 20 GB) | 1 hour |

`--incremental-hours N` sets the window (and turns off the free-space rule);
`--incremental-cap-gb N` or `AXLE_SWEEP_INCREMENTAL_CAP_GB` sets the cap. Each run logs every
`incremental/` directory's size before and after, with the window it used. A target that a
`cargo` or `rustc` process names in its arguments or environment is skipped whole, and
`--dry-run` only lists what it would remove. `bash tests/sweep-target.sh` checks these rules
on a throwaway fixture.

## External build volume

A machine that keeps Cargo build dirs on an external volume (`/Volumes/ReyemTech/cargo-build/slotN`
and friends) can run `scripts/sweep-volume.sh` hourly instead. It sweeps every slot with
`sweep-target.sh` (units after 24 hours, 6 under 40 GB free), removes unpinned
`cargo-build/<hash>` dirs and `tmp/axl-fake-bin-*` dirs idle for a day (skipping a
`cargo-build/<hash>` dir a `cargo` or `rustc` process still names, checked with
`sweep-target.sh --in-use DIR`), and logs free space
before and after. `AXLE_SWEEP_VOLUME` picks the volume. Install or refresh it from a checkout
with:

```sh
scripts/install-cargo-sweeper.sh --volume-sweep
```

That copies the two scripts to `~/.local/bin/axl-disk-sweep.sh` and
`~/.local/bin/axl-sweep-target.sh` (the paths an existing launchd job runs) and changes nothing
else: no Cargo config, no launchd or systemd unit, no schedule. Preview with
`~/.local/bin/axl-disk-sweep.sh --dry-run`.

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
