#!/bin/sh
# Adds `post_install` and `caveats` to the Homebrew formula dist generates, which dist 0.34
# cannot do itself. release.yml's publish-homebrew-formula job runs it on Formula/axle.rb
# before committing to the tap.
#
#   sh scripts/release/brew-post-install.sh Formula/axle.rb
#
# - post_install runs `axl install --refresh`, which re-applies the harness configs an
#   earlier `axl install` recorded and does nothing on a machine without one. A failure (or
#   brew's sandbox refusing writes under ~/.claude or ~/.codex) never fails `brew install`:
#   the next harness session start refreshes them anyway (the hook's `installed_by` check).
# - caveats say what to run on a new machine and to restart harness sessions.
# - the install step also installs the man pages the archive carries in man/ (`man axl`);
#   dist would otherwise leave them in pkgshare.
#
# Idempotent: a formula that already has the marker is left alone. A formula that already
# defines post_install or caveats (a future dist) is left alone with a warning, never broken.
# Exits non-zero only when the file is missing or has no closing `end`.
set -eu

formula=${1:?usage: brew-post-install.sh <formula.rb>}
marker='# axle-post-install (scripts/release/brew-post-install.sh)'

[ -f "$formula" ] || { echo "brew-post-install: no such file: $formula" >&2; exit 1; }

if grep -qF "$marker" "$formula"; then
  echo "brew-post-install: $formula already has post_install and caveats"
  exit 0
fi
if grep -Eq '^[[:space:]]*def (post_install|caveats)([[:space:](]|$)' "$formula"; then
  echo "brew-post-install: warning: $formula already defines post_install or caveats; left unchanged" >&2
  exit 0
fi

# The class's closing `end` is the last line that is exactly `end`.
last=$(grep -n '^end[[:space:]]*$' "$formula" | tail -n 1 | cut -d: -f1)
[ -n "$last" ] || { echo "brew-post-install: no closing 'end' in $formula" >&2; exit 1; }

tmp="$formula.tmp.$$"
trap 'rm -f "$tmp"' EXIT
awk -v last="$last" -v marker="$marker" '
  NR == last {
    print ""
    print "  " marker
    print "  def post_install"
    print "    system bin/\"axl\", \"install\", \"--refresh\""
    print "  rescue StandardError => e"
    print "    opoo \"axl install --refresh did not finish (#{e.message}); run it yourself, then restart harness sessions\""
    print "  end"
    print ""
    print "  def caveats"
    print "    <<~EOS"
    print "      Axle refreshes its harness hooks on first run; run `axl install` to set up a new"
    print "      machine, then restart harness sessions."
    print "    EOS"
    print "  end"
  }
  { print }
  /^  def install[[:space:]]*$/ {
    print "    man1.install Dir[\"man/*.1\"]"
  }
' "$formula" >"$tmp"
mv "$tmp" "$formula"
trap - EXIT
echo "brew-post-install: added post_install, caveats and the man pages to $formula"
