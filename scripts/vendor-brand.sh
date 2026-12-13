#!/usr/bin/env bash
# Copy the Axle brand assets from a checkout of the HivePipe branding repo into static/brand/
# (served by the web UI) and docs/assets/ (README, docs and the Helm chart icon), or check the
# vendored files against their pinned SHA-256 offline.
#
#   scripts/vendor-brand.sh [path/to/branding]   # or set BRAND_REPO
#   scripts/vendor-brand.sh --check
#
# The marks are HivePipe / Reyem Tech property, used with permission and not covered by this
# repo's licence (static/brand/NOTICE.md, docs/assets/NOTICE.md). Copy them byte for byte:
# never edit, redraw or re-export them here. The one generated file, the Helm chart icon, is
# the vendored Axle icon PNG flattened onto a white square (needs python3 with Pillow).
set -euo pipefail

usage() {
  printf 'Usage: %s [--check | BRANDING_REPO]   (or set BRAND_REPO)\n' "$0" >&2
  exit 2
}

check=false
repo=${BRAND_REPO:-}
if [[ $# == 1 && $1 == --check ]]; then
  check=true
elif [[ $# == 1 ]]; then
  repo=$1
elif [[ $# != 0 ]]; then
  usage
fi
if [[ $check == false ]]; then
  [[ -n $repo ]] || usage
  repo=$(cd -- "$repo" && pwd)
fi

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."

# `vendored name` and its path in the branding repo. Axle reuses the HivePipe symbol's
# platform icons for now (BRAND-GUIDE.md "Axle symbol derivatives").
brand_files=(
  "axle-icon-color.svg derivatives/axle/axle-icon-color.svg"
  "axle-icon-reversed.svg derivatives/axle/axle-icon-reversed.svg"
  "favicon.svg assets/app-icons/favicons/favicon.svg"
  "favicon.ico assets/app-icons/favicons/favicon.ico"
  "favicon-32.png assets/app-icons/favicons/favicon-32.png"
  "apple-touch-icon.png assets/app-icons/apple/apple-touch-icon.png"
  "pwa-192.png assets/app-icons/pwa/hivepipe-pwa-192.png"
  "pwa-512.png assets/app-icons/pwa/hivepipe-pwa-512.png"
  "pwa-maskable-512.png assets/app-icons/pwa/hivepipe-pwa-maskable-512.png"
  "reyem-tech-official-light.svg assets/source/reference/reyem-tech-official-light.svg"
  "reyem-tech-official-dark.svg assets/source/reference/reyem-tech-official-dark.svg"
)
docs_files=(
  "axle-horizontal-color.svg derivatives/axle/axle-horizontal-color.svg"
  "axle-horizontal-reversed.svg derivatives/axle/axle-horizontal-reversed.svg"
  "axle-horizontal-color-1024.png derivatives/axle/1024/axle-horizontal-color-1024.png"
  "axle-horizontal-reversed-1024.png derivatives/axle/1024/axle-horizontal-reversed-1024.png"
  "axle-icon-color-512.png derivatives/axle/512/axle-icon-color-512.png"
  # Kept for chart versions already published, whose Chart.yaml icon is this path on main:
  # the new Axle icon under the old name, so Artifact Hub shows it instead of a 404. Nothing
  # current references it; the chart uses axle-icon-opaque-512.png.
  "axle-logo.svg derivatives/axle/axle-icon-color.svg"
)
# Artifact Hub shows the chart icon on light and dark pages, so it needs an opaque background:
# `generated name` and the vendored docs/assets file it is flattened from.
docs_generated=(
  "axle-icon-opaque-512.png axle-icon-color-512.png"
)

sha256() {
  shasum -a 256 < "$1" | cut -d ' ' -f 1
}

# check_set DEST NAME...
check_set() {
  local dest=$1 manifest=$1/vendor.json status=0 name expected actual
  shift
  for name in "$@"; do
    # `check_set … || status=1` suspends errexit in here, so test each step explicitly.
    if ! expected=$(jq -er --arg name "$name" '.files[$name].sha256 | strings' "$manifest"); then
      printf '%s: no pinned SHA-256 for %s. Run scripts/vendor-brand.sh.\n' "$manifest" "$name" >&2
      status=1
      continue
    fi
    if [[ ! -f $dest/$name ]]; then
      printf '%s/%s: missing. Run scripts/vendor-brand.sh.\n' "$dest" "$name" >&2
      status=1
      continue
    fi
    actual=$(sha256 "$dest/$name")
    if [[ $actual != "$expected" ]]; then
      printf '%s/%s: SHA-256 mismatch. Run scripts/vendor-brand.sh.\n' "$dest" "$name" >&2
      status=1
    fi
  done
  return "$status"
}

# The vendored names of each set (Bash 3.2 has no mapfile).
brand_names=()
for entry in "${brand_files[@]}"; do brand_names+=("${entry%% *}"); done
docs_names=()
for entry in "${docs_files[@]}" "${docs_generated[@]}"; do docs_names+=("${entry%% *}"); done

if [[ $check == true ]]; then
  status=0
  check_set static/brand "${brand_names[@]}" || status=1
  check_set docs/assets "${docs_names[@]}" || status=1
  exit "$status"
fi

commit=$(git -C "$repo" rev-parse --short=7 HEAD)
if [[ -n $(git -C "$repo" status --porcelain) ]]; then
  printf '%s has uncommitted changes; vendor from a clean commit.\n' "$repo" >&2
  exit 1
fi

# Stage every copy before replacing files in the working tree.
mkdir -p static/brand docs/assets
brand_stage=$(mktemp -d static/brand/.vendor.XXXXXX)
docs_stage=$(mktemp -d docs/assets/.vendor.XXXXXX)
trap 'rm -rf -- "$brand_stage" "$docs_stage"' EXIT

# stage_set STAGE ENTRY... — copy every file of a set into STAGE and write its manifest there.
stage_set() {
  local stage=$1 json entry name from
  shift
  json=$(jq -n --arg commit "$commit" \
    '{source: "https://github.com/HivePipe/branding", commit: $commit, files: {}}')
  for entry in "$@"; do
    name=${entry%% *}
    from=${entry#* }
    if [[ ! -s $repo/$from ]]; then
      printf '%s: missing or empty in %s\n' "$from" "$repo" >&2
      return 1
    fi
    cp -- "$repo/$from" "$stage/$name"
    json=$(jq --arg name "$name" --arg from "$from" --arg sha256 "$(sha256 "$stage/$name")" \
      '.files[$name] = {from: $from, sha256: $sha256}' <<< "$json")
  done
  printf '%s\n' "$json" > "$stage/vendor.json"
}

stage_set "$brand_stage" "${brand_files[@]}"
stage_set "$docs_stage" "${docs_files[@]}"

for entry in "${docs_generated[@]}"; do
  name=${entry%% *}
  from=${entry#* }
  python3 -I - "$docs_stage/$from" "$docs_stage/$name" <<'PY'
import sys
from PIL import Image
src = Image.open(sys.argv[1]).convert("RGBA")
square = Image.new("RGBA", src.size, (255, 255, 255, 255))
square.alpha_composite(src)
square.convert("RGB").save(sys.argv[2], optimize=True)
PY
  json=$(jq --arg name "$name" --arg from "$(jq -r --arg f "$from" '.files[$f].from' "$docs_stage/vendor.json")" \
    --arg sha256 "$(sha256 "$docs_stage/$name")" \
    '.files[$name] = {from: $from, generated: "flattened onto #FFFFFF", sha256: $sha256}' \
    "$docs_stage/vendor.json")
  printf '%s\n' "$json" > "$docs_stage/vendor.json"
done

cp -- "$repo/ASSET-LICENSE.md" "$brand_stage/ASSET-LICENSE.md"

# move_set STAGE DEST NAME... — replace the working tree files only after every set staged.
move_set() {
  local stage=$1 dest=$2 name
  shift 2
  for name in "$@"; do
    mv -- "$stage/$name" "$dest/$name"
  done
  mv -- "$stage/vendor.json" "$dest/vendor.json"
}
move_set "$brand_stage" static/brand "${brand_names[@]}"
move_set "$docs_stage" docs/assets "${docs_names[@]}"

printf 'Vendored %d files from %s@%s. Update the commit and ASSET-LICENSE text in static/brand/NOTICE.md and docs/assets/NOTICE.md if they changed:\n' \
  "$((${#brand_names[@]} + ${#docs_names[@]}))" "$repo" "$commit"
cat -- "$brand_stage/ASSET-LICENSE.md"
