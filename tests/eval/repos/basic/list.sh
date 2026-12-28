#!/usr/bin/env bash
# Prints the items in items.txt, one per line.
set -euo pipefail
# shellcheck source=config.sh source-path=SCRIPTDIR
. "$(dirname "$0")/config.sh"
load_config
cat "$(dirname "$0")/${ITEMS_FILE:-items.txt}"
