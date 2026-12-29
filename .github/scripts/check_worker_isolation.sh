#!/usr/bin/env bash
# Each engine includes the same worker. Exercise it once on a fresh native host.
set -euo pipefail

name=worker::isolate::tests::only_inherited_descriptors_survive
log=$(mktemp)
trap 'rm -f "$log"' EXIT
cargo test --locked --release --target "$(rustc --print host-tuple)" -p boubou-whisper --bin boubou-whisper \
  -- --ignored --exact "$name" | tee "$log"
# A renamed or missing test also exits successfully.
grep -Fxq "test $name ... ok" "$log"
