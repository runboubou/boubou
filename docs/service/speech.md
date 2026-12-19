# Speech-only service

On an Apple Silicon Mac, the locked `pocket-tts:english_2026-10` preset can serve English speech with the Alba voice without preparing STT or LLM model files:

```sh
boubou serve pocket-tts:english_2026-10 --apis speech --headless --local --require-key
```

Wait for `Ready.` The line gives the loopback API address and owner-only key file path; it does not print the key. In Bash, use those values below (the defaults are shown). The key is read directly into the request header, not printed:

```bash
API='http://127.0.0.1:2682/v1'
KEY_FILE="$HOME/Library/Caches/boubou/serve/key"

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

After the first successful start, stop it and add `--offline` to restart using the prepared runtime and model files. Omitting `--apis speech` leaves the existing full-model behavior unchanged.
