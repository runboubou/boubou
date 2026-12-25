#!/usr/bin/env bash
set -euo pipefail

version=$(python3 -c 'import tomllib; print(tomllib.load(open("Cargo.toml", "rb"))["workspace"]["package"]["version"])')
read -r runtime models <<< "$2"
python3 -B engines/smoke_native_cli.py "$1/boubou-$version-darwin-arm64.tar.gz" \
  --manifest-sha256 "$runtime" "$models" --offline-cache "$3"
