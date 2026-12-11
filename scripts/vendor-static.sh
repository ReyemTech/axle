#!/usr/bin/env bash
# Refresh vendored htmx and its extensions from npm, or check the current files offline.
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
if [[ $check == false ]]; then
  # Stage both downloads before replacing files in the working tree.
  stage=$(mktemp -d static/.vendor.XXXXXX)
  trap 'rm -rf -- "$stage"' EXIT
  metadata=$stage/vendor.json
  cp "$manifest" "$metadata"
fi

sha256() {
  shasum -a 256 < "$1" | cut -d ' ' -f 1
}

vendor_asset() {
  local package=$1 member=$2 file=$3
  local version vendored_version expected actual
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
    expected=$(jq -er --arg package "$package" '.[$package].sha256 | strings' "$metadata")
    actual=$(sha256 "static/$file")
    if [[ $actual != "$expected" ]]; then
      printf 'static/%s: SHA-256 mismatch. Run scripts/vendor-static.sh.\n' "$file" >&2
      return 1
    fi
    return
  fi

  curl --fail --silent --show-error --location --proto '=https' --retry 3 \
    --output "$stage/$package.tgz" "https://registry.npmjs.org/$package/-/$package-$version.tgz"
  tar -xOzf "$stage/$package.tgz" "package/$member" > "$stage/$file"
  if [[ ! -s $stage/$file ]]; then
    printf '%s: package/%s is empty\n' "$package" "$member" >&2
    return 1
  fi
  actual=$(sha256 "$stage/$file")
  jq --arg package "$package" --arg sha256 "$actual" \
    '.[$package] |= (.vendoredVersion = .version | .sha256 = $sha256)' \
    "$metadata" > "$stage/vendor.new.json"
  mv -- "$stage/vendor.new.json" "$metadata"
}

vendor_asset htmx.org dist/htmx.min.js htmx.min.js
vendor_asset htmx-ext-sse dist/sse.js htmx-ext-sse.js
vendor_asset htmx-ext-preload dist/preload.js htmx-ext-preload.js

if [[ $check == false ]]; then
  mv -- "$stage/htmx.min.js" "$stage/htmx-ext-sse.js" static/
  mv -- "$metadata" "$manifest"
fi
