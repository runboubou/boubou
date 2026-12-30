# Local API

BouBou serves text and audio on `127.0.0.1:2682`. Your app chooses the model on each request. Start with TLS for HTTPS and WSS. Plain HTTP and WebSocket requests receive no HTTP response or upgrade.

## Start a local server

If generation is unavailable (for example, Windows CUDA without a supported GPU), start with [Whisper transcription](examples/README.md).

- **Desktop.** Open [BouBou](../desktop/README.md). It asks before downloading a model.
- **Standalone.** Use the installed command or [build the CLI and workers](../engines/README.md#build-the-workers). Download the model, then keep the service running.

  ```sh
  boubou pull qwen3.5:2b
  boubou serve
  ```

A plain `boubou serve` exits successfully if it verifies that Desktop or a default standalone service is already serving the same account. A custom store, `--offline`, `--lan` or a restricted API selection requires its own available port. If a standalone service starts first, Desktop leaves it running. It cannot show that process’s work or approve downloads for it. Desktop takes the port when the service stops. Game Link can continue in either case.

For a separate service, choose another `--port`. Use `--cache-dir PATH` or `BOUBOU_HOME` to isolate its models and credentials.

## Send your first prompt

Run this from the repository root with Node 22.18 or later. No packages are required.

```sh
node server/examples/client.mjs generate qwen3.5:2b "Explain gravity"
```

If Desktop needs files, approve the download in its menu bar or tray. The command succeeds when it prints the answer and exits with code 0. See the [examples](examples/README.md) for model records and calls from an app.

## Connect from the same account

Read `serve/connection.json` under the [account data directory](../cli/README.md#model-storage). For the default listener, version 1 contains only these fields.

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

Validate the version, loopback address and relative names. Only the CLI uses `default_serve` to check launch options before probing the live API. Read both files beside the record. Trust only this certificate for this address. Send the trimmed key as `Authorization: Bearer <key>` over HTTPS or WSS. Windows requires `Host: 127.0.0.1:PORT` and a matching HTTPS Origin if supplied. On a custom port use the address printed by `boubou serve` and the same two files. It leaves the default record alone.

Read the record before each new call. The `listener` value changes on each start, even when the same certificate and key remain valid. After a change, discard cached readiness, fetch capabilities again and prepare or check the selection before sending content. Check the identifier again after the TLS handshake and before writing a request body. If it changed, stop and let the app decide whether to try again. The identifier grants no access.

Disable proxies, redirects and automatic retries. Reload the files on a new connection after rotation. A record can outlive the service. A failed connection never authorizes sending content over plain HTTP or to a different host. Keep the key out of URLs and logs. No system trust changes are needed.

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

The Node client handles these steps. For a direct call, read `GET /v1/capabilities` on the trusted host. Require `service: "boubou"`, `api_version: 3`, the requested operation and either `prepare` or `check`. Prepare each selection before sending private content. Repeat when the host, model, backend or voice changes. Readiness reserves no memory or worker.

### Desktop preparation

Post just the selection for the next request with the [curl helper](#call-the-local-api-with-curl).

```sh
boubou_api /v1/models/prepare -iN \
  -H 'Content-Type: application/json' -H 'Accept: application/x-ndjson;approval=1' \
  -d '{"operation":"generation","model":"qwen3.5:2b"}'
```

On `awaiting_approval`, direct the user to the Mac menu bar, the Windows tray or BouBou in Applications on Linux. Send content only after the stream ends with `{"state":"prepared"}`. If it ends any other way, wait for the user to try again.

A new [GGUF text model](../runtime/models/README.md#gguf-text) may need temporary memory for a reader check. A preparation stream can end with `busy` or `insufficient_capacity` even after HTTP 200.

### Standalone check

Check a selection before sending any content. A Linux service without a connected panel also advertises `check`. Open BouBou in Applications to enable approvals. Read capabilities again after the panel connects or disconnects, even when the listener stays the same.

```sh
boubou_api /v1/models/check -H 'Content-Type: application/json' \
  -d '{"operation":"generation","model":"qwen3.5:2b"}'
```

If files are missing, run the suggested `boubou pull` command under the service account. Use the same `BOUBOU_HOME` or append `--cache-dir "/path/to/store"` for a custom root. For a saved ID, use the requested `--backend` and `--voice`. Pass each label as a single argument. A missing or damaged record needs the original `"@model.json"`. Check again until every requested stage reports `{"status":"ready"}`. This check never downloads files. Start with `boubou serve --offline` to prevent downloads on content requests too. Windows always serves from local files. See the [CLI guide](../cli/README.md) and [pinned models](../runtime/models/README.md).

## Plain generation

After preparing or checking the model, request one JSON reply.

```sh
boubou_api /api/generate \
  -H 'Content-Type: application/json' \
  -d '{"model":"qwen3.5:2b","prompt":"Explain gravity","stream":false}'
```

A complete reply has `"done":true`. A `done_reason` of `length` means it reached the token limit. Without `"stream":false`, the reply arrives as JSON lines. Treat a stream that ends without `"done":true` as failed. Each request is independent. Use Realtime for history or tools.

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

- **Local clients.** Use [account credentials](#connect-from-the-same-account) with HTTPS or WSS on all platforms.
- **Private network.** On macOS or Linux, run `boubou serve --headless --lan`. Clients need the key and the printed HTTPS address. BouBou requests a browser-trusted certificate through `lan.runboubou.com`. Add `--self-signed` to avoid that contact, then [trust the certificate](examples/README.md).
- **Fewer operations.** Pass a list such as `--apis generation,speech`. Realtime includes all its stages.

## Limits and recovery

- **Never resend content automatically.** Disable client retries, even after a timeout, `409 busy` or a lost response. The first request may already have run. For a preparation refused with `409 busy` before the stream starts, use bounded backoff.
- **Request size.** JSON bodies can be 64 KiB and multipart bodies 26 MiB. The host accepts 32 connections and 8 setup requests at once. An upload that stalls for 30 seconds fails.
- **`missing_files`.** Prepare again on Desktop. On a standalone host, run the suggested `boubou pull` command in the service's cache. Use `boubou doctor MODEL` there to verify the files. The `installed` flag does not verify them.
- **`insufficient_capacity`.** Wait for other work or choose a smaller model. Setup reports an oversized selection as `runner_unavailable`.
- **Linux memory.** Workers share host RAM reservations. Each cgroup v2 limit applies to its own subtree. Raising it takes effect on the next request.
- **`runner_timeout`.** A worker made no progress for 30 seconds. Let the user decide whether to try again.
