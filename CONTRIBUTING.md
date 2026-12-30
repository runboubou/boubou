# Contributing

Thanks for helping. Boubou is small on purpose, so the best contributions are
focused: one bug, one model or one improvement per pull request.

## Before you start

Search the existing issues first. For anything that changes a command, adds a
model or touches the audio path, open an issue and agree on the approach
before writing code. Model requests should link the model card and its
license.

## Development

Use stable Rust (minimum 1.91), CMake, Clang and the C++ toolchain for your platform.
See the [worker build instructions](engines/README.md#build-the-workers) for details.

- **Mac** with Apple silicon, macOS 15 or later, the Xcode Command Line Tools
- **Linux** on x86-64 with `libasound2-dev`, `libssl-dev` and `pkg-config` on Ubuntu
- **Windows** on x64 with the [Windows build tools](engines/README.md#windows)

Each one compiles only its own parts, so CI may find a problem that your
computer does not show. Run the same checks as CI before you push:

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-targets --all-features
python3 -B -m unittest discover -s tests
```

The Python tests in `tests/unit/` check the scripts in `tests/smoke/` without loading models.

## Which checks run

Pull requests use fixtures without downloading models. Exercise changed bindings on real
hardware before handoff. Audio, model and interruption changes still need a
short test on a real Mac.

| When | Checks |
| --- | --- |
| Every PR | [Quality](.github/workflows/quality.yml) and [review policy](.github/workflows/trusted-review-gate.yml) |
| Relevant PR changes | [CLI archives](.github/workflows/packages.yml), [Windows host, Desktop and Setup](.github/workflows/windows-host.yml), [worker isolation](.github/workflows/worker-isolation.yml) on fresh Mac and Linux hosts |
| Archive verification or install instructions change | [Native CLI acceptance](.github/workflows/native-cli.yml) assembles both archives, relocates them and tests the documented commands |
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

## Pull requests

Describe what changed and why, any change to commands, downloads or privacy,
and how you tested it. Say which device checks you ran and which you did not.
Write in English. More conventions are in [AGENTS.md](AGENTS.md).

A [trusted BouBou maintainer](.github/scripts/trusted_review_gate.py#L13-L18)
must approve your latest commit after each push. Trusted maintainers can merge
their own pull requests without another approval when the branch is in this
repository. Required checks still apply.

## Releases

Maintainers bump the version in `Cargo.toml`, merge and wait for Quality to
pass on that commit on `main`. Then they push a matching `v<version>` tag.
Release checks the tag, commit and Quality result before it builds the
[command-line archives](packaging/native-archives.md), checks them
with the model checks for each platform and creates the GitHub release. If a job fails, re-run
only that job. Re-running everything builds different archives, which the
release refuses.

The archives and their checksums stay out of GitHub Releases until the
distribution review is complete.

## Privacy

Do not attach recordings, transcripts, raw logs or personal paths to issues or
pull requests. `boubou doctor` output and your hardware and operating system
versions are usually enough.
