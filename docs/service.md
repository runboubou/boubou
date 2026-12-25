# Running Boubou as a service

`boubou serve <preset> --headless` keeps Boubou's voice API running without a terminal. [Running as a service](../API.md#running-as-a-service) covers what a service offers and how it starts and stops. This page shows how to hand it to systemd on Linux or launchd on macOS, and how to check that it behaves.

## Before you install it

1. Choose the service's command, for example `boubou serve kokoro:82m --headless --offline`. Add `--lan` to serve other computers on the network over HTTPS. Add `--port <port>` if 2682 is taken. Keep `--headless`: without it `serve` needs a terminal and refuses to start. A service cannot [share a cloned voice](../API.md#share-a-local-voice), because it would share it again after every restart. Keep `--offline`, so the service never downloads or checks for updates.
2. In a terminal, run that command once without `--offline`. It downloads everything the command needs, including voices, other languages and pipeline options, which `boubou pull` does not fetch. Wait for its `Ready.` line, then stop it with Ctrl+C.
3. Find the paths the service needs. They depend on [which copy of Boubou you use](native.md#see-which-copy-runs):
   - **npm.** `command -v boubou` gives the npm launcher. The launcher is a node script, so the service also needs the directory of `command -v node` on its `PATH`.
   - **Native.** Use the full path of the program, such as `/home/USER/.local/opt/boubou/boubou` on Linux or `/Users/USER/.local/opt/boubou/boubou` on a Mac. It needs neither Node.js nor the `PATH` setting of the example file.

The service keeps models and its key in Boubou's cache. That is `$XDG_CACHE_HOME/boubou` or `~/.cache/boubou` on Linux, and `~/Library/Caches/boubou` on macOS. A service manager may not pass on your shell's `XDG_CACHE_HOME`. If you set it, also set `BOUBOU_HOME` to the same `boubou` folder in the service file, so that the service and step 2 use one cache. The key file is `serve/key` in that folder. Keep it readable only by its owner.

## systemd (Linux)

Copy [boubou.service](service/boubou.service) to `~/.config/systemd/user/boubou.service`. Replace the `PATH` and `ExecStart` values with yours. For a native copy, use the other `ExecStart` line in the file and delete the `PATH` line. Then run:

```sh
systemctl --user daemon-reload
systemctl --user enable --now boubou
journalctl --user -u boubou -f
```

To keep it running after you log out, run `loginctl enable-linger` once. Stop it with `systemctl --user stop boubou`.

- **`KillMode=mixed`.** systemd's default sends SIGTERM to every process in the unit at once, including the voice runner, so the runner stops before Boubou can finish requests. `mixed` sends SIGTERM only to Boubou. Boubou then stops the runner itself, and anything left at the timeout is killed.
- **`TimeoutStopSec=20`.** A stop can take up to about 19 seconds: 5 for an audio request at the runner, about 1 for requests waiting their turn, up to 10 for the runner to exit and up to 3 to confirm that a killed runner is gone. The two runners of `--apis speech,transcription` stop at the same time, within the same limits.
- **`Restart=on-failure`.** A stopped Boubou exits with status 0, or by SIGTERM through the npm launcher, and systemd counts both as clean. A start that fails exits with status 1, so only failures restart it. A failure that repeats, such as a missing download, restarts 10 seconds after each exit. The last lines in the journal give the error and the step that fixes it.

## launchd (macOS)

Copy [com.runboubou.boubou.plist](service/com.runboubou.boubou.plist) to `~/Library/LaunchAgents/`. Replace the paths and `USER` with yours. For a native copy, put its path in `ProgramArguments` and delete `EnvironmentVariables`. Then run:

```sh
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.runboubou.boubou.plist
tail -f ~/Library/Logs/boubou.log
```

Stop it with `launchctl bootout gui/$(id -u)/com.runboubou.boubou`. `bootout` unloads the job, and Boubou stops as described above.

- **`KeepAlive` with `SuccessfulExit` false.** launchd starts Boubou again whenever it exits with anything but status 0. Through the npm launcher even a requested stop ends by SIGTERM, so `launchctl stop` or `launchctl kill` leads to a restart. Use `bootout` to stop it. A native copy exits with status 0 after a requested stop, so launchd leaves it stopped.
- **`ThrottleInterval` 10.** launchd starts the job at most once every 10 seconds, counted from the previous start. A service that ran longer than that before failing starts again at once.
- **`ExitTimeOut` 20.** Same budget as on systemd. launchd signals only the program it started. The npm launcher passes the stop to Boubou, and Boubou stops its voice runner itself.
- **`StandardErrorPath`.** Boubou writes its ready line and errors to stderr. launchd needs an absolute path here.

## Home Assistant

Home Assistant can speak with Boubou's voices and use its speech recognition through the Wyoming protocol. It must run on the same computer as Boubou. Add a port to the service's command:

```sh
boubou serve pocket-tts:english_2026-10 --headless --wyoming-port 10300
```

On Linux without an NVIDIA card, also add `--apis speech,transcription`. The ready line then also gives `127.0.0.1:10300`. In Home Assistant, open **Settings > Devices & services > Add integration**, choose **Wyoming Protocol**, and enter host `127.0.0.1` and port `10300`. A text-to-speech and a speech-to-text entity named `boubou` appear.

If Home Assistant runs in a container on Linux, start the container with `--network host`. In its own network, the container's `127.0.0.1` is not the computer's, so it cannot reach Boubou.

- **No key.** Wyoming has no key and no encryption. Boubou therefore offers it on `127.0.0.1` alone, also with `--lan`, and takes no other address. Every program and every user of this computer can use it, as they can use the API without a key by default. `--wyoming-port` cannot be combined with `--require-key`.
- **Off unless you ask.** Without `--wyoming-port` nothing listens for Wyoming. The option needs `--headless`.
- **The same limits.** Home Assistant finds what an app without the key finds: the operations in `--apis` and the built-in voices, never a cloned one. Its requests wait [in the same line](../API.md#audio-posts) and have the same limits for text, recordings and waiting. Up to 10 Wyoming connections can be open at once. One that is silent for 30 seconds is closed.
- **Speaking.** Boubou reads the whole text before it sends the audio, and reads plain text only. A named voice is used exactly. An unknown one is refused.
- **Transcribing.** Boubou takes PCM audio of 8, 16, 24 or 32 bits, at up to 192 kHz with up to 8 channels. Home Assistant sends 16 bits at 16 kHz. Parakeet finds the language itself, so naming one only checks that Parakeet knows it. Whisper Large V3 Turbo follows the language you choose.
- **Custom pipelines.** With your own pipeline options, Boubou does not know the languages and lists none, so Home Assistant may not offer them.

## If the voice runner exits or gets stuck

The service keeps running, and capabilities report `unavailable`. The Realtime session or request that was active ends, and new ones get `503 runner_unavailable`. Boubou ends what is left of the old runner, starts one replacement and takes requests again once it is ready. The log names each step.

On Linux, the language model runs in a process of its own, `llama-server`. If only that process ends, the runner ends itself within a second or two, the log says `The local model stopped. Starting it again.`, and Boubou replaces the runner in the same way.

If the old runner's processes do not exit, or the replacement does not become ready, the service stays `unavailable` and the log gives the reason. The service manager does not restart it, because Boubou is still running. Restart the service to try again.

Boubou also replaces a runner that does not finish after its request or session ended, for example because the client left. How long that takes depends on the runner:

- **Still busy.** After about 10 seconds the runner answers that it is not done, and Boubou replaces it. That can happen with a very long sentence or, with Whisper Large V3 Turbo, a long recording. Parakeet stops after the part of at most 30 seconds that it is on, which rarely takes that long.
- **Frozen.** The runner does not answer at all. Boubou replaces it after about 15 seconds.

The replacement then has to load the models before the service takes requests again. In a test on Linux with a frozen runner, that was about 40 seconds after the client left. Your computer and models can take longer.

A transcription ends with `504 runner_timeout` after 300 seconds, even if its client still waits, so a recognition that hangs also leads to a new runner.

On Linux, systemd acts first if the kernel kills the runner to free memory: it stops the whole service and starts it again after 10 seconds. Keep that default for the full service.

With `--apis speech` or `--apis speech,transcription`, Boubou replaces no runner. If one exits, Boubou exits with status 1 and the service manager starts it again. If one gets stuck, restart the service.

## Checking a service

Run these checks after installing it, and again after you change its options. Replace 2682 and `kokoro:82m` with your port and preset, and `<cache>` with Boubou's cache folder.

1. **Ready.** The log shows `Ready. Serving <preset> at http://127.0.0.1:<port>/v1` and the key file path, but never the key itself. With `--lan` it also gives the network address.
2. **Answers with the key.** `curl -s -H "Authorization: Bearer $(cat <cache>/serve/key)" http://127.0.0.1:2682/v1/capabilities` returns JSON whose `state` is `idle`.
3. **LAN takes only the key over HTTPS.** With `--lan`, a plaintext request from another computer gets `403 tls_required`, and an HTTPS request without the key gets `401 invalid_api_key`.
4. **Ignores saved robot approvals.** Stop the service. Run the same command in a terminal without `--headless`, approve a robot with **R** so the approval is remembered, then stop it and start the service again. That robot, connecting without the key, gets the same answers as in check 3, and the service asks nothing.
5. **A failed start says what to do.** Stop the service and rename one downloaded file. Start it again: it exits with status 1, and its error begins with `Cannot prepare <preset> offline. Run it once without --offline`. Restore the file.
6. **Stops cleanly.** Stop the service while it reads a long text aloud. Within 5 seconds the reading either finishes, or its program gets `503 shutting_down` or a reply cut short. Afterwards, no listener remains on the port (`ss -ltn` on Linux, `lsof -nP -iTCP:2682 -sTCP:LISTEN` on macOS), and no voice runner is left: `pgrep -f '<cache>/qwen'` prints nothing.
7. **Restarts after a crash.** Note the process IDs that `pgrep -f '<cache>/qwen'` prints. Kill the service's main process with `systemctl --user kill -s KILL --kill-who=main boubou` or `launchctl kill SIGKILL gui/$(id -u)/com.runboubou.boubou`. The service manager starts Boubou again. Once it is ready, none of those processes is left, and the port has one listener.
