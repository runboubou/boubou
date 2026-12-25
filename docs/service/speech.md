# Speech-only service

On an Apple Silicon Mac or x86-64 Linux with glibc 2.39 or newer, the locked `pocket-tts:english_2026-10` preset can serve English speech with the Alba voice without preparing STT or LLM model files:

```sh
boubou serve pocket-tts:english_2026-10 --apis speech --headless --local --require-key
```

Wait for `Ready.` The line gives the loopback API address and owner-only key file path; it does not print the key. In Bash, use those values below (the default address is shown). The key is read directly into the request header, not printed:

```bash
API='http://127.0.0.1:2682/v1'
# macOS: "$HOME/Library/Caches/boubou/serve/key"
# Linux: "${XDG_CACHE_HOME:-$HOME/.cache}/boubou/serve/key"
KEY_FILE='/path/from/ready/line'

curl -fsS -H @<(printf 'Authorization: Bearer '; cat "$KEY_FILE"; printf '\n') \
  "$API/capabilities"
curl -fsS -H @<(printf 'Authorization: Bearer '; cat "$KEY_FILE"; printf '\n') \
  "$API/audio/voices"
curl -fsS -H @<(printf 'Authorization: Bearer '; cat "$KEY_FILE"; printf '\n') \
  -H 'Content-Type: application/json' \
  -d '{"input":"The last ferry leaves at sunset.","voice":"default"}' \
  "$API/audio/speech" -o speech.wav
```

The `default` voice ID selects Alba. Capabilities report Pocket TTS and null for the unloaded STT and LLM; file transcription and Realtime are unavailable. The service listens on loopback by default; see [running Boubou as a service](../service.md) for network access and authentication policy.

On Linux, this speech-only mode uses Pocket on CPU and does not require an NVIDIA driver; the full Linux service still requires one. The first start downloads a small CPU runtime (0.33 GB), or uses the full Linux runtime (3.6 GB) if it is already installed. Speech-only does not download STT or LLM weights. Allow 1.5 GiB of memory. If you set `MemoryMax=` in a systemd unit, use at least `1536M`. In one test, the service started with `1024M` but long text failed.

After the first successful start, stop it and add `--offline` to restart using the prepared runtime and model files. Omitting `--apis speech` leaves the existing full-model behavior unchanged.

## Windows installed speech runner

On Windows x64, build the CLI with `cargo build --locked --target x86_64-pc-windows-msvc --bin boubou`.
With an already installed speech runner and its trusted `index.json` SHA-256, run:

```powershell
boubou.exe serve pocket-tts:english_2026-10 --apis speech --headless --local --require-key `
  --runner 'C:\path\to\runner' --index 'C:\path\to\index.json' --index-sha256 '<trusted-sha256>'
```

This mode uses only the installed files and does not download assets; `--offline` is also accepted.
The ready lines give the loopback address and a temporary, current-user-only API key file.
Read the key from that file for authenticated requests; do not print it. The file is removed when
the service stops. The Windows voice ID is `alba`. This mode does not provide transcription,
Realtime or a phone page. No public Windows download is claimed.

## Speech and transcription service

On Apple Silicon or x86-64 Linux with glibc 2.39 or later, the same locked Pocket English preset can serve speech and file transcription together:

```sh
boubou serve pocket-tts:english_2026-10 --apis speech,transcription --headless --local --require-key
```

`--apis transcription,speech` selects the same mode. On Apple Silicon this prepares three Pocket and ten Whisper model files. On Linux it prepares three Pocket files and one Parakeet file; Pocket and Parakeet run as separate CPU workers without an NVIDIA driver. The service does not load a language model or provide Realtime or a phone page. The authenticated loopback service shares one queue for `POST /v1/audio/speech` and `POST /v1/audio/transcriptions`, and lists the default Alba voice at `GET /v1/audio/voices`. Using the ready address and key file as above, send a WAV for transcription with:

```bash
curl -fsS -H @<(printf 'Authorization: Bearer '; cat "$KEY_FILE"; printf '\n') \
  -F 'file=@recording.wav' "$API/audio/transcriptions"
```

Discovery reports `profile_id` as `pocket-tts:english_2026-10`, Pocket TTS and the platform's Whisper or Parakeet STT, and null for `llm` and `realtime`. After access admission, a valid Realtime upgrade receives `400 unsupported_profile`. On first Linux preparation the shared runtime and model files are downloaded; allow disk space for the runtime, the approximately 2.5 GB Parakeet file and temporary model loading. On Linux, allow 6.25 GiB of memory for the start; the service then holds 3.6 to 4.6 GiB. If you set `MemoryMax=` in a systemd unit, use at least `6400M`. In one test, `5888M` was too little to load the models. Requirements vary by host. Once prepared, add `--offline` to restart with the same cached files. Omitting `--apis` preserves the full-profile service behavior. To add Realtime, which also loads a language model, see [Running as a service](../../API.md#running-as-a-service).
