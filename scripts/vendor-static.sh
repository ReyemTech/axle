#!/usr/bin/env bash
# Refresh vendored htmx, its extensions, uPlot (Metrics charts), SortableJS (the Queue view),
# highlight.js (code blocks) and the Manrope heading font from npm, or check the current
# files offline.
set -euo pipefail

check=false
if [[ $# == 1 && $1 == --check ]]; then
  check=true
elif [[ $# != 0 ]]; then
  printf 'Usage: %s [--check]\n' "$0" >&2
  exit 2
fi

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
manifest=static/vendor.json
metadata=$manifest
# Vendored paths under static/, staged until every download succeeded.
staged=()
if [[ $check == false ]]; then
  # Stage every download before replacing files in the working tree.
  stage=$(mktemp -d static/.vendor.XXXXXX)
  trap 'rm -rf -- "$stage"' EXIT
  metadata=$stage/vendor.json
  cp "$manifest" "$metadata"
fi

sha256() {
  shasum -a 256 < "$1" | cut -d ' ' -f 1
}

# vendor_asset PACKAGE MEMBER FILE [MEMBER FILE ...]: each MEMBER of the package's tarball
# (under package/) becomes static/FILE; the manifest records the tarball URL as `source` and
# each file's SHA-256 under `.[PACKAGE].files[FILE]`.
vendor_asset() {
  local package=$1
  shift
  local version vendored_version expected actual member file
  version=$(jq -er --arg package "$package" '.[$package].version | strings' "$metadata")
  if [[ ! $version =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?$ ]]; then
    printf '%s: expected an exact version, got %s\n' "$package" "$version" >&2
    return 1
  fi

  if [[ $check == true ]]; then
    vendored_version=$(jq -er --arg package "$package" '.[$package].vendoredVersion | strings' "$metadata")
    if [[ $version != "$vendored_version" ]]; then
      printf '%s: version %s is pinned but %s is vendored. Run scripts/vendor-static.sh.\n' \
        "$package" "$version" "$vendored_version" >&2
      return 1
    fi
    while (($#)); do
      file=$2
      shift 2
      expected=$(jq -er --arg package "$package" --arg file "$file" \
        '.[$package].files[$file] | strings' "$metadata")
      actual=$(sha256 "static/$file")
      if [[ $actual != "$expected" ]]; then
        printf 'static/%s: SHA-256 mismatch. Run scripts/vendor-static.sh.\n' "$file" >&2
        return 1
      fi
    done
    return
  fi

  # A scoped package's tarball is named after its bare name (@scope/name/-/name-1.0.0.tgz).
  local tarball=$stage/${package//\//_}.tgz
  local source="https://registry.npmjs.org/$package/-/${package##*/}-$version.tgz"
  curl --fail --silent --show-error --location --proto '=https' --retry 3 \
    --output "$tarball" "$source"
  jq --arg package "$package" --arg source "$source" \
    '.[$package] |= (.vendoredVersion = .version | .source = $source | .files = {})' \
    "$metadata" > "$stage/vendor.new.json"
  mv -- "$stage/vendor.new.json" "$metadata"
  while (($#)); do
    member=$1 file=$2
    shift 2
    mkdir -p "$stage/files/$(dirname -- "$file")"
    tar -xOzf "$tarball" "package/$member" > "$stage/files/$file"
    if [[ ! -s $stage/files/$file ]]; then
      printf '%s: package/%s is empty\n' "$package" "$member" >&2
      return 1
    fi
    actual=$(sha256 "$stage/files/$file")
    jq --arg package "$package" --arg file "$file" --arg sha256 "$actual" \
      '.[$package].files[$file] = $sha256' "$metadata" > "$stage/vendor.new.json"
    mv -- "$stage/vendor.new.json" "$metadata"
    staged+=("$file")
  done
}

vendor_asset htmx.org dist/htmx.min.js htmx.min.js
vendor_asset htmx-ext-sse dist/sse.js htmx-ext-sse.js
vendor_asset htmx-ext-preload dist/preload.js htmx-ext-preload.js
# uPlot (MIT, static/uplot.LICENSE): the Metrics page's charts, drawn by static/charts.js.
vendor_asset uplot \
  dist/uPlot.iife.min.js uplot.min.js \
  dist/uPlot.min.css uplot.min.css \
  LICENSE uplot.LICENSE
# SortableJS (MIT, static/sortable.LICENSE): drag to reorder in the board's Queue view,
# driven by static/queue.js.
vendor_asset sortablejs \
  Sortable.min.js sortable.min.js \
  LICENSE sortable.LICENSE
# highlight.js (BSD-3-Clause, static/highlight.LICENSE), its common-languages build: syntax
# colours for code blocks in rendered markdown, applied by static/code.js.
vendor_asset @highlightjs/cdn-assets \
  highlight.min.js highlight.min.js \
  LICENSE highlight.LICENSE
# Manrope (SIL OFL 1.1), the Latin subset of the variable font: headings only (DESIGN.md).
vendor_asset @fontsource-variable/manrope \
  files/manrope-latin-wght-normal.woff2 fonts/manrope-latin.woff2 \
  LICENSE fonts/OFL.txt

if [[ $check == false ]]; then
  for file in "${staged[@]}"; do
    mkdir -p "static/$(dirname -- "$file")"
    mv -- "$stage/files/$file" "static/$file"
  done
  mv -- "$metadata" "$manifest"
fi
