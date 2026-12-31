#!/usr/bin/env bash
# Build this commit's Mac archive and app, then check them. A pull request loads no model. After the merge, the team's Mac
# also stops spoken replies with each native recognizer.
#
#   check_mac_packages.sh build_cli WORK  prepare the CLI for the team's voice checks
#   check_mac_packages.sh build WORK    build the archive and an ad-hoc signed app
#   check_mac_packages.sh check WORK    everything that needs no model, offline
#   check_mac_packages.sh voices WORK   pull the models, then speak, listen and stop replies offline
set -euo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd -P)
cd "$root"
mkdir -p "$2"
work=$(cd "$2" && pwd -P)
version=$(python3 -c 'import tomllib; print(tomllib.load(open("Cargo.toml", "rb"))["workspace"]["package"]["version"])')
dist="target/dist/$(git rev-parse HEAD | cut -c 1-7)"
archive="$dist/boubou-$version-darwin-arm64.tar.gz"
cli="$work/cli/boubou"
llm=Qwen3.5-4B-Q4_K_M
tts=pocket-tts:english_2026-10
export BOUBOU_HOME="$work/native-cache"

# Most tests here say nothing when they fail.
explain() { trap 'echo "::error::failed: $BASH_COMMAND"' ERR; }

build_cli() {
  [ ! -e "$dist" ] || { echo "The archive of this commit exists already: $root/$dist"; exit 1; }
  explain
  cargo fetch --locked
  python3 -B packaging/build-macos.py
  shasum -a 256 "$archive" | cut -c 1-64 > "$work/archive-sha"
  python3 -B tests/smoke/smoke_native_cli.py "$archive" --archive-sha256 "$(cat "$work/archive-sha")" \
    --prepare-for-inference "$work/cli"
}

build() {
  build_cli
  python3 -B desktop/packaging/macos/stage.py "$work/desktop"
  python3 -m venv "$work/dmg"
  "$work/dmg/bin/python" -m pip install --only-binary=:all: --require-hashes -r desktop/packaging/macos/requirements.txt
  "$work/dmg/bin/python" -I -B desktop/packaging/macos/package.py "$work/desktop/BouBou.app" "$work/desktop/image" --ad-hoc
}

voices() {
  local models=("$tts" whisper-base whisper-large-v3-turbo)
  pull_models "${models[@]}"
  inference "${models[@]}"
  bash .github/scripts/check_native_pocket.sh "$root/$dist" "$(cat "$work/archive-sha")" "$BOUBOU_HOME"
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
    PYTHONPATH="$work/websockets.whl" python3 -B -S tests/smoke/smoke_stopped_reply.py "$cli" "$id" "$llm" "$tts" || {
      # Only the hosted job can require a separate hardware receipt.
      if [ "$?" -ne 75 ] || [ -z "${CAPACITY_REPORT:-}" ]; then return 1; fi
      echo "team=true" >> "$CAPACITY_REPORT"
    }
  done
  test ! -e "$BOUBOU_HOME/models/runtimes"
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
  find "$BOUBOU_HOME/models/hub" -type f -exec stat -f '%i %m %N' {} + | LC_ALL=C sort
}

check() {
  # Neither the archive nor the app may need the folder that built it.
  mv target "$work/"
  trap 'mv "$work/target" "$root/"' EXIT
  sw_vers -productVersion
  sysctl hw.model hw.memsize
  python3 -B tests/smoke/smoke_native_cli.py "$work/$archive" --archive-sha256 "$(cat "$work/archive-sha")"
  # Finder metadata in the final image must not invalidate the app signature.
  mkdir "$work/mounted"
  hdiutil attach -quiet -readonly -nobrowse -noautoopen -mountpoint "$work/mounted" \
    "$work/desktop/image/BouBou-local.dmg" </dev/null
  trap 'diskutil eject "$work/mounted" >/dev/null; mv "$work/target" "$root/"' EXIT
  test "$(readlink "$work/mounted/Applications")" = /Applications
  codesign --verify --deep --strict "$work/mounted/BouBou.app"
  python3 -B -m unittest tests.unit.test_install_commands.InstallCommands.test_mac_checks_mounts_and_detaches_the_image
  local programs="$work/mounted/BouBou.app/Contents/MacOS"
  test "$("$programs/boubou-cli" --version)" = "boubou $version"
  "$programs/BouBou" --setup-check
}

"$1" "${@:3}"
