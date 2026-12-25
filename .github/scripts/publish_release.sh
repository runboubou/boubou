#!/usr/bin/env bash
# publish_release.sh FILE...
# Create the GitHub release of $GITHUB_REF_NAME with these files, or complete the draft that an earlier attempt left,
# then make it public. An attached file is never replaced, and a public release gets no new file.
set -euo pipefail

version=${GITHUB_REF_NAME#v}
flags=()
[[ "$version" == *-* ]] && flags+=(--prerelease)
if ! gh release view "$GITHUB_REF_NAME" --repo "$GITHUB_REPOSITORY" > /dev/null 2>&1; then
  sed "s/VERSION/$version/g" packaging/release-notes.md |
    gh release create "$GITHUB_REF_NAME" "$@" --repo "$GITHUB_REPOSITORY" --draft --verify-tag \
      --notes-file - --generate-notes "${flags[@]}"
else
  existing=$(gh release view "$GITHUB_REF_NAME" --repo "$GITHUB_REPOSITORY" --json assets,isDraft)
  for file in "$@"; do
    name=${file##*/}
    digest=$(jq -r --arg name "$name" '.assets[] | select(.name == $name) | .digest' <<< "$existing")
    if [[ -n "$digest" ]]; then
      test "$digest" = "sha256:$(sha256sum "$file" | cut -d' ' -f1)" || {
        echo "::error::The release already holds a different $name. Release a new version instead."
        exit 1
      }
    else
      jq -e .isDraft <<< "$existing" > /dev/null || {
        echo "::error::The release is already public without $name. Release a new version instead."
        exit 1
      }
      gh release upload "$GITHUB_REF_NAME" "$file" --repo "$GITHUB_REPOSITORY"
    fi
  done
fi
gh release edit "$GITHUB_REF_NAME" --repo "$GITHUB_REPOSITORY" --draft=false
