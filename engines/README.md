# Local inference

`boubou serve` exposes the same local API on Windows, macOS and Linux.
Desktop starts it on Windows and macOS.
[Server](../server/http.rs) and [Game Link](../game-link/link.rs) both call
[Rust Runtime](../runtime/realtime/mod.rs). Each connection or active mod
owns its session. The app chooses the models, instructions, tools and memory policy.
The native workers below run without Python.

## Start a local server

Use Rust 1.91 or later, CMake, Clang and the platform C++ build tools.
On Ubuntu, the ONNX worker build needs `pkg-config` and `libssl-dev`.
On an Apple silicon Mac use macOS 15 or later and the Xcode Command Line Tools.
For the minimum-version check on that host, use
`RUSTFLAGS="-C target-feature=-fp16" cargo +1.91 check --locked --workspace --all-targets --all-features`.
Use current stable Rust for production builds.
For the Windows GPU build, see the [Windows instructions](windows/README.md).
Build the CLI with the workers you need and keep the binaries together.

```sh
cargo build --locked --release --bin boubou --bin boubou-whisper \
  --bin boubou-llama --bin boubou-pocket --bin boubou-onnx --bin boubou-candle
target/release/boubou serve --headless
```

For NVIDIA generation on Linux, build the host and its worker together
with CUDA 13 and a compatible driver. Enable both features below. Cargo's
`--all-features` enables the host probe alone. Speech and recognition stay on CPU.

```sh
cargo build --locked --release -p boubou -p boubou-llama \
  --features boubou-runtime/cuda,llama-cpp-2/cuda
```

The service listens on loopback port 2682 and loads no models at startup.
Use `--apis` with any comma-separated selection of `speech`, `transcription`,
`detection` and `realtime`. For example, `--apis realtime,transcription` offers
Realtime with all its stages and separate file transcription. Use
`--apis speech` for both speech inputs. A full list and an omitted list
enable the same operations. Default service reuse requires all four
operations and `api_version` 3.

On macOS and Linux, `--headless --lan` allows authenticated
HTTPS and WSS on a private network. Use `--require-key` to require the key
for all local clients as well. The Unix default trusts native loopback clients,
including other local users. Browser clients always need the key.
For a browser WebSocket, offer `realtime` and `openai-insecure-api-key.<key>`
as subprotocols.

Windows accepts only a keyed loopback request with the listener's exact
`Host` and a matching `Origin` if present. Use the `127.0.0.1` address
printed by the service and send `Authorization: Bearer <key>` with the key
from the indicated file. The Windows service uses verified local assets.
Run `boubou pull MODEL` to prepare any missing ones before starting work.

## Standalone speech

In another terminal on macOS or Linux, list the models and voices, synthesize
a WAV and transcribe it. A Linux file-only service needs no GPU or audio device.

```sh
api=http://127.0.0.1:2682/v1
curl -fsS "$api/models"
curl -fsS "$api/audio/voices?model=pocket-tts:english_2026-10"
curl -fsS "$api/audio/speech" -H 'Content-Type: application/json' \
  -d '{"model":"pocket-tts:english_2026-10","voice":"alba","input":"The ferry is here."}' \
  -o ferry.wav
curl -fsS "$api/audio/transcriptions" -F model=whisper-base -F language=en -F file=@ferry.wav
```

Check `operations.<operation>.default_backend` and the list of `backends` in
`GET /v1/models`. Add `backend` to the JSON, form or voice query to require
a particular implementation. For example, add `-F backend=whisper.cpp`
to the transcription request. The same hardware default applies to direct
Rust calls, file requests, Realtime and Game Link. A missing file, an
unsupported voice or a busy worker never changes the selection.

| Operation | Native model ID | Backend | Result |
| --- | --- | --- | --- |
| Detection | `earshot:1.2` | `earshot` | Speech spans from a mono 16 kHz PCM16 WAV |
| Detection | `silero-vad:5` | `onnxruntime` | Speech spans from the same WAV format |
| Detection | `smart-turn:3.2` | `onnxruntime` | Turn completion probability from the last eight seconds |
| Transcription | `whisper-tiny`, `whisper-base`, `whisper-large-v3-turbo` | `whisper.cpp` | Final text with an optional language hint |
| Transcription | `parakeet-tdt-0.6b-v3` | `onnxruntime` | Final text with automatic language detection |
| Generation | `Qwen3.5-4B-Q4_K_M` and other listed checkpoints | `llama.cpp` | Text deltas and completed function calls |
| Speech | `pocket-tts:english_2026-10` | `xn` | English speech in the selected voice, default `alba` |
| Speech | `phonon:31m-en` | `xn` | Incremental English speech, default `Zoey` |
| Speech | `mms-tts:eng` | `onnxruntime` | English speech, voice `eng` |
| Speech | `supertonic:3` | `onnxruntime` | Multilingual speech, default `M1` |
| Speech | `kokoro:82m` | `onnxruntime` | Each voice lists its own languages |
| Speech | `kitten-tts:mini-0.8` and other listed Kitten checkpoints | `onnxruntime` | English speech |
| Speech | `chattts:en` | `onnxruntime` | English and Mandarin Chinese, voice `314`. Mixed passages can lose English words. |
| Speech | `qwen3-tts:0.6b-customvoice` and `qwen3-tts:1.7b-customvoice` | `candle` | Incremental speech with a stock voice |
| Speech | `omnivoice:0.6b` | `candle` | Stock voice |
| [Voice cloning](#voice-cloning) | `qwen3-tts:0.6b-base`, `qwen3-tts:1.7b-base`, `voxcpm2:2b`, `omnivoice:clone` | `candle` | Speech from a recording and its transcript |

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
and blank `instructions`. Only built-in models support `GET /v1/audio/voices`,
Realtime and Game Link. Sending the wrong input kind returns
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
model. BouBou checks credentials, model selection and physical memory
before upgrading. Downloads and loading happen after the upgrade.
Wait for `session.created` and check the models and backends in its
`session` object. Reconnect to change them.

With `tts`, add `voice=marius` to open directly with that built-in voice.
Choose an ID from `GET /v1/audio/voices` for the selected model and backend.
Omitting `voice` requires the default voice. An offline session fails if
that voice is missing. Check `session.audio.output.voice` in `session.created`.
Use `session.update` to select another voice on the same backend.

During startup the service answers pings and queues at most 64 data messages
totaling up to 64 KiB. Overflow closes the connection with code 1009.
If a model fails to load, the service sends an `error` event and closes
with code 1011. For example, missing offline weights give `missing_files`
and the affected stage in `error.param`. No session starts in that case.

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
- **Use tools.** Supply function definitions in `session.tools` or with one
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

Qwen defaults to 8,192 tokens for the rendered prompt and reply together,
with 1,024 reserved for the reply. Check `operations.generation.backends`
in `GET /v1/models` for the selected binding's defaults, `context_tokens`
ceiling and `max_prompt_bytes` limit on the serialized worker request.
For a different budget, send both limits in a single update.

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

See the [HTTP and handshake contract](../server/http/openapi.json) and
[WebSocket client](smoke_stopped_reply.py). The client checks the stored
prefix separately from what the recognizer and the next answer say.

## Game Link

On macOS and Windows, a mod exchanges two local files with the desktop app.
Upgrade Desktop and the mod's Lua client together to use Game Link v3.
Start with the [Lua client and four runnable examples](../game-link/lua/README.md).
The client handles files, timing, cancellation and recovery.

In this sketch, `app` stands for your own checks and effects.

```lua
local BouBou = require("BouBouDemo/BouBou")
local link = BouBou.open({
    game = "projectzomboid",
    stt = "whisper-base", llm = "Qwen3.5-4B-Q4_K_M",
    tts = "pocket-tts:english_2026-10", voice = "alba"
})

function link.onTranscript(press, words)
    if link.current(press) and app.valid(press.state) then
        link.reply({ source = press, user_text = words, tools = app.tools(press.state) }, press.state)
    end
end

function link.onDone(request, result)
    -- This app requires a successful reply before considering any action.
    if not result.completed then return end
    for _, call in ipairs(result.calls or {}) do
        if link.current(request) and app.allows(request.state, call) then
            app.run(call.name, BouBou.json.decode(call.arguments))
        end
    end
end

-- Call every frame, including while paused. Scan code 66 is F8.
link.tick(unixMilliseconds, paused, { key = 66 }, keyIsDown, app.snapshot)
```

In Project Zomboid, the client uses mod storage and BouBou finds every mod.
For another app, create `~/.boubou/apps/<id>`, pass that folder as the second
argument to `BouBou.open` and set `game` to the same ID. Use up to 64 lowercase
ASCII letters and digits in groups separated by `.`, `_` or `-`. One app is active
at a time. Others report `busy`.

### Set up a game session

Select any nonempty combination of `stt`, `llm` and `tts`. Each works alone.
Optional fields are the matching `*_backend`, `voice`, `language` for
recognition, `instructions`, `stop_note`, `context_budget`, `max_output_tokens`,
`temperature`, `top_p`, `truncation`, `reply_language` and
`output_modalities`, with the same meanings as in Realtime.

Wait for `link.state.ready`. `state.session` then confirms the requested models
and effective parameters without echoing prompts or tools. Until then,
`state.status` reports `setup`, `loading`, `busy`,
`waiting_for_memory`, `missing_files`, `paused` or `failed`. A refused
configuration has a `code` and `field`. To change the selection, replace
the link with a new one.

`state.voice` reports input availability. During a hold, `state.mic` gives
its `request` and `status`. Check `state.playback` separately. A provisional
`state.caption` provides the current `request` and `text`.

### Send requests

| Call | Effect |
| --- | --- |
| `link.reply(options, state)` | Request a reply with the [Realtime response fields](#compose-a-reply). Offer `tools` each time. The default is none. Your `state` returns in `request.state`. |
| `link.say(line, options, state)` | Speak or caption a line. Use `{ conversation = "none" }` for an announcement outside dialogue. |
| `link.record(options, state)` | Add `user_text` or an `item` to the conversation without a reply. Requires an LLM. |
| `link.cancel(request)` | Cancel one press or reply. |
| `link.stop()` | Silence output and cancel earlier presses and replies. Recorded input stays. |

`reply`, `say` and `record` return a request, or `nil` and an error code.
Use `BouBou.json.array()` for an empty list in a schema. By default a matched
press interrupts immediately, even if recognition later finds no speech.
An unguarded `user_text` interrupts after settings validation, before token
counting. Set `interrupt_response = false` at open to queue questions instead.
A hold that overlaps device playback then returns `busy` on `playback`, even
if playback ends before key verification. A gap between chunks of one
item still counts as playback. During capture, new audio waits for release.

- `onDone(request, result)` reports how a request ended, including refusals
  and presses without words. Check `status`, `code` and `field`. As on
  WebSocket, a synthesis failure (`status == "failed"`, `field == "tts"`)
  can carry verified `calls` even though `completed` is false. Decide whether
  the action needs speech or confirmed playback. The example skips failures.
  Stopped and superseded requests do not call it.
- `onPlayback(event)` gives the final `status` and an estimated `text` prefix,
  even after a stop. When `text` is absent, check `code` and `field`.
  `onInput` and `onRecorded` confirm conversation input.
- `onLost(reason, requests)` means the outcome of those requests is unknown.
  Check the game state. The client starts a new session and never repeats them.

Act only after rechecking the target, permissions and current state. Stop
cannot undo an action. No result is owed to BouBou. Include fresh facts or a
[complete exchange](#speech-tools-and-history) in the next request if useful.

For a private decision, send `conversation = "none"` with `input`. Add
`background = true` for an idle text request. It can offer tools. It cannot
consume a press, change dialogue or play audio. Its deadline (30 seconds or
`timeout_ms`) covers queueing through terminal validation. Expiry returns
`timeout` on `timeout_ms`. Foreground work can cancel it without retry.
Recheck freshness in the callback. To speak an
accepted result, submit a separate `say`.

### Hold to talk

Select `stt`. Pass the key to `link.tick` only while the player may talk,
as `{ key = scanCode }` or `{ mouse = 1 }` to `{ mouse = 5 }`. Add 128 to the
scan code of an extended key. Wait for `state.armed`. The last argument to
`tick` runs at the press and its result becomes `press.state`.

Release to submit the audio. `onTranscript(press, words, language)` gets the
language when the recognizer reports one. Silence can end in `no_speech`.
The transcript stays out of the conversation and authorizes nothing. Ignore
it or, while `link.current(press)` holds, pass it once as `source` to `reply`,
`say` or `record` within five seconds. A newer question retires an older
source even with `after`. Recording a tool exchange alone leaves it intact.

At 30 seconds of confirmed hold, macOS and Windows end capture and submit
the valid clip once. The optional `onCaptureLimit(press)` callback runs
before the transcript or failure, even if recognition must wait. Release
before pressing again. Losing focus, access, timing or the device during
capture discards the clip.

If a reply begins without a speaker, it stays text-only. Playback can resume
on the next reply. Losing the device during playback cuts the unheard audio.

The game must have focus and the player must allow microphone access.
On macOS, for a shared mailbox at `~/.boubou/apps/<id>`, the signed app bundle must
have the same ID and set `BouBouGameLink` to true in its `Info.plist` to
use the microphone. [Known games](../game-link/link/mailboxes.json)
use their registered executable identity.

### Write another client

The app writes `to_boubou.txt` and reads `to_game.json`. Each file is one
line of ASCII JSON ending in a newline. Start it with `v`, `load`, `pub` and
`host` in that order, without spaces. This opens a session:

```json
{"v":3,"load":"L1","pub":1,"host":"","through":0,"cut":0,"state":{"paused":false},"records":[],"config":{"game":"org.example.game","llm":"Qwen3.5-4B-Q4_K_M"}}
```

1. **Bind.** Use a fresh `load` of up to 64 letters, digits, `-` or `_`. Copy
   `host` from the answer with the same `load`, omit `config` from then on and
   wait for `state.ready`. If the host changes or `state.status` is `reset`,
   open again with a new `load`. Never resend old requests.
2. **Publish.** Rewrite the file in place with a higher `pub` at least once a
   second. After two seconds without an update the talk key is revoked. After
   five the session ends. On Windows, replacing the file can interrupt a hold.
3. **Exchange records.** Number them from 1 in `seq` and repeat each unchanged
   until the peer's `through` reaches it. Set your `through` to the last
   record received without a gap. This confirms receipt only. Results name
   your record in `request`. Send `reply`, `record`, `cancel`, `press` or
   `report`. Expect `input`, `capture_limit`, `transcript`, `recorded`, `done`
   and `playback`. A `capture_limit` names the original press in `request`.
   Keep waiting for its `transcript` or `done`.
4. **Stop.** Raise `cut` to the last published `seq`. Never lower it.
5. **Arm the key.** With `stt`, set `state.key` and increase `state.input`
   from 0 at first and after every pause or key change. Echo `state.grant`
   and wait for `state.armed`. A `press` carries `key`, `grant` and the times of
   the last frame up (`up`) and first frame down (`at`) in Unix milliseconds.
   A transcript can arrive after a newer input. Return a press as `source`
   only while its sequence matches `state.source` and the grant still holds.

The app file can hold 4 MiB and the host file 128 KiB. A result too large
for the host file fails with `result_too_large` and no calls. See the
[Lua client](../game-link/lua/BouBou.lua) and [file format](../game-link/link/protocol.rs).

## Verify or extend a native model

`boubou list` shows IDs for `boubou pull MODEL` and `boubou doctor MODEL`.
Pull each model the app will request, then run `boubou serve --offline`.
Set `BOUBOU_HOME` to choose a CLI cache. `pull` fetches missing files from
Hugging Face. `doctor` verifies locally. Both accept `--backend` and, for
speech, `--voice`. Run `boubou pull pocket-tts:english_2026-10 --voice marius`
to prepare that voice. Neither command runs inference.

1. **Declare the binding.** Add a compatible export to the hardware order
   in the [speech](../runtime/models/catalog.rs) or
   [recognition and generation](../runtime/models/catalog/native.rs)
   catalog. Use the model's typed asset fields. Pin each file to an
   immutable revision, size and SHA-256. Pocket's tokenizer, voice state
   and weights can come from different revisions. Snapshots in one cache
   reuse a file with the same size and digest. Discovery reads file
   metadata only. `installed` can still be true after same-size corruption.
   For a stock reader, `installed` and `loaded` each cover any voice on
   that binding. Check `installed` for the requested voice in
   `GET /v1/audio/voices?model=…` before using it offline.
2. **Verify and load.** [Preparation](../runtime/models/install.rs)
   verifies the selected assets and opens read-only descriptors.
   [Workers](worker.rs) check the bytes they consume. Format checks belong
   with [Whisper](whisper/recognition.rs), [Parakeet](onnx/recognition.rs),
   [Qwen](llama/generation.rs) or [Pocket](pocket/main.rs). For native workers, `loaded` means the
   worker has opened the model and reported readiness.
3. **Exercise the public path.** Test discovery, missing or corrupt files,
   incompatible exports, a clean download and offline inference. Compare
   the actual standalone and session selections. Add fixtures beside the
   [asset checks](../runtime/models/catalog/native/assets.rs). A new
   tokenizer, decoder or voice format needs a matching implementation.

Runtime reserves the whole selection before launching its workers. File
jobs can run alongside live sessions when memory permits. They share
verified files and keep separate workers. A busy file worker returns 409.
Insufficient capacity or missing offline assets return 503. Worker reads
have a 30-second deadline. Decoder progress counts during long prompt
processing, before the first visible token. Audio jobs in Realtime also
time out after 120 seconds without output, excluding output backpressure.
Game Link also applies `timeout_ms` to background requests. After cancellation,
Runtime waits up to 500 ms for a reset before retiring an unresponsive
decoder. A clean standalone worker can stay idle for five minutes.
A broken connection never causes automatic replay.

## Verify the service

Run `python3 -B engines/smoke.py target/release/boubou` for an isolated
offline check of authentication, discovery, reference validation, Realtime selection and Earshot.
Only the test client uses Python. The service starts with an empty `PATH`
and a disposable cache.

Use [the file API check](smoke_speech_transcription_api.py) to exercise
Pocket and Whisper together. Supply a private, empty cache and a synthetic
recording of “Hello. Dinner is ready.” The check verifies the selected
backends, downloaded files, offline restart, streamed audio and transcription.

```sh
python3 -B engines/smoke_speech_transcription_api.py \
  --boubou "$PWD/target/release/boubou" --cache /absolute/path/to/cache \
  --wav /absolute/path/to/words.wav
```
