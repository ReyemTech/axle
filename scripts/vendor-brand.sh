#!/usr/bin/env bash
# Copy the Axle brand assets from a checkout of the HivePipe branding repo into static/brand/,
# or check the vendored files against their pinned SHA-256 offline.
#
#   scripts/vendor-brand.sh [path/to/branding]   # or set BRAND_REPO
#   scripts/vendor-brand.sh --check
#
# The marks are HivePipe / Reyem Tech property, used with permission and not covered by this
# repo's licence (static/brand/NOTICE.md). Copy them byte for byte: never edit, redraw or
# re-export them here.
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
dest=static/brand
manifest=$dest/vendor.json

# `vendored name` and its path in the branding repo. Axle reuses the HivePipe symbol's
# platform icons for now (BRAND-GUIDE.md "Axle symbol derivatives").
files=(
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

sha256() {
  shasum -a 256 < "$1" | cut -d ' ' -f 1
}

if [[ $check == true ]]; then
  status=0
  for entry in "${files[@]}"; do
    name=${entry%% *}
    expected=$(jq -er --arg name "$name" '.files[$name].sha256 | strings' "$manifest")
    actual=$(sha256 "$dest/$name")
    if [[ $actual != "$expected" ]]; then
      printf '%s/%s: SHA-256 mismatch. Run scripts/vendor-brand.sh.\n' "$dest" "$name" >&2
      status=1
    fi
  done
  exit "$status"
fi

commit=$(git -C "$repo" rev-parse --short=7 HEAD)
if [[ -n $(git -C "$repo" status --porcelain) ]]; then
  printf '%s has uncommitted changes; vendor from a clean commit.\n' "$repo" >&2
  exit 1
fi

# Stage every copy before replacing files in the working tree.
mkdir -p "$dest"
stage=$(mktemp -d "$dest/.vendor.XXXXXX")
trap 'rm -rf -- "$stage"' EXIT
json=$(jq -n --arg commit "$commit" \
  '{source: "https://github.com/HivePipe/branding", commit: $commit, files: {}}')
for entry in "${files[@]}"; do
  name=${entry%% *}
  from=${entry#* }
  if [[ ! -s $repo/$from ]]; then
    printf '%s: missing or empty in %s\n' "$from" "$repo" >&2
    exit 1
  fi
  cp -- "$repo/$from" "$stage/$name"
  json=$(jq --arg name "$name" --arg from "$from" --arg sha256 "$(sha256 "$stage/$name")" \
    '.files[$name] = {from: $from, sha256: $sha256}' <<< "$json")
done
cp -- "$repo/ASSET-LICENSE.md" "$stage/ASSET-LICENSE.md"
printf '%s\n' "$json" > "$stage/vendor.json"

for entry in "${files[@]}"; do
  name=${entry%% *}
  mv -- "$stage/$name" "$dest/$name"
done
mv -- "$stage/vendor.json" "$manifest"
printf 'Vendored %d files from %s@%s. Update the commit and ASSET-LICENSE text in %s/NOTICE.md if they changed:\n' \
  "${#files[@]}" "$repo" "$commit" "$dest"
cat -- "$stage/ASSET-LICENSE.md"
