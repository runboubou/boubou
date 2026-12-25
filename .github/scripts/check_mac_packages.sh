#!/usr/bin/env bash
# Build this commit's Mac packages and check them. A pull request loads no model. After the merge, the team's Mac
# also loads two voices and stops their replies.
#
#   check_mac_packages.sh build WORK    build and install the packages; needs the network
#   check_mac_packages.sh check WORK    everything that needs no model, offline
#   check_mac_packages.sh voices WORK   pull two voices, then speak, listen and stop replies with them offline
#
# Building the runner and listing the model files takes three minutes, and few pull requests change what
# goes into them. A run on main keeps both for later runs, under a name made from their sources:
#
#   check_mac_packages.sh keep WORK     copy them from WORK/qwen to WORK/kept
#   check_mac_packages.sh key           print that name
set -euo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd -P)
cd "$root"
key() {
  (cd packaging/qwen && shasum -a 256 build_runner.py bundle_data.py smoke.py requirements-macos.lock \
    lock_models.py catalog.json runtimes.json) | shasum -a 256 | cut -c 1-64
}
[ "$1" != key ] || { key; exit; }

mkdir -p "$2"
work=$(cd "$2" && pwd -P)
version=$(jq -er .version packaging/package.json)
dist="target/dist/$(git rev-parse HEAD | cut -c 1-7)"
modules="$work/npm/node_modules"
cli="$modules/.bin/boubou"
bundle="$modules/boubou-darwin-arm64/qwen"
profiles=(qwen3-tts:0.6b-customvoice pocket-tts:english_2026-10)
export BOUBOU_HOME="$work/cache" BOUBOU_NO_UPDATE_CHECK=1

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
  [ -f "$work/qwen/models.json" ] || python3 -B packaging/qwen/lock_models.py "$work/qwen/models.json"
  # npm cannot carry the runner. The Release workflow uploads a new one to this address.
  python3 -B packaging/qwen/build_runner.py "$work/qwen" \
    --url "https://github.com/runboubou/boubou/releases/download/v$version/boubou-qwen-runner-$version-darwin-arm64.tar.gz"
}
binary() {
  cargo fetch --locked
  cargo build --locked --release --bin boubou
}

# Most tests here say nothing when they fail.
explain() { trap 'echo "::error::failed: $BASH_COMMAND"' ERR; }

build() {
  [ ! -e "$dist" ] || { echo "The packages of this commit exist already: $root/$dist"; exit 1; }
  explain
  local kept
  kept="$work/kept/$(key)"
  mkdir "$work/qwen"
  [ ! -d "$kept" ] || cp -c "$kept"/* "$work/qwen/"
  together runner binary
  python3 -B packaging/build-macos.py --format both --qwen "$work/qwen"

  # Before publishing, the Mac package comes from its tarball, not the registry.
  npm install --prefix "$work/npm" --no-audit --no-fund --ignore-scripts \
    "$root/$dist/boubou-$version.tgz" "$root/$dist/boubou-darwin-arm64-$version.tgz"
  test "$("$cli" --version)" = "boubou $version"
  "$cli" run --help
  "$cli" list | LC_ALL=C sort > "$work/list"
  grep -Fx LFM3-Audio-2B "$work/list"
  # It offers every voice in the catalog.
  jq -r '.profiles[]' packaging/qwen/catalog.json | LC_ALL=C sort | LC_ALL=C comm -23 - "$work/list" > "$work/missing"
  cat "$work/missing"
  test ! -s "$work/missing"

  # The runner as `pull` installs it. A copy that is here already must be the same, file for file.
  if ! installed; then
    rm -rf "$(runtime)"
    mkdir -p "$(runtime)/installed"
    tar -xzf "$work/qwen/runner.tar.gz" -C "$(runtime)/installed"
    installed || { echo "::error::The runner does not match its manifest"; exit 1; }
  fi
}

voices() {
  explain
  # Here `pull` installs the runner itself, from the archive.
  rm -rf "$(runtime)"
  mkdir -p "$(runtime)"
  cp -c "$work/qwen/runner.tar.gz" "$(runtime)/"
  # Later pulls must reuse, never rewrite, files the first profile downloaded.
  pull "${profiles[0]}"
  model_files > "$work/before"
  for id in "${profiles[@]:1}"; do
    pull "$id"
  done
  model_files > "$work/after"
  test -z "$(LC_ALL=C comm -23 "$work/before" "$work/after")"

  local status=0
  for id in "${profiles[@]}"; do
    "$cli" pull "$id" --offline || { status=1; continue; }
    python "$root/packaging/qwen/smoke.py" "$id" "$BOUBOU_HOME/qwen" "$bundle/models.json" || status=1
    python "$root/packaging/qwen/smoke_stopped_reply.py" "$cli" "$id" || status=1
    "$cli" doctor "$id" || status=1
  done
  bash .github/scripts/check_native_pocket.sh "$root/$dist/native" "$(locks)" "$BOUBOU_HOME" || status=1
  return "$status"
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
runtime() { echo "$BOUBOU_HOME/qwen/runtimes/$(jq -er .sha256 "$bundle/runtime.json")"; }
installed() {
  (cd packaging/qwen && python3 -B -c 'import json, sys; from pathlib import Path; from build_runner import tree_digest
sys.exit(tree_digest(Path(sys.argv[1])) != json.load(open(sys.argv[2]))["tree_sha256"])' \
    "$(runtime)/installed" "$bundle/runtime.json")
}
python() { (cd "$work" && "$(runtime)/installed/bin/python3" -I -B "$@"); }
imports() { python3 -B packaging/qwen/build_runner.py --check "$(runtime)/installed"; }
actions() { python "$root/packaging/qwen/test_actions.py"; }
routes() { python "$root/packaging/qwen/test_input_routes.py" "$bundle/voice.py"; }
prompts() { python "$root/packaging/qwen/test_prompt_cache.py" "$bundle/voice.py"; }
speech() { python "$root/packaging/qwen/test_speech.py" "$bundle/mac.py"; }
native() {
  local locks
  read -r -a locks <<< "$(locks)"
  python3 -B packaging/qwen/smoke_native_cli.py "$work/$dist/native/boubou-$version-darwin-arm64.tar.gz" \
    --manifest-sha256 "${locks[@]}"
}

check() {
  # The packages must not need the folder that built them.
  mv target "$work/"
  trap 'mv "$work/target" "$root/"' EXIT
  sw_vers -productVersion
  sysctl hw.model hw.memsize
  together imports actions routes prompts speech native
}

"$1"
