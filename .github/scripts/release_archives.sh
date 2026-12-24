#!/usr/bin/env bash
# release_archives.sh DIR VERSION MAC_SHA256 LINUX_SHA256
# Fail unless DIR holds exactly the two command-line archives and their checksum files, with these digests.
# The digests come from the job that built the archives, not from the files beside them.
set -euo pipefail

cd "$1"
mac="boubou-$2-darwin-arm64.tar.gz" linux="boubou-$2-linux-x64.tar.gz"
diff <(printf '%s\n' "$mac" "$mac.sha256" "$linux" "$linux.sha256") <(LC_ALL=C ls -A)
diff <(printf '%s  %s\n' "$3" "$mac" "$4" "$linux") <(cat "$mac.sha256" "$linux.sha256")
shasum -a 256 -c "$mac.sha256" "$linux.sha256"
