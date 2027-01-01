# Contributing

Read the [repository rules](AGENTS.md) and check existing issues before starting.
Agree on command, model or audio changes before coding. Include the model card and license for model requests.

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
| Standalone archive verification changes | [Native CLI acceptance](.github/workflows/native-cli.yml) checks archive integrity and runs the CLI after relocation |
| After a merge | The team Mac checks Realtime on the latest main commit at most once per half hour. [Windows native speech](.github/workflows/windows-native-speech.yml) runs Pocket, Whisper and Parakeet on relevant changes |
| Published stable GitHub Release | [Release](.github/workflows/release.yml) verifies the source, builds the installers and changes the download offer after acceptance |

[Team checks](.github/workflows/team.yml) cover Quality, Linux packages and
Windows Clippy and tests for `main` and same-repository PRs from
[trusted maintainers](.github/scripts/trusted_review_gate.py#L13-L18). Only
a pass for the same commit, platform and check replaces a hosted job.
GitHub runs the checks for other contributors and fills any gaps. Mac disk
images, worker isolation and interactive Windows checks use hosted runners.

Realtime exercises Whisper Base and Large V3 Turbo with Qwen and Pocket,
including interruption. If a conversation exceeds the hosted Mac's memory,
both conversations must have passed on the team's Mac for the same commit
(`team-mac/voices`). Other failures still stop the release.

### Manual checks

- Run `gh workflow run clean-install.yml --ref <branch>` for [first-install checks](.github/workflows/clean-install.yml)
  on eight fresh hosted machines. These use development builds and a local offer. Mac and Windows
  invoke the silent installer directly. [Release checks](#acceptance-and-recovery) use the signed files and real download commands.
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

Keep each pull request focused on one change. Use the [PR template](.github/PULL_REQUEST_TEMPLATE.md).

A [trusted maintainer](.github/scripts/trusted_review_gate.py#L13-L18) must approve the latest commit.
Only PRs opened by trusted maintainers from branches in this repository are exempt.
In either case, required checks must pass and trusted maintainers' requests for changes must be resolved.

## Releases

Merge a new `X.Y.Z` workspace version and wait for Quality on that `main` commit. Create its protected `vX.Y.Z` tag and publish a stable GitHub Release with final notes. Publishing the notes starts delivery. The announcement can precede availability. See [which checks run](#which-checks-run) for the Windows speech and Mac conversation requirements. Never attach standalone CLI archives, intermediate builds or checksums to a Release.

### One-time setup

- Protect `main`. Limit repository write access and tag creation to release maintainers. [GitHub write access](https://docs.github.com/en/repositories/releasing-projects-on-github/managing-releases-in-a-repository) also permits publishing a Release for an existing tag. Block updates and deletions of version tags for everyone.
- Restrict `release-build`, `macos-signing` and `windows-signing` to protected version tags. Configure Developer ID and notarization in the [Mac environment](.github/workflows/macos-installer.yml) and Azure OIDC in the [Windows environment](.github/workflows/windows-installer.yml). Only the signing jobs need their respective identities.
- Restrict `release-authority` and `downloads` to the same tags and protected `main`. Store `BOUBOU_SIGNING_KEY` (Ed25519 PEM) only in `release-authority`. Pin the public key in the repository variable `BOUBOU_RELEASE_KEY` and on the site. The workflow checks the pair before building.
- Set repository variables `R2_ENDPOINT`, `STAGE_BUCKET` and `DOWNLOAD_BUCKET`. Stage the production files privately. Expire only `runs/` and `candidates/` after the rerun window. Keep `versions/` reservations. Serve the separate downloads bucket over HTTPS at `dl.runboubou.com`. Preserve bytes, allow reads from `https://runboubou.com` and bypass caching for `stable.json` and misses. Keep the last signed record recoverable and never delete it.
- Set `STAGE_ACCESS_KEY_ID` and `STAGE_SECRET_ACCESS_KEY` in each environment. Grant object read/write on staging to the build, signing and authority jobs. Give `downloads` read-only access there. Only `downloads` gets `R2_ACCESS_KEY_ID` and `R2_SECRET_ACCESS_KEY` for reading, listing and conditionally writing public files.
- Generate a separate random 32-byte `CUDA_CACHE_KEY` only in `release-build`. It authenticates the Windows CUDA compiler cache in private staging. Losing or rotating it costs a cold build. It cannot sign a release.
- Run the [platform checks](.github/scripts/release_checks.py) on the trusted controller from a reviewed copy. During each `Accept` step, match the signed record digest in the job name to the devices' observations. Keep device reports private. Post `team-{mac,windows,linux}/release/<phase>/<sha256>` on the workflow commit with the current attempt URL as `target_url`. All three platforms must pass in this attempt.

### Windows CUDA builds

An isolated Windows builder can supply just the unsigned `boubou-llama.exe`. GitHub builds the other workers in parallel, fetches pinned DLLs and creates the signing list. The controller and both isolated builders must be trusted to compile the reviewed source. GitHub matches the file digest to the controller’s receipt for this commit, run and attempt.

1. Create a private R2 inbox separate from staging and downloads. Expire its `runs/` objects after the rerun window. Give the controller object read/write access only there. In `release-build` set `CUDA_INBOX_ACCESS_KEY_ID` and `CUDA_INBOX_SECRET_ACCESS_KEY` with read-only access to that bucket. Keep all R2 credentials, GitHub tokens and signing identities off the builders.
2. On each PC install the [launcher](.github/scripts/windows_cuda_worker.ps1) unchanged in `C:\ProgramData\BouBouCUDA`. Put the existing idle check there as `idle.sh` and point `reservations` at the shared PC lock directory. The OpenMachine SSH account needs Git Bash and permission to start the task and write `request.txt`.
3. Register the on-demand task `\BouBouCUDA` to run `C:\ProgramData\BouBouCUDA\tools\pwsh\pwsh.exe -NoProfile -NonInteractive -File C:\ProgramData\BouBouCUDA\windows_cuda_worker.ps1` as a dedicated standard local user `BouBouCUDA` with batch logon rights. Limit it to 42 minutes and one instance. The launcher stops it after 40 minutes. Grant it read access to the launcher and request, and exclusive write access to `work`. Keep the account and caches separate from everyday checks.
4. Under read-only `tools`, install PowerShell 7.4+ in `pwsh`, Python 3.11 in `python`, Rust 1.101.0 in `rust`, MinGit in `git`, CMake 3.25+ in `cmake` and place `ninja.exe` and `libclang.dll` directly in `tools`. Install the [Visual Studio tools](.github/scripts/windows_toolchain.ps1) and allow outbound access to build inputs. The launcher forwards an enabled loopback HTTP proxy.
5. Run one reviewed [CUDA observer](.github/scripts/windows_cuda_controller.py) alongside the private controller. Put its `controller.py` and the reviewed scripts on `PYTHONPATH`. Set `CUDA_INBOX`, `AWS_ENDPOINT_URL_S3` and the inbox credentials for this process only. Run `python3 -B -m windows_cuda_controller PRIMARY BACKUP` with the two verified OpenMachine host names in priority order. Set the repository variable `CUDA_INBOX` to the bucket name last.

Leave the variable unset for hosted compilation. Missing capacity or an expired claim also selects GitHub and its separate authenticated compiler cache. A failed build, invalid receipt or changed file stops signing.

### Acceptance and recovery

For a private signing rehearsal, use **Release → Run workflow** on protected `main`. Enter `rehearse`
and the full commit SHA after Quality and Windows native speech pass. This requires separate authorization
for that branch in the build and signing environments. Restore their tag-only rules after the run.
The rehearsal checks Apple and Windows signatures and signs the five-file inventory in memory. It cannot
reserve a version, authorize installations, publish files or replace the signed release checks.

In all three phases, capture the exact copied line in `copied` and its HTTPS response body in `script`.
Preserve line endings. The two observations must match the same signed command record.

1. In `private`, run the website Worker in the isolated test environment. Route its channel reads and the device's downloads to the candidate at `candidates/<run-id>/<sha256>/`. Use the normal URLs and trust roots. Restore a clean image for each graphical, shell and Linux wrapper install. Verify each Linux download against its signed size and SHA-256 before saving it. Check the installed version, authenticated API, default voice and changed models on each platform.
2. In `public`, keep the isolated Worker and candidate record. Use the final immutable script record and package URLs. After both checks the workflow rechecks the source and replaces `stable.json` only if the previous revision still matches.
3. In `live`, verify the real download page, links, copied commands and hosted scripts. Verify both signatures against the pinned authority key and require `commands/<sha256>.json` to name that offer. Read back the public record after the device checks. The switch has already happened. Retrying this read-only job skips installation and publication.

Rerun only failed jobs. Each producer pins its final files to the tag before handing them off. Changed bytes require a new version. If the channel advanced during a release, rerun the candidate job and its dependents. For a withdrawal, review the new record before starting another workflow with its digest.

An unchanged offer remains installable without periodic signing. To stop new installations, use **Release → Run workflow** on `main`. Type `withdraw` and enter the SHA-256 of the exact current `stable.json`. This works even if the original Release or a test machine is unavailable. Existing installations keep working. Ship a higher version to restore downloads.

Rehearse key changes before use. Pin the new public key on the site and in the new release, set `PREVIOUS_RELEASE_KEY` to verify the previous record, then remove it after promotion. Older installers cannot authorize a release signed only by the new key.

## Privacy

Do not attach recordings, transcripts, raw logs or personal paths to issues or
pull requests. `boubou doctor` output and your hardware and operating system
versions are usually enough.
