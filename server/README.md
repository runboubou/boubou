# Local API

BouBou serves text and audio over HTTPS and WSS on `127.0.0.1:2682`. Choose a model per request.

## Start a local server

Open [BouBou](../desktop/README.md) to approve downloads, or start a standalone service with files you’ve already downloaded.

```sh
boubou pull qwen3.5:2b
boubou serve
```

Try the [Node client](examples/README.md) for generation or transcription.

- `boubou serve` exits successfully if a compatible service already owns the default port for this account.
- If a standalone service starts first, Desktop cannot display its work or approve its downloads. Desktop takes over when it stops. Game Link stays available on supported platforms.
- For a custom store, `--offline`, `--lan` or `--apis`, use a free `--port`. See [model storage](../cli/README.md#model-storage) to isolate files and credentials.

## Connect from the same account

Read `serve/connection.json` under the [account data directory](../cli/README.md#model-storage) before each call.

```json
{
  "version": 1,
  "url": "https://127.0.0.1:2682",
  "certificate": "127.0.0.1/certificate.pem",
  "key": "key",
  "listener": "28a8da69ea7247dfabea91c81947817b",
  "default_serve": true
}
```

1. Validate the version, loopback URL and relative filenames. Read both files beside the record. Only the CLI needs `default_serve`. A custom port uses the printed address and the same files without changing this record.
2. Trust only the supplied certificate for this address. Send the trimmed key as `Authorization: Bearer <key>`. Windows requires `Host: 127.0.0.1:PORT` and a matching HTTPS Origin if supplied.
3. A new `listener` invalidates cached readiness. [Prepare models](#prepare-models) again. Recheck the listener after the TLS handshake and before sending a body. Stop if it changed.

Disable proxies, redirects and automatic retries. Reload credentials after rotation. Never fall back to plaintext or another host. Keep keys out of URLs and logs.

### Call the local API with curl

On macOS and Linux, paste this helper into Bash or zsh with curl 7.76 or later. It passes the header on standard input. It shows JSON errors and keeps failed requests out of audio files.

```sh
boubou_api() {
  local root endpoint failure=--fail-with-body
  root=${BOUBOU_HOME:-"$HOME/.boubou"}
  endpoint=$1
  shift
  case "$endpoint" in /v1/audio/speech*) failure=-f ;; esac
  printf 'Authorization: Bearer %s\n' "$(cat "$root/serve/key")" |
    curl -q -sS "$failure" --noproxy '*' --cacert "$root/serve/127.0.0.1/certificate.pem" \
      -H @- "https://127.0.0.1:2682$endpoint" "$@"
}

boubou_api /v1/capabilities
```

## Choose a route

| Task | Route |
| --- | --- |
| Generate one reply | [`POST /api/generate`](#plain-generation) |
| Read text aloud | [`POST /v1/audio/speech`](#speech-and-recordings) |
| Transcribe a recording | `POST /v1/audio/transcriptions` |
| Find speech or a completed turn | `POST /v1/audio/detections` |
| Hold a text or voice conversation | [`WebSocket /v1/realtime`](#realtime) |
| Discover the host, models and voices | `GET /v1/capabilities`, `/v1/models` and `/v1/audio/voices` |

See [OpenAPI](openapi.json) for HTTP fields, limits and errors. Mods can use [Game Link](../game-link/README.md) instead of HTTP.

## Prepare models

Before sending content, read `GET /v1/capabilities`. Require `service: "boubou"`, `api_version: 3`, the requested operation and exactly one of `prepare` or `check`. Repeat when the listener, model, backend or voice changes. Readiness reserves no memory.

On Linux, opening BouBou in Applications connects the panel and enables downloads. **Read capabilities again when the panel connects or disconnects.** The route can change without a new listener.

For a [model record](../runtime/models/README.md), require `bb1` in `model_pins`. Send its `pin` to `prepare` and its `id` to `check` and content routes.

### Desktop preparation

Post just the selection for the next request with the [curl helper](#call-the-local-api-with-curl).

```sh
boubou_api /v1/models/prepare -iN \
  -H 'Content-Type: application/json' -H 'Accept: application/x-ndjson;approval=1' \
  -d '{"operation":"generation","model":"qwen3.5:2b"}'
```

On `awaiting_approval`, open BouBou to approve the download. Wait for the stream to end with `{"state":"prepared"}`. HTTP 200 alone does not confirm readiness. Checking a [new GGUF](../runtime/models/README.md#gguf-text) can still fail with `busy` or `insufficient_capacity`.

### Check local files

Standalone services and Linux hosts without a connected panel offer a read-only check.

```sh
boubou_api /v1/models/check -H 'Content-Type: application/json' \
  -d '{"operation":"generation","model":"qwen3.5:2b"}'
```

Continue only after `{"status":"ready"}`. For missing files, run the suggested `boubou pull` in the service’s account and [store](../cli/README.md#model-storage), including the requested backend and voice. A missing or corrupt record needs the original `"@model.json"`. Repeat the check after pulling.

To prevent downloads on content requests too, use `boubou serve --offline`. Windows always serves local files.

## Plain generation

After preparing or checking the model, request one JSON reply.

```sh
boubou_api /api/generate \
  -H 'Content-Type: application/json' \
  -d '{"model":"qwen3.5:2b","prompt":"Explain gravity","stream":false}'
```

A complete reply has `"done":true`. A `done_reason` of `length` means the reply filled the context window. Without `"stream":false`, the reply arrives as JSON lines. Treat a stream that ends without `"done":true` as failed. Each request is independent. Use Realtime for history or tools.

## Speech and recordings

Transcription returns a final result for each file. For live captions, use [Realtime](realtime/README.md#speech-tools-and-history) with a recognizer whose backend reports `incremental:true` in `GET /v1/models`.

Speech returns a WAV by default. For playback during synthesis, set `"stream":true` and choose a backend whose `incremental` is true in `GET /v1/models`. Some models generate more slowly than they play, so buffer if gaps matter. Discard output that ends early. See `createSpeech` in [OpenAPI](openapi.json) for model limits.

With the [curl helper](#call-the-local-api-with-curl), list models and speak one line with Pocket TTS. Prepare the model and voice first.

```sh
boubou_api /v1/models
boubou_api /v1/audio/speech \
  -H 'Content-Type: application/json' \
  -d '{"model":"pocket-tts:english_2026-10","voice":"alba","input":"The last ferry leaves at sunset."}' \
  -o ferry.wav
```

### Voice cloning

For reference speech, send 3–30 seconds of
WAV, FLAC, MP3, Ogg (Vorbis or Opus) or M4A (AAC-LC) audio with its words
and the new text. Choose a model with `reference_language_codes` in `GET /v1/models`. The app handles consent and storage. BouBou keeps no reusable voice.

```sh
boubou_api /v1/audio/speech \
  -F model=qwen3-tts:0.6b-base -F input='The ferry is here.' \
  -F file=@reference.m4a -F reference_text='We can see the boats from the shore.' \
  -F language=en -o arrival.wav
```

## Realtime

Keep one WebSocket open for conversation, continuous listening, interruption and proposed tool calls. Choose only the stages you need and wait for `session.created`. Follow the [Realtime guide](realtime/README.md).

## Host access

- **Private network.** On macOS or Linux, run `boubou serve --headless --lan`. Clients need the key and the printed HTTPS address. BouBou requests a browser-trusted certificate through `lan.runboubou.com`. Add `--self-signed` to avoid that contact, then [trust the certificate](examples/README.md#connect-to-another-service).
- **Fewer operations.** Pass a list such as `--apis generation,speech`. Realtime includes all its stages.

## Limits and recovery

- **Never resend content automatically.** Disable client retries, even after a timeout, `409 busy` or a lost response. The first request may already have run. For a preparation refused with `409 busy` before the stream starts, use bounded backoff.
- **Request size.** JSON bodies can be 64 KiB and multipart bodies 26 MiB. The host accepts 32 connections and 8 setup requests at once. An upload that stalls for 30 seconds fails.
- **`missing_files`.** Repeat [model setup](#prepare-models). Run `boubou doctor MODEL` in the service’s store. The `installed` flag alone cannot confirm readiness.
- **`insufficient_capacity`.** Wait for other work or choose a smaller model. Setup reports an oversized selection as `runner_unavailable`.
- **Linux memory.** Workers share host RAM reservations. Each cgroup v2 limit applies to its own subtree. Raising it takes effect on the next request.
- **`runner_timeout`.** A worker made no progress for 30 seconds. Let the user decide whether to try again.
