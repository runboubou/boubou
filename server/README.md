# Local API

`boubou serve` exposes the same local API on Windows, macOS and Linux.
Desktop starts it on Windows and macOS. Each connection owns its session.
The app chooses the models, instructions, tools and memory policy.
See the [HTTP and handshake contract](http/openapi.json),
[model pin format](../runtime/models/README.md),
[CLI guide](../cli/README.md),
[Node client example](examples/README.md),
[model list and build steps](../engines/README.md) and
[Game Link](../game-link/README.md) for mods.

## Start a local server

[Build](../engines/README.md#build-the-workers) or install BouBou, then start the service.

```sh
boubou serve --headless
```

The service listens on loopback port 2682 and loads no models at startup.
Use `--apis` with any comma-separated selection of `generation`, `speech`,
`transcription`, `detection` and `realtime`. For example,
`--apis realtime,transcription` offers Realtime with all its stages and
separate file transcription. Use `--apis speech` for both speech inputs.
A full list and an omitted list enable the same operations. Default service
reuse requires `api_version` 3 and all operations available on this host.

Each connection uses an HTTP/1.1 head of at most 8 KiB and 64 header fields.
The listener serves up to 32 concurrent connections, including at most 8
concurrent setup requests (`prepare` or `check`). JSON POST bodies allow up to
64 KiB, multipart bodies allow up to 26 MiB and stalled uploads time out after
30 seconds (`408 upload_timeout`).

On macOS and Linux, `--headless --lan` allows authenticated
HTTPS and WSS on a private network. Use `--require-key` to require the key
for all local clients as well. The Unix default trusts native loopback clients,
including other local users. JavaScript `fetch` in browsers and Node always
needs the key, even on loopback, because it sends `Sec-Fetch-*` headers.
For a browser WebSocket, offer `realtime` and `openai-insecure-api-key.<key>`
as subprotocols.

Windows accepts only a keyed loopback request with the listener's exact
`Host` and a matching `Origin` if present. Use the `127.0.0.1` address
printed by the service and send `Authorization: Bearer <key>` with the key
from the indicated file. The Windows service uses verified local assets.
Check [Desktop preparation](#desktop-preparation) or use `boubou pull MODEL`
for the standalone CLI.

### Prepare models

`boubou list` shows built-in IDs, and short aliases such as `qwen3.5:2b` and
`whisper` map to this build's tested defaults. For unlisted Hugging Face
exports, author a `{"id":"bd1.…","pin":"bb1.…"}` record with `boubou pin`
(see the [CLI guide](../cli/README.md) and
[model pin format](../runtime/models/README.md)).

On a standalone host, run `boubou pull` with a built-in name, short alias or
`@record.json` for each model the app will request, then run
`boubou serve --offline`. Run `boubou pull --offline @record.json` to restore
a stored `bd1.` record from verified cached files. Set `BOUBOU_HOME` to choose
a CLI cache. `doctor` verifies cached files and eligibility locally. Both
accept `--backend` and, for speech, `--voice`. Run
`boubou pull pocket-tts:english_2026-10 --voice marius` to prepare that voice.
Neither command runs inference. Unlisted models on a standalone server remain
local-only even when the server downloads built-in models on demand.

`GET /v1/models` lists built-in catalog entries only and reads file metadata.
`installed` can still be true after same-size corruption. For a stock reader,
`installed` and `loaded` each cover any voice on that binding.
`GET /v1/audio/voices?model=…` accepts built-in names, short aliases or stored
`bd1.` IDs and reports `installed` per declared speaker. For native workers,
`loaded` means the worker has opened the model and reported readiness.

### Readiness and trusted hosts

Start from the intended trusted origin (`https://` or loopback `http://`,
optionally ending in `/v1`). Read `GET /v1/capabilities` on that origin.
Verify `object` (`boubou.capabilities`), `service` (`boubou`), `api_version`
(`3`), a non-null entry for the requested operation (with `path` set to
`/api/generate` for `generation`), `"bb1"` in `model_pins` when using pinned
records, and the advertised readiness route. An empty `model_pins` array means
this host offers built-in models only. On a keyed listener, on Windows or from
JavaScript `fetch` (including Node), send `Authorization: Bearer <key>` on
every call, including discovery. Stop before sending prompts or recordings on
older or incompatible hosts, `401 invalid_api_key`, refusal, cancellation or
an uncertain outcome.

```sh
host=http://127.0.0.1:2682
curl -q -sS "$host/v1/capabilities"
```

`prepare` and `check` are mutually exclusive. Calling the unadvertised route
returns `404 not_found`. Both accept flat UTF-8 JSON string fields with unique
keys and `operation` set to `generation`, `transcription`, `detection`,
`speech` or `realtime`. Single-operation selections take `model`, optional
`backend` and, for built-in or pinned `speech`, optional exact declared `voice`
(omit `voice` for reference speech). Realtime selections take the requested
stages (`stt`, `llm`, `tts`, `vad`, `turn`), their `*_backend` fields and
optional `voice`. Both reject content, URLs, paths, unknown fields and
duplicate keys with `400 invalid_request`.

| Route | Host | Model identifiers | Behavior | Expected 200 response |
| --- | --- | --- | --- | --- |
| `POST /v1/models/prepare` | Desktop loopback | Built-in names, short aliases, full `bb1.` pins | Verifies assets, asks Desktop once for missing bytes, stores canonical pins by `bd1.` ID | Chunked NDJSON ending in `{"state":"prepared"}` |
| `POST /v1/models/check` | Standalone `boubou serve` | Built-in names, short aliases, stored `bd1.` IDs | Verifies stored records, worker availability, eligibility and local files with zero downloads, mutations or worker launches | JSON `{"status":"ready"}` |

Over HTTP, full `bb1.` pins are accepted only at `POST /v1/models/prepare`.
`POST /v1/models/check`, `/api/generate`, `/v1/audio/*`, `/v1/audio/voices`
and `/v1/realtime` accept built-in names, short aliases or stored `bd1.` IDs
and reject full `bb1.` pins with `400 invalid_request`.
`POST /v1/models/prepare` rejects stored `bd1.` IDs, `@file` paths and Hub
URLs with `400 invalid_request`. Sending short `bd1.` IDs on content routes
avoids
putting pins in the `/v1/realtime` URL. Check the full encoded request head
against 8 KiB and the setup body against 64 KiB, including other fields.

Both setup routes report pre-stream HTTP errors with `error.code` and
`error.param`.

| Status | `error.code` | Cause |
| --- | --- | --- |
| `400` | `invalid_request` | Bad JSON, duplicate keys, disallowed fields or identifiers, invalid voice or operation omitted from `--apis` |
| `400` | `unsupported_model` or `unsupported_backend` | Model or backend incompatible with the operation |
| `404` | `not_found` | Unadvertised setup route on this host |
| `409` | `busy` | All 8 concurrent setup slots are occupied |
| `413` | `body_too_large` | JSON body exceeds 64 KiB |
| `503` | `missing_files` | Unstaged assets or missing/corrupt record on `check` (`error.param` names `model` or the Realtime stage and `error.message` gives the operator `boubou pull` command) |
| `503` | `runner_unavailable` | Missing worker, over-budget selection or failed memory check |
| `503` | `shutting_down` | Service is stopping |

See the [Node client example](examples/README.md) for a runnable client that
handles discovery, `prepare`, `check` and content upload.

#### Desktop preparation

Desktop loopback with local controls advertises
`"prepare": "/v1/models/prepare"`. Prepare once per trusted host and selection
before sending prompts or recordings. Missing bytes for that selection require
one local approval in the Desktop menu bar or tray. Once prepared, verified
files and stored `bd1.` records persist across restarts with zero repeat
transfers or approvals. Prepare again after changing hosts, models, backends
or voices, or after `missing_files`. Desktop content requests never download
files, even during Realtime startup or a voice change.

For dictation, prepare a built-in name or full `bb1.` pin, then send the short
ID with the recording.

```sh
curl -q -iNsS "$host/v1/models/prepare?app_name=Dictation" \
  -H 'Content-Type: application/json' -H 'Accept: application/x-ndjson;approval=1' \
  -d '{"operation":"transcription","model":"bb1.…"}'
```

For reading, prepare the selected voice.

```sh
curl -q -iNsS "$host/v1/models/prepare?app_name=Reader" \
  -H 'Content-Type: application/json' -H 'Accept: application/x-ndjson;approval=1' \
  -d '{"operation":"speech","model":"pocket-tts:english_2026-10","voice":"alba"}'
```

Check the HTTP status and response `Content-Type`. On 200, read one JSON record
per line. Show the latest `state`, which may repeat during a long wait.

| Response type | Meaning of the wait |
| --- | --- |
| `application/x-ndjson;approval=1` | For `awaiting_approval`, direct the user to the menu bar or tray. `waiting` means a resource is busy. |
| `application/x-ndjson` | `waiting` can mean either, including on older hosts. |

The first type requires that explicit range with positive quality in any
`Accept` list. Both streams can report `downloading`, `paused` and `verifying`.
Approval, pause, resume and cancel stay local to Desktop. Closing the stream
withdraws only this request.

Continue **only after `{"state":"prepared"}`** for that selection. This
confirms verified files and reserves no worker, capacity or session.
Realtime also needs `session.created` and any required `session.updated`.
Send each prompt, recording or passage once with the short `bd1.` ID or
built-in name.

```sh
# After the dictation selection is prepared
curl -q -sS "$host/v1/audio/transcriptions?app_name=Dictation" \
  -F model=bd1.… -F file=@note.wav
```

```sh
# After the reading selection is prepared
curl -q -sS --fail-with-body "$host/v1/audio/speech?app_name=Reader" \
  -H 'Content-Type: application/json' \
  -d '{"model":"pocket-tts:english_2026-10","voice":"alba","input":"Chapter one."}' \
  -o chapter.part
case $? in
  0) mv chapter.part chapter.wav ;;
  22) cat chapter.part >&2 ;; # The HTTP error, never saved as a WAV
esac
```

Disable automatic client retries. Only an explicit `409 busy` from
`/v1/models/prepare` permits bounded backoff. Preserve HTTP errors and terminal
codes. A `cancelled` record carries `cancelled`. A `failed` record carries
`download_failed`, `insufficient_space`, `verification_failed`,
`runner_unavailable`, `unsupported_model`, `insufficient_capacity`, `busy` or
`shutting_down`. A new GGUF can need temporary memory for the reader check.
After refusal,
cancellation, failure or loss of the stream before a terminal record, wait for
a deliberate retry of the selection alone. A lost response can hide a
cancellation.

#### Standalone check

Standalone `boubou serve` advertises `"check": "/v1/models/check"`. After the
operator stages the model on that host, post the exact intended selection with
built-in names, short aliases or stored `bd1.` IDs and require `200 OK` with
`{"status":"ready"}` before uploading private input.

```sh
curl -q -sS "$host/v1/models/check" \
  -H 'Content-Type: application/json' \
  -d '{"operation":"generation","model":"bd1.…"}'
```

Expected response.

```json
{"status":"ready"}
```

Continue to the operation route with that same `bd1.` ID, backend and voice.
Readiness confirms local verification at that moment and reserves no worker or
capacity. Recheck after host, model, backend or voice changes.

### Desktop activity

`/api/generate`, audio POSTs, setup requests (`prepare` and `check`) and
Realtime upgrades accept an optional `app_name` query parameter, such as
`?app_name=Dictation`. Use a public label because clients may log URLs. Send
it once, up to 64 UTF-8 bytes, without control characters. Absent, blank,
repeated or invalid labels appear anonymously. BouBou keeps labels in memory
for display only. They never grant access or identify which request to control.

Desktop reports processing and delivery separately from connection and
preparation. An idle session or an upload still defers maintenance.
When another process owns port 2682, Desktop reports its API activity as
unknown. Game Link keeps running. Desktop retries and serves new requests
once the port is free.

## Plain generation

`POST /api/generate` runs one prompt on a ready model without opening a
Realtime session. The route sits at the listener root outside `/v1`, is
advertised in `GET /v1/capabilities` as `generation.path` and honors
`--apis generation`. It uses the same Runtime rendering, sampling defaults,
context checks and admission as a one-turn `boubou run` command. It follows
the listener's authentication, `app_name` and cancellation rules. It has no
history, system prompt, tools, chat route or model management operations.

Send a JSON object with unique keys (`model`, nonblank `prompt`, optional
`backend` and optional boolean `stream`). Unsupported keys or values return
`400 invalid_request`.

For one buffered JSON object, set `"stream":false`.

```sh
curl -sS http://127.0.0.1:2682/api/generate \
  -H 'Content-Type: application/json' \
  -d '{"model":"qwen3.5:2b","prompt":"Explain gravity","stream":false}'
```

Example `200 OK` response (`Content-Type: application/json` and
`Boubou-Backend`).

```json
{"model":"qwen3.5:2b","response":"Gravity is the attraction between masses.","done":true,"done_reason":"stop"}
```

Omitting `stream` or setting `"stream":true` returns `200 OK` with
`Content-Type: application/x-ndjson`, `Boubou-Backend` and ordered
`{"model":"…","response":"…","done":false}` chunks followed by
`{"model":"…","response":"","done":true,"done_reason":"stop"}` (or
`"length"`). Both modes echo the requested `model` value.

An empty stream or one ending without `done:true` never implies success.
Errors before the first output return JSON with `x-should-retry: false`,
including `400 invalid_request` (blank or context-overflowing `prompt`),
`400 unsupported_model`, `400 unsupported_backend`, `409 busy`,
`500 inference_failed`, `503 missing_files`, `503 insufficient_capacity`,
`503 runner_unavailable`, `503 shutting_down` and `504 runner_timeout`. Once
streaming starts, a failure closes the connection without a final chunk or a
`done:true` record.

## Standalone speech

In another terminal on macOS or Linux, list the models and voices, synthesize
a WAV and transcribe it. A Linux file-only service needs no GPU or audio device.

```sh
api=http://127.0.0.1:2682/v1
curl -sS "$api/models"
curl -sS "$api/audio/voices?model=pocket-tts:english_2026-10"
curl -fsS "$api/audio/speech" -H 'Content-Type: application/json' \
  -d '{"model":"pocket-tts:english_2026-10","voice":"alba","input":"The ferry is here."}' \
  -o ferry.wav
curl -sS "$api/audio/transcriptions" -F model=whisper-base -F language=en -F file=@ferry.wav
```

When saving a WAV, `-f` hides the error body. Use the
[reading example](#desktop-preparation) to show it.

Check `operations.<operation>.default_backend` and the list of `backends` in
`GET /v1/models`. Add `backend` to the JSON, form or voice query to require
a particular implementation. For example, add `-F backend=whisper.cpp`
to the transcription request. The same hardware default applies to direct
Rust calls, file requests, Realtime and Game Link. A missing file, an
unsupported voice or a busy worker never changes the selection.
See [models and backends](../engines/README.md#models-and-backends) for examples.

Successful native audio requests return `Boubou-Backend`. Speech also returns
`Boubou-Voice` for a built-in voice. To specify a language, use a
`language` code offered by that voice in `GET /v1/audio/voices`.
When omitted for Qwen3-TTS, the model uses the text and selected speaker.
For Qwen3-TTS CustomVoice, a passage of up to 160 characters has a generation
limit of 28.8 seconds or 0.64 seconds per character, whichever is longer.
If the model does not finish, the request fails or the stream ends early.
Supertonic uses English when the language is omitted.
Each reading accepts up to 4,096 characters and produces
at most 600 seconds of audio. The default is a buffered WAV.
For raw mono 24 kHz signed little-endian PCM16, set
`"response_format":"pcm"`. Use `"stream":true` for chunked delivery.
When `incremental` is true, playback can begin during inference. Other
bindings finish synthesis first. CustomVoice can produce audio more slowly
than it plays. Buffer the response if uninterrupted playback matters.
Live WAV sizes are `0xffffffff`.
Before output starts, failures return an HTTP error. Afterward, discard a
short body or a stream that lacks its final chunk. Disable automatic retries.

Transcription accepts WAV, FLAC, MP3 and Ogg (Vorbis or Opus) up to 25 MiB and
600 seconds. Omit `language` for automatic detection among the binding's
`automatic_language_codes`. For a hint, send one of its `language_codes`.
An empty list means the binding takes no hint.
With `response_format=verbose_json`, the result includes duration and
the decoder's language code, or an empty string if it reports none.
For detection, post `model` and `file` as multipart fields to
`/v1/audio/detections`. A backend with `turn_completion: true` returns
`probability`. Other detectors return `segments` with `start_ms` and `end_ms`.
Earshot is built in.

## Voice cloning

Send one multipart request to the same speech endpoint. In
`GET /v1/models`, find the selected `data[].operations.speech.backends[]`
entry. A nonempty `reference_language_codes` list identifies a reference
model. Choose one exact code for both the recording and the new text.

```sh
curl -fsS http://127.0.0.1:2682/v1/audio/speech \
  -F model=qwen3-tts:0.6b-base -F input='The ferry is here.' \
  -F file=@reference.mp3 -F reference_text='We can see the boats from the shore.' \
  -F language=en -o arrival.wav
```

Send each field once in any order. Supply the complete recording each time
(3–30 seconds, up to 25 MiB, 1–8 channels, 1–192,000 Hz). Use WAV, FLAC,
MP3, Ogg (Vorbis or Opus) or M4A (one mono or stereo AAC-LC track).
BouBou checks the bytes and decodes compressed audio in memory. Check
`speech.reference_input_formats` in `GET /v1/capabilities`. If absent on
a server offering voice cloning, send WAV. An unsupported or invalid recording
returns `400 invalid_audio`. A cut at a whole frame can be undetectable
when the recording has no declared length.

All other fields are UTF-8 text. The transcript must match the recording
and contain 1–500 Unicode code points after trimming. The new text must be nonblank.
Its 4,096-code-point limit includes whitespace. Both fixed and chunked
requests allow 26 MiB including form overhead or 64 KiB for built-in JSON.

The same output options apply. For example, add `-F response_format=pcm
-F stream=true` for chunked PCM. Valid form controls are `true` or `false`
for `stream`, a number equal to 1 for `speed`, `audio` for `stream_format`
and blank `instructions`. Use a built-in or pinned speech model for
`GET /v1/audio/voices`, Realtime or Game Link. These interfaces do not
accept a reference recording. Sending the wrong input kind returns
`unsupported_model` before backend selection.

Apps handle recording, consent, storage and sharing. Call transcription
separately if needed. BouBou runs the selected speech model, retires the
reference worker after every request and keeps no reusable voice.

**Breaking changes in API revision 2.** The URL prefix stays `/v1`.
Replace registration and withdrawal with the request above. Remove
voice IDs for recordings, voice keys and consent fields from requests.
The editor, `clone`, `voices`, `--voices-dir` and `BOUBOU_VOICES_DIR`
are retired. Existing files stay on disk.

## Realtime

Connect a native WebSocket client to a running service. This example uses
the same recognizer and voice as the file requests.

```text
ws://127.0.0.1:2682/v1/realtime?stt=whisper-base&llm=Qwen3.5-4B-Q4_K_M&tts=pocket-tts:english_2026-10
```

Omit unused stages. For text alone, send only `llm`. To require
a backend, add `stt_backend`, `llm_backend` or `tts_backend` alongside its
model. For pinned stages, prepare full `bb1.` pins first and pass their short
`bd1.` IDs in the query string. BouBou checks credentials, stored records,
model selection and memory limits before upgrading (returning
`503 missing_files` for a missing record, `503 insufficient_capacity` when
capacity is exceeded or `503 runner_unavailable` when a memory check fails).
Downloads and loading happen after the upgrade.
Wait for `session.created` and check the models and backends in its
`session` object. Reconnect to change them.

With `tts`, add `voice=marius` to open directly with that built-in voice.
Choose an ID from `GET /v1/audio/voices` for the selected model and backend.
Omitting `voice` requires the default voice. An offline session fails if
that voice is missing. Check `session.audio.output.voice` in `session.created`.
Use `session.update` to select another voice on the same backend.

During startup the service answers pings and queues at most 64 data messages
totaling up to 64 KiB. Overflow closes the connection with code 1009.
If startup fails, the service sends an `error` event and closes
with code 1011. For example, missing offline weights give `missing_files`
and the affected stage in `error.param`. No session starts in that case.
A connection becomes usable only after `session.created` flushes and stays
connected while idle.

After `session.created`, each message can hold up to 2 MiB. Conversation
edits and new questions sent during a reply wait for it to end. A session
queues up to 64 requests totaling 4 MiB and refuses more with
`input_too_long` and `error.param` set to `request`. You can still interrupt
a reply and report playback. A larger message closes the connection with
code 1009. Check `realtime.max_message_bytes` and `max_queued_bytes` in
`GET /v1/capabilities`.

If a `session.updated` reply would exceed the 4 MiB write buffer, it still
confirms the update and its position. It omits the copies of `instructions`,
`stop_note`, `tools` and `tool_choice`. The settings remain in effect.

With `stt`, choose the activity detector and turn completion model
independently. Add `vad=silero-vad:5&vad_backend=onnxruntime` to replace
the built-in Earshot detector. Add `turn=smart-turn:3.2&turn_backend=onnxruntime`
to check for a completed turn when speech gives way to silence. Both
backend fields are optional. Without `turn`, silence alone ends the turn.
Smart Turn evaluates the last eight seconds at most once per silence.
To include a frame the detector marked as speech, Smart Turn limits
`silence_duration_ms` to 7,984 with Earshot or 7,968 with Silero.
If the speaker has more to say, the session waits for more speech or
a manual action. Setting `turn_detection` to null bypasses both detectors.
A manual commit bypasses the completion check. Whisper still uses Earshot
to find speech within each submitted recording, just as it does for files.

Send each line below as one text message. Wait for `session.updated` before
the first turn. An invalid update leaves the previous settings in effect.

```jsonl
{"type":"session.update","session":{"instructions":"Answer in one short English sentence.","audio":{"output":{"voice":"alba"}}}}
{"type":"response.create","event_id":"q1","response":{"user_text":"When do leaves turn yellow?"}}
```

### Compose a reply

Put everything one reply needs in `response.create`.

| `response` | Result |
| --- | --- |
| `{"user_text":"Where are we?","context":[…],"tools":[…]}` | Add the question and answer it. The optional `context` items inform this reply without entering history. |
| `{}` or no `response` | Answer the latest unanswered input, including a manual commit still being recognized. You can add `context` and `tools` now. |
| `{"after":"p_7","context":[…]}` | Continue from that position without a new question. |
| `{"after":"p_7","say":"We arrived."}` | Deliver the line as speech or text. Skip generation. With an LLM the conversation keeps the delivered words. |
| `{"conversation":"none","say":"Inventory full."}` | Use the selected output without adding to the conversation or changing its position. |
| `{"input":[…]}` | Replace history for one generation. Its answer stays in the conversation. |
| `{"conversation":"none","input":[…]}` | Generate with no dialogue, inherited instructions, reply language or tools. Keep the sampling defaults, token budget and selected voice. Output defaults to text. |

Use ordered message items in `context` and `input`, for example
`{"type":"message","role":"user","content":[{"type":"input_text","text":"The door is open."}]}`.
Use one content part per message. A system message can only lead a complete
`input`. Record a message with `conversation.item.create` or `link.record`.
An isolated request omits `after`. Give `say` a nonblank line and any output
options. An isolated line keeps the selected voice and output modality and
ignores the dialogue's language instruction. Synthesis accepts up to 4,096
characters.

- **Continue from a position.** `session.position` identifies the state of
  the conversation at opening. Recorded input, conversational replies and
  corrections return the next `position`. On `response.done` read
  `response.position`. Also handle `conversation.position.updated` with its
  top-level `position`, for example after Stop. Send the saved value as `after`
  for delayed work. If the conversation has changed since, the request is
  refused with `stale_position`. Unchanged playback and private replies leave
  the position alone.
- **Follow a request.** Give each outstanding reply a distinct `event_id`.
  `response.created` and `response.done` return it as `request_id`. Streamed
  parts carry the `response_id`. A refusal has that original ID in `error.event_id` and
  leaves history unchanged. An admitted reply ends in one `response.done`.
  Check `response.status` and `response.status_details`. If the encoded
  result cannot fit the 4 MiB write buffer, expect `result_too_large`
  with no calls. Earlier input can still be committed.
- **Handle a busy session.** A question in `user_text` or a complete `input`
  waits its turn. So does a supplied line with `conversation: "none"`.
  During generation or synthesis, a guarded line or continuation can be
  refused with `conversation_already_has_active_response`.
  Queued playback does not block them. After a failed or refused question,
  send new words. A bare `response.create` never falls back to an older question.
  Queued requests keep their settings. An automatic reply rechecks the
  latest tool choices before generation.

### Speech, tools and history

- **Transcribe a single clip.** Send `input_audio.transcribe` with an `event_id`
  and `audio` containing 32 ms to 30 seconds of base64 mono PCM16, little-endian
  at the session input rate. Expect `conversation.item.input_audio_transcription.completed`
  with `transcript`, the matching `request_id` and `language` (null when
  unreported). An empty recognition fails with `no_speech`. This skips
  turn detection and leaves a buffered turn and the conversation untouched.
  Even with all three models loaded, the app decides whether to reply.
- **Listen continuously.** Send `input_audio_buffer.append` events with
  base64 little-endian PCM16 in `audio`. Use mono 24 kHz by default. Set
  either direction to 16 kHz in its `audio/pcm` format if needed. Limit
  each turn to 30 seconds. If pending audio exceeds that duration during detection, BouBou
  reports `audio_too_long`. Send `input_audio_buffer.clear` before resuming.
  A malformed chunk invalidates the current capture. Automatic detection
  resumes after a pause. In manual mode, clear the buffer or wait for the
  failed commit before sending fresh audio. Each committed turn keeps its
  Whisper language hint from `session.audio.input.transcription.language`.
  By default Earshot interrupts on speech and ends the turn after 480 ms
  of silence. With an LLM, the final transcript starts a reply. Set
  `interrupt_response` and `create_response` independently in
  `session.audio.input.turn_detection` with `"type":"server_vad"`.
  A partial update keeps the other controls and any active utterance.
  A null control restores its default. Leave room in the turn for the
  requested prefix, speech and closing silence. For speakers who pause
  mid-sentence, a longer silence such as 1,280 ms can reduce early replies
  at the cost of a longer wait.
- **Commit manually.** Set `session.audio.input.turn_detection` to `null`.
  Append at least 32 ms of audio and send `input_audio_buffer.commit`.
  An optional `after` guards this commit. A stale commit discards its own
  clip. Once `input_audio_buffer.committed` arrives, cancelling the reply
  leaves recognition intact.
  With an LLM, the commit records the words. Send `response.create` for a
  reply. It waits for recognition. With STT alone, the transcript is final.
- **Play and interrupt.** Decode each `response.output_audio.delta` as
  base64 PCM16. Pocket can start on a sentence while Qwen continues. On
  `input_audio_buffer.speech_started` with interruption enabled, stop the
  player and discard its queue. For an explicit stop, clear the player
  and send `response.cancel` with `stopped: true` and no ID.
  Do this even after `response.done` if audio is still queued. Add a
  `request_id` to cancel one pending clip or reply, or `response_id` for a
  created reply. For each stopped item, send
  `conversation.item.truncate` with `item_id`, `content_index: 0` and the
  actual `audio_end_ms`, including zero for unplayed items. Use the delta's
  `sample_rate_hz`. Round partial milliseconds down and a full drain up.
  A correction can follow cancellation. A playback position alone updates
  the heard prefix. Set `stopped: true` on the correction if it also
  reports an explicit stop.
  Without a report BouBou estimates playback time. Within a sentence,
  the last whole word is an estimate. Committed user
  input survives cancellation. A stop while input is still
  being recognized prevents a reply without marking that input cancelled.
  Use `stopped: false` to cancel without marking the request. This is the
  default while the user is speaking.
- **Optional stop wording.** BouBou adds no text by default. With an LLM,
  set `session.stop_note` to the exact text you want before the next question
  after an explicit stop of a spoken reply before any words were heard.
  This user-role note appears only in the model prompt. It counts toward
  the budget. A direct retry, a passive interruption, a text reply and a
  reply with a heard prefix skip it. Each request uses its session setting
  for all retained turns. Omit the field to keep it. Send `null` or a blank
  string to clear it.
- **Use tools.** Choose a model with function support. A [text-only GGUF](../runtime/models/README.md#gguf-text)
  rejects tool offers, required calls and function exchanges before dispatch.
  An empty tool list with `"auto"` or `"none"` is valid. Supply function definitions in `session.tools` or with one
  response. Set `tool_choice` to `"auto"`, `"none"`, `"required"` or a named
  function. Read completed `function_call` items only in `response.output`
  of `response.done`. A successful generation can return the whole verified
  batch even if synthesis fails (`status: "failed"`,
  `status_details.error.param: "tts"`). Cancellation, incomplete generation
  and an invalid call leave no proposals. Check each proposal against the
  current state before acting. BouBou needs no result and starts no follow-up.
  To share an outcome, put the whole exchange in `context` or `input`, or
  record it with `conversation.item.create`. List every call, then one output
  per `call_id`. History keeps, trims and deletes the exchange as one item.

  ```json
  {"type":"function_exchange","items":[
    {"type":"function_call","call_id":"call_1","name":"look","arguments":"{\"room\":\"kitchen\"}"},
    {"type":"function_call_output","call_id":"call_1","output":"The key is under the blue cup."}
  ]}
  ```

- **Choose the reply.** Set `temperature` and `top_p` on the session or
  one response. Qwen defaults to greedy decoding at temperature zero.
  Use a positive temperature to sample with `top_p` (default 1).
  An explicit `session.reply_language` adds a language
  instruction. For example, use `"zh"` with `"output_modalities":["text"]`.
  Spoken replies must also suit the selected voice. Pocket English
  accepts `"en"`. Set `reply_language` to null to clear the instruction.
- **Manage history.** Automatic truncation removes whole old turns and
  reports deletions. Set `session.truncation` to `"disabled"` to reject
  overflow instead. To add input without a reply, use
  `conversation.item.create` with an optional `after`.

**Breaking changes in API revision 3.** Function calls no longer have their
own events. Replace separate `function_call_output` items with a complete
`function_exchange`. A request with `"conversation":"none"` requires `input`
or `say`. To hear isolated generation, select TTS and request `"output_modalities":["audio"]`.
Read the confirmed budget from `session.context_budget`.

### Choose a context budget

Built-in Qwen models default to 8,192 tokens for the prompt and reply,
including 1,024 reserved for the reply. For built-ins, check
`operations.generation.backends` in `GET /v1/models` for the defaults,
`context_tokens` ceiling and `max_prompt_bytes` request limit.

Stored IDs are unlisted. Check `session.context_budget` for the current
budget. A GGUF text model can have a smaller trained context. To change
the budget, send both limits in a single update.

```json
{"type":"session.update","session":{"context_budget":{"total_tokens":33002},"max_output_tokens":512}}
```

Wait for `session.updated` and check `session.context_budget`. Omit the
budget to keep it or send `"context_budget":{}` to reset it. A response
can override `max_output_tokens`. In either scope a null limit restores the
model default. `"inf"` allows the reply to use the remaining tokens after
counting the prompt.

An invalid range, a prompt that cannot fit or insufficient memory rejects
the update without changing the session. Look for `invalid_value`,
`input_too_long` or `insufficient_capacity`. For an invalid range, the error
includes `minimum` and `maximum`. Reducing the budget can
release memory. Internal cache alignment gives the app no extra tokens.

## Capacity, deadlines and recovery

Runtime reserves the whole selection before launching its workers. File
jobs can run alongside live sessions when memory permits. They share
verified files and keep separate workers. Standalone requests read the
current memory limit, so raising it needs no restart.

On Linux, every worker sharing the reservation directory counts toward
host RAM. Each finite cgroup v2 limit covers its own subtree. BouBou
checks the service before launch and the running worker on reuse or
context growth. If it cannot verify where a peer runs, it keeps the
peer's reservation in the calculation.

Before output starts, a busy worker or lock returns `409 busy`. Missing
offline assets return `503 missing_files`. Insufficient memory returns
`503 insufficient_capacity`, except that setup reports an over-budget
selection as `503 runner_unavailable`. A failed memory check also returns
`503 runner_unavailable`. In a live Realtime session it reports
`inference_failed` or `transcription_failed`. BouBou does not replay the
request. The next one measures again.

Worker reads have a 30-second deadline. Decoder progress counts during long prompt
processing, before the first visible token. Audio jobs in Realtime also
time out after 120 seconds without output, excluding output backpressure.
Game Link also applies `timeout_ms` to background requests. After cancellation,
Runtime waits up to 500 ms for a reset before retiring an unresponsive
decoder. A clean standalone worker can stay idle for five minutes.

Content POST errors (`/api/generate` and audio routes) include
`x-should-retry: false`, exposed through CORS, even before the upload starts
or without the `/v1` prefix.
`100 Continue` only admits the upload.
Never replay content automatically, including after a 408, 409, 5xx or a
lost response. The client may never receive the header and the request
may already have run.

The [WebSocket client](../tests/smoke/smoke_stopped_reply.py) exercises Stop. It checks
the stored prefix separately from what the recognizer and the next answer say.
