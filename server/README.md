# Local API

BouBou serves text and audio on `127.0.0.1:2682`. Your app chooses the model on each request.

## Start a local server

If generation is unavailable (for example, Windows CUDA without a supported GPU), start with [Whisper transcription](examples/README.md).

- **Desktop on Windows or a Mac with Apple silicon.** Open BouBou. It asks before downloading a model.
- **Standalone.** [Build the CLI and workers](../engines/README.md#build-the-workers). Download the model, then keep the service running. Quit Desktop first or choose another `--port`.

  ```sh
  boubou pull qwen3.5:2b
  boubou serve
  ```

If `boubou serve` already owns the port, Desktop waits for it to exit. Clients keep using the standalone service until then.

On Windows use `127.0.0.1` and provide the key on every request. In PowerShell, use the Desktop path below or substitute the path printed by `boubou serve`.

```powershell
$env:BOUBOU_KEY = (Get-Content "$env:LOCALAPPDATA\BouBou\api-key").Trim()
```

## Send your first prompt

Run this from the repository root with Node 22.18 or later. No packages are required.

```sh
node server/examples/client.mjs http://127.0.0.1:2682 generate qwen3.5:2b "Explain gravity"
```

If Desktop needs files, approve the download in its menu bar or tray. The command succeeds when it prints the answer and exits with code 0. See the [examples](examples/README.md) for model records and calls from an app.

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

Post just the selection for the next request. On keyed hosts add `Authorization: Bearer <key>`.

```sh
curl -q -iNsS http://127.0.0.1:2682/v1/models/prepare \
  -H 'Content-Type: application/json' -H 'Accept: application/x-ndjson;approval=1' \
  -d '{"operation":"generation","model":"qwen3.5:2b"}'
```

On `awaiting_approval`, direct the user to the menu bar or tray. Send content only after the stream ends with `{"state":"prepared"}`. If it ends any other way, wait for the user to try again.

A new [GGUF text model](../runtime/models/README.md#gguf-text) may need temporary memory for a reader check. A preparation stream can end with `busy` or `insufficient_capacity` even after HTTP 200.

### Standalone check

Run `boubou pull MODEL` on the host with the same `BOUBOU_HOME` or `--cache-dir` as the service. Add `--voice NAME` for a voice other than the default. Post the selection to `/v1/models/check` and require `{"status":"ready"}`. This check never downloads files. Start with `boubou serve --offline` to prevent downloads on content requests too. Windows always serves from local files. See the [CLI guide](../cli/README.md) and [pinned models](../runtime/models/README.md).

## Plain generation

After preparing or checking the model, request one JSON reply. Add the authorization header on keyed hosts.

```sh
curl -q -sS http://127.0.0.1:2682/api/generate \
  -H 'Content-Type: application/json' \
  -d '{"model":"qwen3.5:2b","prompt":"Explain gravity","stream":false}'
```

A complete reply has `"done":true`. A `done_reason` of `length` means it reached the token limit. Without `"stream":false`, the reply arrives as JSON lines. Treat a stream that ends without `"done":true` as failed. Each request is independent. Use Realtime for history or tools.

## Speech and recordings

Transcription returns a final result for each file. For live captions, use [Realtime](realtime/README.md#speech-tools-and-history) with a recognizer whose backend reports `incremental:true` in `GET /v1/models`.

Speech returns a WAV by default. For playback during synthesis, set `"stream":true` and choose a backend whose `incremental` is true in `GET /v1/models`. Some models generate more slowly than they play, so buffer if gaps matter. Discard output that ends early. See `createSpeech` in [OpenAPI](openapi.json) for model limits.

### Voice cloning

Send the recording, its exact transcript and the new text together as multipart data to `/v1/audio/speech`. Start with the [curl example](../README.md#connect-your-app). Choose a model with `reference_language_codes` in `GET /v1/models` and use one of those codes. The app handles consent and storage. BouBou keeps no reusable voice, so send the recording every time.

## Realtime

Keep one WebSocket open for conversation, continuous listening, interruption and proposed tool calls. Choose only the stages you need and wait for `session.created`. Follow the [Realtime guide](realtime/README.md).

## Host access

- **Local clients.** On macOS and Linux, native loopback clients need no key by default, including those of other local users. Use `--require-key` to change that. Browser and Node `fetch` always need the key. `boubou serve` prints its location. Desktop on macOS stores it in `~/Library/Caches/boubou/serve/key`.
- **Private network.** On macOS or Linux, run `boubou serve --headless --lan`. Clients need the key and the printed HTTPS address. BouBou requests a browser-trusted certificate through `lan.runboubou.com`. Add `--self-signed` to avoid that contact, then [trust the certificate](examples/README.md).
- **Fewer operations.** Pass a list such as `--apis generation,speech`. Realtime includes all its stages.

## Limits and recovery

- **Never resend content automatically.** Disable client retries, even after a timeout, `409 busy` or a lost response. The first request may already have run. For a preparation refused with `409 busy` before the stream starts, use bounded backoff.
- **Request size.** JSON bodies can be 64 KiB and multipart bodies 26 MiB. The host accepts 32 connections and 8 setup requests at once. An upload that stalls for 30 seconds fails.
- **`missing_files`.** Prepare again on Desktop. On a standalone host, run the suggested `boubou pull` command in the service's cache. Use `boubou doctor MODEL` there to verify the files. The `installed` flag does not verify them.
- **`insufficient_capacity`.** Wait for other work or choose a smaller model. Setup reports an oversized selection as `runner_unavailable`.
- **Linux memory.** Workers share host RAM reservations. Each cgroup v2 limit applies to its own subtree. Raising it takes effect on the next request.
- **`runner_timeout`.** A worker made no progress for 30 seconds. Let the user decide whether to try again.
