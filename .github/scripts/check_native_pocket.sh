#!/usr/bin/env bash
set -euo pipefail

version=$(jq -er .version packaging/package.json)
read -r runtime models <<< "$2"
python3 -B packaging/qwen/smoke_native_cli.py "$1/boubou-$version-darwin-arm64.tar.gz" \
  --manifest-sha256 "$runtime" "$models" --offline-cache "$3"
