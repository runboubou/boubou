#!/usr/bin/env bash
# downloads.sh upload KEY FILE        Put FILE at https://dl.runboubou.com/KEY. A file that is there stays as it is.
# downloads.sh point SYSTEM VERSION   Make VERSION, which is there already, the one that people get for SYSTEM.
# Only jobs in the `downloads` environment have the key for this.
set -euo pipefail

public=https://dl.runboubou.com
case $1 in
  upload)
    key=$2 file=$3
    found=$(aws s3api list-objects-v2 --bucket "$R2_BUCKET" --prefix "$key" --query "Contents[?Key=='$key'].Key" --output text)
    if [[ "$found" != "$key" ]]; then
      aws s3 cp --no-progress --cache-control 'public, max-age=31536000, immutable' "$file" "s3://$R2_BUCKET/$key"
    fi
    curl -fsS --retry 5 "$public/$key" | cmp - "$file" || {
      echo "::error::$public/$key does not return this file. A published file is never replaced: release a new version."
      exit 1
    }
    ;;
  point)
    system=$2 version=$3 channel=stable
    case $system in
      mac) installer=BouBou.dmg ;;
      windows) installer=BouBou-Setup.exe ;;
    esac
    if [[ "$version" == *-* ]]; then channel=beta; fi
    curl -fsSI --retry 5 -o /dev/null "$public/$system/$version/$installer"
    printf '{"version": "%s"}\n' "$version" |
      aws s3 cp --cache-control no-store --content-type application/json - "s3://$R2_BUCKET/$system/$channel.json"
    test "$(curl -fsS --retry 5 "$public/$system/$channel.json" | jq -r .version)" = "$version"
    ;;
esac
echo "$public/${key:-$system/$channel.json}"
