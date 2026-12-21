#!/usr/bin/env bash
# Install shared Cargo cache routing and a per-user hourly sweeper on macOS or Linux.
set -euo pipefail

repo_root="$(cd "$(dirname "$0")/.." && pwd -P)"
install_root="$HOME/.local/libexec/axle-cargo-sweeper"
cargo_config="$HOME/.cargo/config.toml"
cache_root="${AXLE_CARGO_CACHE_ROOT:-${XDG_CACHE_HOME:-$HOME/.cache}/axle/cargo}"
label=com.reyemtech.axle-cargo-sweep

case "$(uname -s)" in
  Darwin) platform=launchd ;;
  Linux) platform=systemd ;;
  *) echo "Cargo cache installer supports macOS and Linux" >&2; exit 2 ;;
esac

if [ -e "$cargo_config" ] && ! grep -q '^# Managed by Axle Cargo cache sweeper$' "$cargo_config"; then
  echo "Refusing to replace existing $cargo_config; merge the Axle [build] paths manually." >&2
  exit 1
fi

install -d "$HOME/.cargo" "$cache_root/slot-0/target" "$cache_root/slot-0/build" \
  "$install_root/scripts" "$HOME/.local/bin"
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

# Confirm the exact installed script is safe before loading its scheduler.
AXLE_CARGO_CACHE_ROOT="$cache_root" AXLE_WORKTREES_DIR="$repo_root/.worktrees" \
  "$install_root/scripts/sweep-cargo-cache.sh" --dry-run

case "$platform" in
  systemd)
    unit_dir="$HOME/.config/systemd/user"
    install -d "$unit_dir"
    sed -e "s|@CACHE_ROOT@|$cache_root|g" -e "s|@WORKTREES@|$repo_root/.worktrees|g" \
      "$repo_root/deploy/systemd/user/axle-cargo-sweep.service" \
      >"$unit_dir/axle-cargo-sweep.service"
    chmod 0644 "$unit_dir/axle-cargo-sweep.service"
    install -m 0644 "$repo_root/deploy/systemd/user/axle-cargo-sweep.timer" "$unit_dir/"
    systemctl --user daemon-reload
    systemctl --user enable --now axle-cargo-sweep.timer
    systemctl --user list-timers --all --no-pager axle-cargo-sweep.timer
    ;;
  launchd)
    agent_dir="$HOME/Library/LaunchAgents"
    plist="$agent_dir/$label.plist"
    install -d "$agent_dir"
    sed -e "s|@HOME@|$HOME|g" -e "s|@CACHE_ROOT@|$cache_root|g" \
      -e "s|@WORKTREES@|$repo_root/.worktrees|g" \
      "$repo_root/deploy/launchd/$label.plist" >"$plist"
    plutil -lint "$plist"
    launchctl bootout "gui/$(id -u)/$label" >/dev/null 2>&1 || true
    launchctl bootstrap "gui/$(id -u)" "$plist"
    launchctl enable "gui/$(id -u)/$label"
    ;;
esac
