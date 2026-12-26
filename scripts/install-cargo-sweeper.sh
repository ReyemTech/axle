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

xml_escape() {
  local value="$1"
  value="${value//&/\&amp;}"
  value="${value//</\&lt;}"
  value="${value//>/\&gt;}"
  printf '%s' "$value"
}

# --volume-sweep: only refresh the scripts a hand-made volume sweep job runs
# (~/.local/bin/axl-disk-sweep.sh and axl-sweep-target.sh) from this checkout. It leaves
# Cargo config, launchd/systemd units and schedules alone.
if [ "${1:-}" = --volume-sweep ]; then
  bin_dir="$HOME/.local/bin"
  install -d "$bin_dir"
  install -m 0755 "$repo_root/scripts/sweep-target.sh" "$bin_dir/axl-sweep-target.sh"
  install -m 0755 "$repo_root/scripts/sweep-volume.sh" "$bin_dir/axl-disk-sweep.sh"
  echo "Installed $bin_dir/axl-disk-sweep.sh and $bin_dir/axl-sweep-target.sh. Preview: $bin_dir/axl-disk-sweep.sh --dry-run"
  exit 0
fi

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

# macOS protected-path access must be checked and used from a launchd process so TCC
# attributes it to the stable native launcher, not Terminal.
if [ "$platform" = launchd ]; then
  install -d "$install_root/scripts"
  launcher="$install_root/axle-cargo-sweeper-launcher"
  if [ "${AXLE_CARGO_SWEEPER_LAUNCHD_CHILD:-0}" != 1 ]; then
    launcher_tmp_dir="$(mktemp -d "$install_root/.launcher-build.XXXXXX")"
    trap 'rm -rf "$launcher_tmp_dir"' EXIT
    # Keep the output basename stable: Apple clang embeds an LC_UUID derived from it.
    launcher_tmp="$launcher_tmp_dir/axle-cargo-sweeper-launcher"
    clang -Wall -Wextra -Werror "$repo_root/scripts/cargo-sweeper-launcher.c" -o "$launcher_tmp"
    # Keep the ad-hoc code-signing identifier stable across temporary build paths.
    # macOS Full Disk Access is associated with this code identity, so signing the
    # random temp filename would invalidate the grant on every installer run.
    codesign -s - -f -i axle-cargo-sweeper-launcher "$launcher_tmp"
    chmod 0755 "$launcher_tmp"
    if ! cmp -s "$launcher_tmp" "$launcher" 2>/dev/null; then
      mv -f "$launcher_tmp" "$launcher"
    fi
    rm -rf "$launcher_tmp_dir"
    trap - EXIT

    setup_label=com.reyemtech.axle-cargo-sweeper-install
    setup_plist="$install_root/$setup_label.plist"
    setup_status="$install_root/install-status"
    setup_log="$install_root/install.log"
    setup_err="$install_root/install.err"
    rm -f "$setup_status"
    : >"$setup_log"
    : >"$setup_err"
    launcher_xml="${launcher//&/\&amp;}"
    launcher_xml="${launcher_xml//</\&lt;}"
    launcher_xml="${launcher_xml//>/\&gt;}"
    script_path="$repo_root/scripts/install-cargo-sweeper.sh"
    script_xml="${script_path//&/\&amp;}"
    script_xml="${script_xml//</\&lt;}"
    script_xml="${script_xml//>/\&gt;}"
    status_xml="${setup_status//&/\&amp;}"
    status_xml="${status_xml//</\&lt;}"
    status_xml="${status_xml//>/\&gt;}"
    log_xml="${setup_log//&/\&amp;}"
    log_xml="${log_xml//</\&lt;}"
    log_xml="${log_xml//>/\&gt;}"
    err_xml="${setup_err//&/\&amp;}"
    err_xml="${err_xml//</\&lt;}"
    err_xml="${err_xml//>/\&gt;}"
    home_xml="$(xml_escape "$HOME")"
    path_xml="$(xml_escape "$PATH")"
    setup_environment="<key>EnvironmentVariables</key><dict><key>HOME</key><string>$home_xml</string><key>PATH</key><string>$path_xml</string>"
    if [ "${AXLE_CARGO_CACHE_ROOT+x}" = x ]; then
      cache_root_xml="$(xml_escape "$AXLE_CARGO_CACHE_ROOT")"
      setup_environment+="<key>AXLE_CARGO_CACHE_ROOT</key><string>$cache_root_xml</string>"
    fi
    if [ "${XDG_CACHE_HOME+x}" = x ]; then
      xdg_cache_xml="$(xml_escape "$XDG_CACHE_HOME")"
      setup_environment+="<key>XDG_CACHE_HOME</key><string>$xdg_cache_xml</string>"
    fi
    setup_environment+="</dict>"
    cat >"$setup_plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>$setup_label</string>
<key>ProgramArguments</key><array><string>$launcher_xml</string><string>--installer-child</string><string>$script_xml</string><string>$status_xml</string></array>
<key>RunAtLoad</key><true/>
${setup_environment}
<key>StandardOutPath</key><string>$log_xml</string>
<key>StandardErrorPath</key><string>$err_xml</string>
</dict></plist>
EOF
    plutil -lint "$setup_plist"
    launchctl bootout "gui/$(id -u)/$setup_label" >/dev/null 2>&1 || true
    launchctl bootstrap "gui/$(id -u)" "$setup_plist"
    status_code=
    for _ in {1..600}; do
      if [ -s "$setup_status" ]; then
        status_code="$(cat "$setup_status")"
        break
      fi
      sleep 1
    done
    launchctl bootout "gui/$(id -u)/$setup_label" >/dev/null 2>&1 || true
    rm -f "$setup_plist" "$setup_status"
    if [ -z "$status_code" ]; then
      echo "Timed out waiting for the launchd installer child. Logs: $setup_log and $setup_err" >&2
      exit 1
    fi
    if [ "$status_code" != 0 ]; then
      cat "$setup_log" "$setup_err" >&2 || true
      echo "The launchd installer child exited with status $status_code. See $setup_log and $setup_err." >&2
      exit "$status_code"
    fi
    cat "$setup_log"
    cat "$setup_err" >&2
    echo "Installed hourly Cargo cache sweeper. Launchd logs: $HOME/Library/Logs/axle-cargo-sweeper.log and $HOME/Library/Logs/axle-cargo-sweeper.err"
    exit 0
  else
    for root in "$cache_root" "$worktrees_dir"; do
      case "$root" in
        /Volumes/*)
          volume_name="${root#/Volumes/}"
          volume_name="${volume_name%%/*}"
          if [ ! -d "/Volumes/$volume_name" ]; then
            echo "Configured path is on an absent or unmounted volume: $root" >&2
            exit 1
          fi
          ;;
      esac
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
Check that the volume is mounted and that POSIX permissions allow read, write, and search access; Full Disk Access may also be required.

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
    log_dir="$HOME/Library/Logs"
    log_path="$log_dir/axle-cargo-sweeper.log"
    err_path="$log_dir/axle-cargo-sweeper.err"
    install -d "$agent_dir" "$log_dir"
    # A stable native executable is required for macOS privacy grants. launchd and
    # TCC can then identify this exact path while it delegates to the maintained shell job.
    launcher_xml="${launcher//&/\&amp;}"
    launcher_xml="${launcher_xml//</\&lt;}"
    launcher_xml="${launcher_xml//>/\&gt;}"
    log_xml="$(xml_escape "$log_path")"
    err_xml="$(xml_escape "$err_path")"
    cat >"$plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$label</string>
  <key>ProgramArguments</key><array><string>$launcher_xml</string></array>
  <key>RunAtLoad</key><true/>
  <key>StartInterval</key><integer>3600</integer>
  <key>StandardOutPath</key><string>$log_xml</string>
  <key>StandardErrorPath</key><string>$err_xml</string>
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
