#!/usr/bin/env bash
# check_release_notes.sh darwin-arm64|linux-x64 VERSION DIR
# Install the archive in DIR with the commands of packaging/native-archives.md. Only the download address is replaced.
# A Mac does it once more with the mark of a browser download, and reports what macOS makes of the marked program.
set -euo pipefail

platform=$1 version=$2 archives=$(cd "$3" && pwd)
notes="$PWD/packaging/native-archives.md"
folder="boubou-$version-$platform"
case "$platform" in
  darwin-arm64) title='### Mac with Apple silicon' ;;
  linux-x64) title='### Linux on x86-64' ;;
esac
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# The commands of the platform's first, second or third block.
block() {
  awk -v title="$title" -v number="$1" '
    /^#/ { here = ($0 == title); count = 0 }
    /^```$/ { inside = 0 }
    inside
    /^```sh$/ && here { inside = (++count == number) }
  ' "$notes" | sed -e "s#https://github.com/runboubou/boubou/releases/download/vVERSION/#file://$archives/#" \
    -e "s/VERSION/$version/g" | grep .
}

install=$(block 1)
start=$(block 2)
starts() { test "$(bash -c "$start")" = "boubou $version"; }

mkdir "$work/curl"
cd "$work/curl"
bash -c "$install"
starts
echo "The commands for $platform install and start $version"
[ "$platform" = darwin-arm64 ] || exit 0

unmark=$(block 3)
mkdir "$work/browser"
cd "$work/browser"
cp "$archives/$folder.tar.gz" "$archives/$folder.tar.gz.sha256" .
xattr -w com.apple.quarantine "0081;$(printf %x "$(date +%s)");Safari;$(uuidgen)" "$folder.tar.gz"
bash -c "$(grep -v '^curl ' <<< "$install")"
# Unpacking passes the mark on. Without it the rest would prove nothing.
xattr -p com.apple.quarantine "$folder/boubou"

# This only reports, because a hosted Mac has nobody to answer a dialog and may have other settings.
"$folder/boubou" --version > "$work/marked.log" 2>&1 & pid=$!
for _ in {1..30}; do
  kill -0 "$pid" 2> /dev/null || break
  sleep 1
done
if kill -9 "$pid" 2> /dev/null; then
  result='did not start within 30 seconds'
elif wait "$pid"; then
  result='started'
else
  result="was stopped with exit status $?"
fi
{
  echo "### The Mac program with the mark of a browser download"
  echo "- macOS $(sw_vers -productVersion), Gatekeeper: $(spctl --status 2>&1 || true)"
  echo "- Gatekeeper's verdict: $(spctl --assess --type execute --verbose=4 "$folder/boubou" 2>&1 | paste -sd ' ' - || true)"
  echo "- Before the mark was removed, the program $result."
} | tee -a "${GITHUB_STEP_SUMMARY:-/dev/null}"

bash -c "$unmark"
if xattr -r "$folder" | grep com.apple.quarantine; then
  exit 1
fi
starts
echo "- After the command in the release notes, it started." | tee -a "${GITHUB_STEP_SUMMARY:-/dev/null}"
