#!/usr/bin/env bash
# Build this commit's Mac archive and check it. A pull request loads no model. After the merge, the team's Mac
# also stops spoken replies with each native recognizer.
#
#   check_mac_packages.sh build WORK    build and unpack the archive; needs the network
#   check_mac_packages.sh check WORK    everything that needs no model, offline
#   check_mac_packages.sh voices WORK   pull the models, then speak, listen and stop replies offline
#
# A run on main caches the voice editor and model manifest under a key made from their sources.
#
#   check_mac_packages.sh keep WORK     copy them from WORK/qwen to WORK/kept
#   check_mac_packages.sh key           print that name
set -euo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd -P)
cd "$root"
key() {
  (cd engines && shasum -a 256 build_runner.py requirements-macos.lock \
    lock_models.py model-sources.json catalog.json) | shasum -a 256 | cut -c 1-64
}
[ "$1" != key ] || { key; exit; }

mkdir -p "$2"
work=$(cd "$2" && pwd -P)
version=$(python3 -c 'import tomllib; print(tomllib.load(open("Cargo.toml", "rb"))["workspace"]["package"]["version"])')
dist="target/dist/$(git rev-parse HEAD | cut -c 1-7)"
archive="$dist/boubou-$version-darwin-arm64.tar.gz"
cli="$work/cli/boubou"
bundle="$work/cli/qwen"
llm=Qwen3.5-4B-Q4_K_M
tts=pocket-tts:english_2026-10
export BOUBOU_HOME="$work/native-cache"

# Run commands side by side, each with its name before its output. Fails if one failed.
together() {
  local names=() pids=() i status=0
  for i in "$@"; do
    # Line by line, so that the log of a command that hangs says why. In other locales sed stops at a stray byte.
    { "$i" 2>&1 | LC_ALL=C sed -l "s/^/$i: /"; } &
    names+=("$i") pids+=($!)
  done
  for i in "${!pids[@]}"; do
    wait "${pids[$i]}" || { status=1; echo "::error::${names[$i]} failed"; }
  done
  return "$status"
}

keep() {
  mkdir -p "$work/kept/$(key)"
  cp -c "$work"/qwen/{runner.tar.gz,runtime.json,models.json} "$work/kept/$(key)/"
}

runner() {
  [ -f "$work/qwen/models.json" ] || python3 -B engines/lock_models.py "$work/qwen/models.json"
  # The archive leaves out the runner. The Release workflow uploads a new one to this address.
  python3 -B engines/build_runner.py "$work/qwen" \
    --url "https://github.com/runboubou/boubou/releases/download/v$version/boubou-qwen-runner-$version-darwin-arm64.tar.gz"
}
binary() {
  cargo fetch --locked
  python3 -B -c 'import runpy; runpy.run_path("packaging/build-macos.py")["build_macos"]("boubou")'
}

# Most tests here say nothing when they fail.
explain() { trap 'echo "::error::failed: $BASH_COMMAND"' ERR; }

build() {
  [ ! -e "$dist" ] || { echo "The archive of this commit exists already: $root/$dist"; exit 1; }
  explain
  local kept
  kept="$work/kept/$(key)"
  mkdir "$work/qwen"
  [ ! -d "$kept" ] || cp -c "$kept"/* "$work/qwen/"
  together runner binary
  python3 -B packaging/build-macos.py --qwen "$work/qwen"
  smoke "$archive" --prepare-for-inference "$work/cli" "$work/qwen/runner.tar.gz"
  # Only the voice editor needs this interpreter. Keep it outside the service cache.
  mkdir "$work/editor"
  tar -xzf "$work/qwen/runner.tar.gz" -C "$work/editor"
  (cd engines && python3 -B -c 'import json, sys; from pathlib import Path; from build_runner import tree_digest
sys.exit(tree_digest(Path(sys.argv[1])) != json.load(open(sys.argv[2]))["tree_sha256"])' \
    "$work/editor" "$bundle/runtime.json")
}

voices() {
  local models=("$tts" whisper-base whisper-large-v3-turbo)
  pull_models "${models[@]}"
  inference "${models[@]}"
  bash .github/scripts/check_native_pocket.sh "$root/$dist" "$(locks)" "$BOUBOU_HOME"
}

pull_models() {
  explain
  # The external WebSocket test client reads this pure Python wheel directly.
  curl -fsSL --retry 5 --retry-all-errors --connect-timeout 10 --max-time 40 -o "$work/websockets.whl" \
    https://files.pythonhosted.org/packages/eb/27/9db924cb0dbf22eade78d98fbae77790f9bf6bc729e6ab29aef9d68e4156/websockets-17.4-py3-none-any.whl
  # Each subsequent pull must leave already verified files intact.
  pull "$llm"
  model_files > "$work/before"
  for id in "$@"; do
    pull "$id"
  done
  model_files > "$work/after"
  test -z "$(LC_ALL=C comm -23 "$work/before" "$work/after")"
}

inference() {
  explain
  echo "c6bd2c9781915592b209160d0f017d4c7c82ad53075e6b0c24d2a89299e7f9e9  $work/websockets.whl" | shasum -a 256 -c -
  for id in "$llm" "$@"; do
    "$cli" pull "$id" --offline
    "$cli" doctor "$id"
  done
  for id in "$@"; do
    [ "$id" != "$tts" ] || continue
    PYTHONPATH="$work/websockets.whl" python3 -B -S engines/smoke_stopped_reply.py "$cli" "$id" "$llm" "$tts" || {
      # Only the hosted job can require a separate hardware receipt.
      if [ "$?" -ne 75 ] || [ -z "${CAPACITY_REPORT:-}" ]; then return 1; fi
      echo "team=true" >> "$CAPACITY_REPORT"
    }
  done
  test ! -e "$BOUBOU_HOME/qwen/runtimes"
}
# Downloads resume from the partial file, so a dropped connection only costs a retry.
pull() {
  for attempt in 1 2 3; do
    "$cli" pull "$1" && return
    sleep $((attempt * 30))
  done
  return 1
}
model_files() {
  find "$BOUBOU_HOME/qwen/hub" -type f -exec stat -f '%i %m %N' {} + | LC_ALL=C sort
}

locks() { (cd "$work/qwen" && shasum -a 256 runtime.json models.json | cut -c 1-64 | paste -sd ' ' -); }
imports() { python3 -B engines/build_runner.py --check "$work/editor"; }
smoke() {
  local locks
  read -r -a locks <<< "$(locks)"
  python3 -B engines/smoke_native_cli.py "$@" --manifest-sha256 "${locks[@]}"
}
native() { smoke "$work/$archive"; }

check() {
  # The archive must not need the folder that built it.
  mv target "$work/"
  trap 'mv "$work/target" "$root/"' EXIT
  sw_vers -productVersion
  sysctl hw.model hw.memsize
  together imports native
}

"$1" "${@:3}"
