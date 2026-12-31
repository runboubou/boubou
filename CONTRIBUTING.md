# Contributing

Keep each pull request focused on one change. Check existing issues and agree on command, model or audio changes before coding. Include the model card and license for model requests.

## Development

Follow the [worker build instructions](engines/README.md#build-the-workers) for your platform. On Ubuntu, also install `libasound2-dev`.

Run these checks before pushing.

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-targets --all-features
python3 -B -m unittest discover -s tests
```

## Which checks run

Pull requests use fixtures without downloading models. Exercise changed bindings on real
hardware before handoff. Audio, model and interruption changes still need a
short test on a real Mac.

| When | Checks |
| --- | --- |
| Every PR | [Quality](.github/workflows/quality.yml) and [review policy](.github/workflows/trusted-review-gate.yml) |
| Relevant PR changes | [CLI and desktop packages](.github/workflows/packages.yml), [Windows host, Desktop and Setup](.github/workflows/windows-host.yml), [worker isolation](.github/workflows/worker-isolation.yml) on fresh Mac and Linux hosts |
| Standalone archive verification or instructions change | [Native CLI acceptance](.github/workflows/native-cli.yml) assembles both archives, relocates them and tests the documented commands |
| After a merge | The team Mac checks Realtime on the latest main commit at most once per half hour. [Windows native speech](.github/workflows/windows-native-speech.yml) runs Pocket, Whisper and Parakeet on relevant changes |
| Published stable GitHub Release | [Release](.github/workflows/release.yml) verifies the source, builds the installers and changes the download offer after acceptance |

[Team checks](.github/workflows/team.yml) cover Quality, archive builds and
Windows Clippy and tests for `main` and same-repository PRs from
[trusted maintainers](.github/scripts/trusted_review_gate.py#L13-L18). Only
a pass for the same commit, platform and check replaces a hosted job.
GitHub runs the checks for other contributors and fills any gaps. Worker
isolation and interactive Windows checks stay on hosted runners.

Realtime exercises Whisper Base and Large V3 Turbo with Qwen and Pocket,
including interruption. If a conversation exceeds the hosted Mac's memory,
both conversations must have passed on the team's Mac for the same commit
(`team-mac/voices`). Other failures still stop the release.

### Manual checks

- Use **Native CLI acceptance** for standalone speech, transcription or both.
  Each selection runs with its own cache. Linux can also test a cold Pocket start.
- After changing Windows playback or interruption, run
  `gh workflow run windows-sound.yml --ref <branch>`.
  [Windows sound](.github/workflows/windows-sound.yml) listens to a virtual output.
- [Mac updates](.github/workflows/mac-updates.yml) tests Sparkle with a sample app.
  BouBou does not use Sparkle yet.

### Check an installer

Build the [Mac app](desktop/packaging/macos/stage.py), [Windows Setup](desktop/packaging/windows/release.py) or [Linux archive](desktop/packaging/linux/stage.py) at the workspace version. Distribution builds and Linux staging require `BOUBOU_RELEASE_KEY`, the 32-byte Ed25519 public key in unpadded Base64url. Keep private keys outside the build.

- **Mac.** Install the [disk image dependencies](desktop/packaging/macos/requirements.txt). For local checks, omit the release key and [sign](desktop/packaging/macos/package.py) with `--ad-hoc`. Run `BouBou.app/Contents/MacOS/BouBou --setup-check`. Distribution requires Developer ID and notarization.
- **Windows.** Setup checks the installed desktop and CLI. The [Windows installer workflow](.github/workflows/windows-installer.yml) builds and verifies signed Setup for the published version.
- **Linux.** Run `./BouBou --setup-check` inside the extracted directory. Inspect `linux-x64.json` for library requirements. Build [deb and rpm packages](desktop/packaging/linux/wrappers.py) from the same directory.

The checks start a temporary API and probe eligible workers without models. Only a signed release offer authorizes installation. See the [command generator](desktop/packaging/commands.py).

## Pull requests

Describe what changed and why, any change to commands, downloads or privacy,
and how you tested it. Say which device checks you ran and which you did not.
Write in English. More conventions are in [AGENTS.md](AGENTS.md).

A [trusted maintainer](.github/scripts/trusted_review_gate.py#L13-L18) must approve the latest commit. Trusted maintainers can merge their own branches in this repository after required checks pass.

## Releases

Merge a new `X.Y.Z` workspace version and wait for Quality on that `main` commit. Create its protected `vX.Y.Z` tag and publish a stable GitHub Release with final notes. Publishing the notes starts delivery. The announcement can precede availability. Never attach standalone CLI archives, intermediate builds or checksums to a Release.

### One-time setup

- Protect `main` and the release tags. Restrict `release-build`, `macos-signing` and `windows-signing` to protected version tags. Configure Developer ID and notarization in the [Mac environment](.github/workflows/macos-installer.yml) and Azure OIDC in the [Windows environment](.github/workflows/windows-installer.yml). Only the signing jobs need their respective identities.
- Define `R2_ENDPOINT`, `STAGE_BUCKET` and `DOWNLOAD_BUCKET` as repository variables. Keep staging private. Expire `runs/` and `candidates/` after the rerun window. Retain `versions/` reservations. Keep the last signed `stable.json` recoverable and never delete it. Serve the separate downloads bucket at `dl.runboubou.com` over HTTPS. Preserve bytes, allow reads from `https://runboubou.com` and bypass caching for `stable.json` and misses.
- Restrict `release-authority` and `downloads` to those tags and protected `main`. Limit manual operations to authorized release maintainers. Give each participating environment only its [named secrets](.github/workflows/release.yml). Scope `STAGE_*` to staging. Give the publisher read access there and `DOWNLOAD_*` access for read, list and conditional writes on downloads. Keep `BOUBOU_SIGNING_KEY` (Ed25519 PEM) only in `release-authority`. Pin the corresponding public `BOUBOU_RELEASE_KEY` in the repository and on the site.
- Connect the [platform checks](.github/scripts/release_checks.py) before enabling distribution. For each phase the trusted controller reports `team-{mac,windows,linux}/release/<phase>/<sha256>` statuses on the workflow commit. Read the digest of the exact signed `stable.json` from the publish job name. On renewal, report against the `main` commit that generated the new commands. A missing platform blocks that phase.

### Acceptance and recovery

1. In `private`, route the page and downloads on isolated machines to the candidate at `candidates/<run-id>/<sha256>/`. Use the normal URLs and trust roots. Exercise the graphical and shell routes, applicable Linux wrappers, default voice and changed models on each platform. Verify each Linux download against its signed size and SHA-256 before saving it.
2. In `public`, repeat with the final immutable download URLs and the privately routed candidate record. After both checks the workflow rechecks the source and replaces `stable.json` only if the previous revision still matches.
3. In `live`, verify the real download page, links and copied commands. Verify both signatures against the pinned authority key and require `commands/<sha256>.json` to name that offer. On failure check which record is live before retrying. The switch may already have succeeded.

Rerun only failed jobs. Each producer pins its final files to the tag before handing them off. Changed bytes require a new version. If the channel advanced during a release, rerun the candidate job and its dependents. For a renewal or withdrawal, review the new record and start a fresh workflow with its digest.

Use **Release → Run workflow** on `main` with the current record's SHA-256. Choose `renew` before the 30-day expiry to refresh the offer and its commands without rebuilding. Test the new commands in both rehearsals against the existing public installers. Choose `withdraw` to stop new installations even if the old tag or a test machine is unavailable. Existing installations keep working. Ship a higher version to restore downloads.

Rehearse key changes before use. Pin the new public key on the site and in the new release, set `PREVIOUS_RELEASE_KEY` to verify the previous record, then remove it after promotion. Renewal requires the original signing key. Older installers cannot authorize a release signed only by the new key.

## Privacy

Do not attach recordings, transcripts, raw logs or personal paths to issues or
pull requests. `boubou doctor` output and your hardware and operating system
versions are usually enough.
