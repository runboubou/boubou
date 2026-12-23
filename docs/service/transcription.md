# Transcription-only service

On an Apple Silicon Mac, the locked `qwen3-tts:0.6b-customvoice-whisper` preset can serve file transcription without loading the language model or speech synthesizer:

```sh
boubou serve qwen3-tts:0.6b-customvoice-whisper --apis transcription --headless --require-key
```

Wait for `Ready.` The line gives the API address and owner-only key file path; it does not print the key. In Bash, use those values below (the defaults are shown). The key is read directly into the request header, not printed:

```bash
API='http://127.0.0.1:2682/v1'
KEY_FILE="$HOME/Library/Caches/boubou/serve/key"

curl -fsS -H @<(printf 'Authorization: Bearer '; cat "$KEY_FILE"; printf '\n') \
  "$API/capabilities"
curl -fsS -H @<(printf 'Authorization: Bearer '; cat "$KEY_FILE"; printf '\n') \
  -F 'file=@recording.wav' "$API/audio/transcriptions"
```

Capabilities report Whisper as STT and null for the unloaded LLM and TTS. Speech and Realtime are unavailable. After the first successful start, stop it and add `--offline` to restart using the cached runtime and model files. Omitting `--apis transcription` leaves the existing full-model behavior unchanged. See [running Boubou as a service](../service.md) for service-manager setup.

## x86-64 Linux

On x86-64 Linux with glibc 2.39 or later, the transcription-only selection uses Parakeet on the CPU and does not require NVIDIA:

```sh
boubou serve pocket-tts:english_2026-10 --apis transcription --headless --require-key
```

The first start downloads the existing published Linux runtime if it is not already cached and the single pinned Parakeet model file (about 2.5 GB). The runtime is reused, not republished. No speech or language-model weights are needed. A direct CPU reference on one host peaked at approximately 5.2 GiB RSS while loading, and the service held 2.7 to 3.0 GiB afterwards; memory and startup time vary by host. A recording is recognized in parts of at most 30 seconds that are cut at pauses, so memory does not keep growing with its length. Use the ready address and owner-only key file as above. After preparation, add `--offline` for a cached restart.

## If the voice runner exits or gets stuck

The service keeps running, and capabilities report `unavailable`. Requests that were active or waiting get `503 runner_unavailable`, so send them again later. Boubou ends what is left of the old runner, starts one replacement and takes requests again once it is ready. The log names each step.

In a systemd unit for this service, add `OOMPolicy=continue`. By default, systemd stops the whole service when the kernel kills the runner to free memory. Leave it out of a unit for the full service. The language model there can be a process of its own, and Boubou does not notice when only that one is killed.

The replacement needs as much memory as the first start, which is more than the service holds afterwards. If that memory is not free, the replacement fails and the service stays `unavailable` until you restart it, even once there is enough memory again. systemd still shows it as active, so also check `state` in [capabilities](../../API.md#discover-before-recording). Without `OOMPolicy=continue`, systemd restarts the service every 10 seconds until it fits, if the unit has `Restart=on-failure`.

If the old runner's processes do not exit, or the replacement does not become ready, the service stays `unavailable` and the log gives the reason. The service manager does not restart it, because Boubou is still running. Restart the service to try again.

Boubou also replaces a runner that has not finished about 10 seconds after its request ended, for example when a client gives up on a long recording on a Mac. On Linux, recognition stops after the part it is on, which rarely takes that long. A transcription ends with `504 runner_timeout` after 300 seconds, even if its client still waits, so a recognition that hangs also leads to a new runner.
