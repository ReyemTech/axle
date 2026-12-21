#!/usr/bin/env bash
# Install shared Cargo cache routing and a per-user hourly sweeper on macOS or Linux.
set -euo pipefail

repo_root="$(cd "$(dirname "$0")/.." && pwd -P)"
git_common_dir="$(git -C "$repo_root" rev-parse --git-common-dir)"
if [[ "$git_common_dir" != /* ]]; then
  git_common_dir="$repo_root/$git_common_dir"
fi
worktrees_dir="$(cd "$git_common_dir/.." && pwd -P)/.worktrees"
install_root="$HOME/.local/libexec/axle-cargo-sweeper"
cargo_config="$HOME/.cargo/config.toml"
cache_root="${AXLE_CARGO_CACHE_ROOT:-${XDG_CACHE_HOME:-$HOME/.cache}/axle/cargo}"
label=com.reyemtech.axle-cargo-sweep

case "$(uname -s)" in
  Darwin)
    platform=launchd
    command -v clang >/dev/null || { echo "macOS sweeper setup requires Xcode Command Line Tools (clang)" >&2; exit 1; }
    ;;
  Linux) platform=systemd ;;
  *) echo "Cargo cache installer supports macOS and Linux" >&2; exit 2 ;;
esac

if [ -e "$cargo_config" ] && ! grep -q '^# Managed by Axle Cargo cache sweeper$' "$cargo_config"; then
  echo "Refusing to replace existing $cargo_config; merge the Axle [build] paths manually." >&2
  exit 1
fi

# Build the stable native entry point under the user's home directory before touching
# selected cache/worktree roots. It can test access to existing ancestors without writes.
if [ "$platform" = launchd ]; then
  install -d "$install_root/scripts"
  launcher="$install_root/axle-cargo-sweeper-launcher"
  clang -Wall -Wextra -Werror "$repo_root/scripts/cargo-sweeper-launcher.c" -o "$launcher"
  chmod 0755 "$launcher"
  for root in "$cache_root" "$worktrees_dir"; do
    ancestor="$root"
    while [ ! -e "$ancestor" ]; do
      parent="$(dirname "$ancestor")"
      [ "$parent" != "$ancestor" ] || break
      ancestor="$parent"
    done
    if ! "$launcher" --check-access "$ancestor"; then
      case "$root" in
        "$HOME"|"$HOME/"*)
          echo "Cannot access $root (nearest existing path: $ancestor). Check its permissions and rerun the installer." >&2
          ;;
        *)
          open 'x-apple.systempreferences:com.apple.settings.PrivacySecurity.extension?Privacy_AllFiles' >/dev/null 2>&1 || open -a 'System Settings' >/dev/null 2>&1 || true
          cat >&2 <<EOF
Cannot access the configured path before installation:
  $root
Nearest existing path checked:
  $ancestor

Full Disk Access setup:
1. In System Settings > Privacy & Security > Full Disk Access, click +.
2. Press Command-Shift-G, paste this exact executable path, and click Open:
   $launcher
3. Turn on the switch for "axle-cargo-sweeper-launcher".
4. Rerun: scripts/install-cargo-sweeper.sh

Axle cannot grant Full Disk Access itself. No cache or worktree paths were changed.
EOF
          ;;
      esac
      exit 1
    fi
  done
fi

install -d "$HOME/.cargo" "$install_root/scripts" "$HOME/.local/bin"
if [ "$platform" = launchd ]; then
  "$launcher" --mkdir -p "$cache_root/slot-0/target" "$cache_root/slot-0/build"
else
  install -d "$cache_root/slot-0/target" "$cache_root/slot-0/build"
fi
install -m 0755 "$repo_root/scripts/axl-cargo" "$repo_root/scripts/sweep-cargo-cache.sh" \
  "$repo_root/scripts/sweep-target.sh" "$install_root/scripts/"
if [ -e "$HOME/.local/bin/axl-cargo" ] && [ ! -L "$HOME/.local/bin/axl-cargo" ]; then
  echo "Refusing to replace non-symlink $HOME/.local/bin/axl-cargo" >&2
  exit 1
fi
ln -sfn "$install_root/scripts/axl-cargo" "$HOME/.local/bin/axl-cargo"
cat >"$cargo_config" <<EOF
# Managed by Axle Cargo cache sweeper
[build]
target-dir = "$cache_root/slot-0/target"
build-dir = "$cache_root/slot-0/build"
EOF

# Keep host-specific paths out of the systemd and launchd unit syntax. Bash's %q quoting
# makes the generated user-owned launcher safe when cache or checkout paths contain spaces.
cache_root_quoted="$(printf '%q' "$cache_root")"
worktrees_quoted="$(printf '%q' "$worktrees_dir")"
sweeper_quoted="$(printf '%q' "$install_root/scripts/sweep-cargo-cache.sh")"
cat >"$install_root/run-sweeper.sh" <<EOF
#!/usr/bin/env bash
set -euo pipefail
export AXLE_CARGO_CACHE_ROOT=$cache_root_quoted
export AXLE_WORKTREES_DIR=$worktrees_quoted
exec $sweeper_quoted "\$@"
EOF
chmod 0755 "$install_root/run-sweeper.sh"

# Confirm the exact installed script is safe before loading its scheduler.
if [ "$platform" = launchd ]; then
  "$launcher" --dry-run
else
  AXLE_CARGO_CACHE_ROOT="$cache_root" AXLE_WORKTREES_DIR="$worktrees_dir" \
    "$install_root/scripts/sweep-cargo-cache.sh" --dry-run
fi

case "$platform" in
  systemd)
    unit_dir="$HOME/.config/systemd/user"
    install -d "$unit_dir"
    install -m 0644 "$repo_root/deploy/systemd/user/axle-cargo-sweep.service" \
      "$repo_root/deploy/systemd/user/axle-cargo-sweep.timer" "$unit_dir/"
    systemctl --user daemon-reload
    systemctl --user enable --now axle-cargo-sweep.timer
    systemctl --user list-timers --all --no-pager axle-cargo-sweep.timer
    ;;
  launchd)
    agent_dir="$HOME/Library/LaunchAgents"
    plist="$agent_dir/$label.plist"
    install -d "$agent_dir"
    # A stable native executable is required for macOS privacy grants. launchd and
    # TCC can then identify this exact path while it delegates to the maintained shell job.
    launcher_xml="${launcher//&/\&amp;}"
    launcher_xml="${launcher_xml//</\&lt;}"
    launcher_xml="${launcher_xml//>/\&gt;}"
    cat >"$plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$label</string>
  <key>ProgramArguments</key><array><string>$launcher_xml</string></array>
  <key>RunAtLoad</key><true/>
  <key>StartInterval</key><integer>3600</integer>
</dict>
</plist>
EOF
    plutil -lint "$plist"
    launchctl bootout "gui/$(id -u)/$label" >/dev/null 2>&1 || true
    launchctl bootstrap "gui/$(id -u)" "$plist"
    launchctl enable "gui/$(id -u)/$label"
    if [[ "$cache_root" == "$HOME/"* && "$worktrees_dir" == "$HOME/"* ]]; then
      echo "Both configured roots are inside your home directory; Full Disk Access is not needed for these paths."
    else
      if ! open 'x-apple.systempreferences:com.apple.settings.PrivacySecurity.extension?Privacy_AllFiles' >/dev/null 2>&1; then
        open -a 'System Settings' >/dev/null 2>&1 || true
      fi
      cat <<EOF

Full Disk Access setup (needed only if the configured roots require protected-file access):
1. The Full Disk Access pane is opening now. If it did not open, use System Settings > Privacy & Security > Full Disk Access.
2. Click +, press Command-Shift-G in the file picker, and paste this path:
   $launcher
3. Click Open, then turn on the switch for "axle-cargo-sweeper-launcher".
4. Run this check after enabling it:
   "$launcher" --dry-run

Axle cannot grant Full Disk Access itself. macOS requires you to approve this change.
EOF
    fi
    ;;
esac
