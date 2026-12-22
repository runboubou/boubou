# Contributing

Thanks for helping. Boubou is small on purpose, so the best contributions are
focused: one bug, one model or one improvement per pull request.

## Before you start

Search the existing issues first. For anything that changes a command, adds a
model or touches the audio path, open an issue and agree on the approach
before writing code. Model requests should link the model card and its
license.

## Development

You need an Apple Silicon Mac, Rust 1.91 or later and the Xcode Command Line
Tools. Run the same checks as CI before you push:

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-targets --all-features
```

Tests cover protocol, download and lifecycle behavior with fakes. On Mac and
Linux, a pull request loads no real model. The team's own Mac speaks and listens with
two voices on the newest commit of `main`, at most every half hour, and gives it
the status `team-mac/voices`. A release checks the same two and every voice whose model
files changed. Run
[qwen-macos.yml](.github/workflows/qwen-macos.yml) by hand to check them all, or
[liquid-macos.yml](.github/workflows/liquid-macos.yml) for the Liquid tests
marked `#[ignore]`. Three ignored tests stay on
a real Mac: `speaker_echo_probe` needs speakers and a microphone, and the long
Liquid conversation and context renewal tests are too slow on hosted runners.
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

Maintainers bump the version in `Cargo.toml` and `packaging/package.json`,
merge, then push a matching `v<version>` tag on `main`. The Release workflow
does the rest. Within a minute it rejects a tag that does not match the version
or is not on `main`. Then it checks the model profiles, publishes the tested
tarballs to npm and waits up to 30 minutes until npm serves each. The Mac and
Linux packages, `boubou-darwin-arm64` and `boubou-linux-x64`, go first: the
`boubou` launcher installs the one for its computer at its own version. If a job fails,
re-run only that job; re-running everything can rebuild a different runner,
which the release refuses.

A release builds a new Qwen runner and attaches it to the GitHub release only
when [the runner's sources changed](packaging/qwen/README.md). Otherwise the
package keeps downloading the runner from the earlier release that published
it, so never delete a release or its runner.

## Privacy

Do not attach recordings, transcripts, raw logs or personal paths to issues or
pull requests. `boubou doctor` output and your Mac model, memory and macOS
version are usually enough.
