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

Team machines check `main` and pull requests from
[trusted maintainers](.github/scripts/trusted_review_gate.py#L13-L18) in this
repository. They run Quality, native archive checks and Windows Clippy and
tests. GitHub covers other contributions and any missing or unsuccessful
team checks. Windows Desktop, Game Link and installer tests need an
interactive session and stay on hosted machines.

Pull request CI checks the protocol, downloads and worker lifecycle without
loading models. Exercise the changed bindings on real hardware before handoff.

- **After a merge**, the team's own Mac tests both Whisper models with Pocket TTS on
  the newest commit of `main`, at most every half hour. It also stops replies
  while they play. The commit gets the status `team-mac/voices`. A change to
  Windows speech also runs
  [qwen-windows.yml](.github/workflows/qwen-windows.yml) with real models.
- **Before a release**, the hosted Mac verifies the archive and tries both
  recognizers in Realtime. If a conversation exceeds its memory, the same
  commit must have passed both conversations on the team's Mac. The
  candidate evidence records which machine verified the conversations.
  Other failures still stop the check.
- **By hand**, [qwen-macos.yml](.github/workflows/qwen-macos.yml) also checks
  standalone speech and transcription. After changing how Windows plays or stops replies,
  start [windows-sound.yml](.github/workflows/windows-sound.yml) on your branch
  with `gh workflow run windows-sound.yml --ref <branch>`. It listens to a
  virtual output.
  [mac-updates.yml](.github/workflows/mac-updates.yml) shows how Sparkle
  updates a tiny test app on a Mac. BouBou does not use Sparkle yet.

Changes to echo handling, audio, models or interruption still need a short test
on a real Mac.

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
