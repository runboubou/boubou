#!/usr/bin/env bash
set -euo pipefail

version=$(python3 -c 'import tomllib; print(tomllib.load(open("Cargo.toml", "rb"))["workspace"]["package"]["version"])')
python3 -B tests/smoke/smoke_native_cli.py "$1/boubou-$version-darwin-arm64.tar.gz" \
  --archive-sha256 "$2" --offline-cache "$3"
