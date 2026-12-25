# Contributing

Thanks for helping. Boubou is small on purpose, so the best contributions are
focused: one bug, one model or one improvement per pull request.

## Before you start

Search the existing issues first. For anything that changes a command, adds a
model or touches the audio path, open an issue and agree on the approach
before writing code. Model requests should link the model card and its
license.

## Development

You need Rust 1.91 or later and one of these computers. CI builds and tests on
all three:

- **Mac** with Apple silicon and the Xcode Command Line Tools
- **Linux** on x86-64 with the ALSA headers, `libasound2-dev` on Ubuntu
- **Windows** on x64 with the Visual Studio C++ build tools

Each one compiles only its own parts, so CI may find a problem that your
computer does not show. Run the same checks as CI before you push:

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-targets --all-features
```

Tests cover protocol, download and lifecycle behavior with fakes. A pull
request loads no real model. Those run later:

- **After a merge**, the team's own Mac speaks and listens with two voices on
  the newest commit of `main`, at most every half hour. It also stops replies
  while they play. The commit gets the status `team-mac/voices`. A change to
  Windows speech also runs
  [qwen-windows.yml](.github/workflows/qwen-windows.yml) with real models.
- **Before a release**, every listed voice runs.
- **By hand**, [qwen-macos.yml](.github/workflows/qwen-macos.yml) checks all
  voices and [liquid-macos.yml](.github/workflows/liquid-macos.yml) runs the
  Liquid tests marked `#[ignore]`. A release runs the Liquid tests too when
  their code changed. After a change to how Windows plays or stops replies,
  start [windows-sound.yml](.github/workflows/windows-sound.yml) on your branch
  with `gh workflow run windows-sound.yml --ref <branch>`. It listens to a
  virtual output.
  [mac-updates.yml](.github/workflows/mac-updates.yml) shows how Sparkle
  updates a tiny test app on a Mac. BouBou does not use Sparkle yet.

Three ignored tests stay on a real Mac: `speaker_echo_probe` needs speakers and
a microphone, and the long Liquid conversation and context renewal tests are too
slow on hosted runners.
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

Maintainers bump the version in `Cargo.toml`, merge, then push a matching
`v<version>` tag on `main`. The Release workflow does the rest. Within a minute
it rejects a tag that does not match the version or is not on `main`. Then it
builds the [command-line archives](packaging/native-archives.md), checks them
with every listed voice and creates the GitHub release. If a job fails, re-run
only that job. Re-running everything builds different archives, which the
release refuses.

The archives and their checksums stay unpublished until the distribution review
is complete.

Everything that people download is at `https://dl.runboubou.com`:

| Address | Content |
| --- | --- |
| `mac/<version>/BouBou.dmg`, `windows/<version>/BouBou-Setup.exe` | Installers |
| `mac/stable.json`, `mac/beta.json` and the same for `windows` | The current version |
| `runners/<SHA-256>.tar.gz` | [Voice runners](packaging/qwen/README.md), for Windows with a `.json` index |
| `models/<SHA-256>` | Models, except those for noncommercial use only, which come from their authors |

Only workflows upload there, with [downloads.sh](.github/scripts/downloads.sh). Never
replace or delete a file: installed versions still download it. The same holds for the
runners in older GitHub releases. To take a release back, run **Current version** with
the previous version. When you change the model lists, run **Copy models** on your
branch first.

## Privacy

Do not attach recordings, transcripts, raw logs or personal paths to issues or
pull requests. `boubou doctor` output and your Mac model, memory and macOS
version are usually enough.
