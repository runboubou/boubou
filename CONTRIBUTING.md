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
| Version tag | [Release](.github/workflows/release.yml) checks Quality, the archives and real conversations before publishing |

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
- **Windows.** Setup checks the installed desktop and CLI. The [Windows installer workflow](.github/workflows/windows-installer.yml) builds and verifies signed Setup from a protected version tag.
- **Linux.** Run `./BouBou --setup-check` inside the extracted directory. Inspect `linux-x64.json` for library requirements. Build [deb and rpm packages](desktop/packaging/linux/wrappers.py) from the same directory.

The checks start a temporary API and probe eligible workers without models. Only a signed release offer authorizes installation. See the [command generator](desktop/packaging/commands.py).

## Pull requests

Describe what changed and why, any change to commands, downloads or privacy,
and how you tested it. Say which device checks you ran and which you did not.
Write in English. More conventions are in [AGENTS.md](AGENTS.md).

A [trusted maintainer](.github/scripts/trusted_review_gate.py#L13-L18) must approve the latest commit. Trusted maintainers can merge their own branches in this repository after required checks pass.

## Releases

Merge the version bump in `Cargo.toml`. Once Quality passes on that commit on `main`, push the matching `v<version>` tag. [Release](.github/workflows/release.yml) verifies the tag, builds [CLI archives](packaging/native-archives.md) and tests them with real models. Rerun only failed jobs. Rebuilding the archives invalidates the checks.

Keep standalone archives and checksums out of GitHub Releases until distribution review is complete.

## Privacy

Do not attach recordings, transcripts, raw logs or personal paths to issues or
pull requests. `boubou doctor` output and your hardware and operating system
versions are usually enough.
