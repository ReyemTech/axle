# shellcheck shell=bash
# load_config: reads config.env next to this file, when there is one.
load_config() {
  local f
  f="$(dirname "${BASH_SOURCE[0]}")/config.env"
  # shellcheck source=/dev/null
  [[ -f $f ]] && . "$f"
  return 0
}
