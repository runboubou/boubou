# Realtime

One WebSocket connection runs one session with any combination of recognition (`stt`), generation (`llm`) and speech (`tts`). The app owns instructions, tools, memory and effects.

Start a host and check its readiness with the [Server guide](../README.md). See the [HTTP contract](../openapi.json) for authentication, query fields and upgrade errors.

- [Open a session](#open-a-session)
- [Client events](#client-events)
- [Compose a reply](#compose-a-reply)
- [Speech, tools and history](#speech-tools-and-history)
- [Choose a context budget](#choose-a-context-budget)
- [Limits and recovery](#limits-and-recovery)

## Open a session

Connect over WSS with the [account certificate and key](../README.md#connect-from-the-same-account). Name each stage the app needs. A text chat needs only `llm`.

```text
wss://127.0.0.1:2682/v1/realtime?stt=whisper-base&llm=Qwen3.5-4B-Q4_K_M&tts=pocket-tts:english_2026-10
```

| Query field | Use |
| --- | --- |
| `stt`, `llm`, `tts` | A built-in name, short alias or prepared `bd1.` ID. Full `bb1.` pins are rejected. |
| `stt_backend`, `llm_backend`, `tts_backend` | Require a backend for a named stage. |
| `voice` | With `tts`, open with this voice from `GET /v1/audio/voices`. Without it, the session requires the model's default voice. |
| `vad`, `vad_backend` | Replace the built-in Earshot activity detector, for example with `vad=silero-vad:5&vad_backend=onnxruntime`. Requires `stt`. |
| `turn`, `turn_backend` | Check for a completed turn when speech gives way to silence, for example with `turn=smart-turn:3.2&turn_backend=onnxruntime`. Requires `stt`. Without it, silence alone ends the turn. |

The server checks credentials, records, selection and memory before upgrading. It can return `503 missing_files` for an absent or corrupt record, `503 insufficient_capacity` if the selection exceeds capacity, or `503 runner_unavailable` for unsupported hardware or a failed memory check. Loading happens afterward, along with downloads on hosts that allow them. Wait for `session.created`, then check the models, backends and `audio.output.voice` in its `session`. Reconnect to change a model or backend. Use `session.update` to change the voice.

Send each event as one JSON text message. After sending an update, wait for `session.updated` before using the new settings.

```jsonl
{"type":"session.update","session":{"instructions":"Answer in one short English sentence.","audio":{"output":{"voice":"alba"}}}}
{"type":"response.create","event_id":"q1","response":{"user_text":"When do leaves turn yellow?"}}
```

An invalid update leaves every previous setting in effect.

## Client events

Every event accepts a nonempty `event_id`. Direct results return it as `request_id`. A refusal is an `error` event with the ID in `error.event_id`, a stable `error.code` and usually the field to correct in `error.param`.

| Event | Fields | Result |
| --- | --- | --- |
| `session.update` | `session` | `session.updated` |
| `response.create` | `response` | `response.created`, streamed parts, then `response.done` |
| `response.say.append` | `response_id`, `text` | Add text to an [open line](#speak-as-text-arrives) |
| `response.say.end` | `response_id` | Seal the line and speak the remaining text |
| `response.cancel` | optional `request_id` or `response_id`, optional `stopped` | [Check the terminal event](#playback-and-interruption) |
| `input_audio.transcribe` | `audio` | `conversation.item.input_audio_transcription.completed` or `.failed` |
| `input_audio_buffer.append` | `audio` | Speech and transcription events as turns are detected |
| `input_audio_buffer.commit` | optional `after` | `input_audio_buffer.committed`, then a transcription result |
| `input_audio_buffer.clear` | None | `input_audio_buffer.cleared` |
| `conversation.item.create` | `item`, optional `after` | `conversation.item.created` |
| `conversation.item.retrieve` | `item_id` | `conversation.item.retrieved` |
| `conversation.item.delete` | `item_id`, optional `after` | `conversation.item.deleted` |
| `conversation.item.truncate` | `item_id`, `content_index`, `audio_end_ms`, optional `stopped` | `conversation.item.truncated` |

## Compose a reply

Put everything one reply needs in `response.create`.

| `response` | Result |
| --- | --- |
| `{"user_text":"Where are we?","context":[…],"tools":[…]}` | Add the question and answer it. The optional `context` items inform this reply without entering history. |
| `{}` or no `response` | Answer the latest unanswered input, including a manual commit still being recognized. `context` and `tools` are allowed. |
| `{"after":"p_7","context":[…]}` | Continue from that position without a new question. |
| `{"after":"p_7","say":"We arrived."}` | Deliver the line as speech or text without generation. With an LLM, the conversation keeps the delivered words. |
| `{"conversation":"none","say":"Inventory full."}` | Deliver the line without changing the conversation or its position. |
| `{"input":[…]}` | Replace history for one generation. Its answer stays in the conversation. |
| `{"conversation":"none","input":[…]}` | Generate without dialogue, inherited instructions, reply language or tools. Keep the sampling, token budget and voice. Output defaults to text, so request `"output_modalities":["audio"]` to hear it. |

`context` and `input` hold ordered items such as `{"type":"message","role":"user","content":[{"type":"input_text","text":"The door is open."}]}`. Use one content part per message. System messages can only lead `input`.

Use a nonblank string for a complete `say` line. Only output options apply to supplied lines. An isolated line keeps the selected voice and modality and ignores the dialogue's reply language. An isolated request must have `input` or `say` and omit `after`.

### Speak as text arrives

When your app writes the line in parts, open one audio response. For a TTS-only session use `wss://127.0.0.1:2682/v1/realtime?tts=pocket-tts:english_2026-10`. In a text-mode session with a voice, include `"output_modalities":["audio"]` in the response. If BouBou generates the reply, it already speaks by sentence.

Wait for `session.created`. Both this event and `session.updated` report read-only `session.streaming` fields for the selected voice, including stored model IDs. `say:true` means you may append text. `tts:true` means the voice can deliver audio while a passage is still being synthesized. A voice with `tts:false` delivers each passage once it is ready.

```jsonl
{"type":"response.create","event_id":"line","response":{"conversation":"none","say":{"stream":true}}}
```

Wait for `response.created` with `request_id:"line"`. Use its `response.id` in place of `r1`.

```jsonl
{"type":"response.say.append","response_id":"r1","text":"The gate "}
{"type":"response.say.append","response_id":"r1","text":"is open. Watch "}
{"type":"response.say.append","response_id":"r1","text":"your step"}
{"type":"response.say.end","response_id":"r1"}
```

Send the spaces you want. The first sentence can play before the last fragment arrives. End flushes the tail even without punctuation. A spoken line can contain up to 4,096 characters in total. To keep it in dialogue, replace `"conversation":"none"` with the current `after` position.

Append and end need no acknowledgements. Read the [usual events](#follow-a-reply) as you write. End or cancel every line, even if the writer stops early. Later questions can wait behind it. An invalid fragment for the open line or an end with nothing speakable fails the response with `invalid_request`. Excess text fails with `input_too_long`. A different ID or a write after end returns `response_not_found`. Stop writing on error or cancellation.

### Continue from a position

A position identifies one state of the conversation. Read it from `session.position` at opening, from `response.position` in `response.done` and from the `position` of recorded input and corrections. Also handle `conversation.position.updated`, for example after Stop.

Send the saved value as `after` with delayed work. If the conversation has changed since, the request is refused with `stale_position`. Unchanged playback and isolated replies leave the position alone.

### Follow a reply

Give each outstanding reply a distinct `event_id`. `response.created` and `response.done` return it as `request_id`. Streamed parts carry `response_id`.

| Output | Streamed event |
| --- | --- |
| Text | `response.output_text.delta` |
| Speech | `response.output_audio.delta` |
| Words being spoken | `response.output_audio_transcript.delta` |

Each `response.created` is followed by exactly one `response.done` while the connection stays open. Check `response.status` (`completed`, `failed`, `cancelled` or `incomplete`) and `response.status_details`. A refused reply leaves history unchanged.

### Handle a busy session

`user_text`, a complete `input` and an isolated `say` wait for the current reply. A line or continuation guarded by `after` can be refused with `conversation_already_has_active_response` during generation or synthesis. Queued playback does not block it.

Queued requests keep the settings they were sent with. An automatic reply rechecks the latest tool choices before generation. After a failed or refused question, send new words. A bare `response.create` never falls back to an older question.

## Speech, tools and history

### Audio input

Send base64 mono little-endian PCM16 in `audio`. The default rate is 24 kHz. For 16 kHz, set `rate` in that direction's `audio/pcm` format under `session.audio.input.format` or `session.audio.output.format`. Set a Whisper language hint in `session.audio.input.transcription.language`. Each committed turn keeps its hint.

**One clip.** Send `input_audio.transcribe` with 32 ms to 30 seconds of audio. The result carries `transcript`, `request_id` and `language`, which is null when unreported. An empty recognition fails with `no_speech`. This path skips turn detection and leaves the buffered turn and the conversation untouched, even with an LLM loaded. The app decides whether to reply.

**Continuous listening.** Send `input_audio_buffer.append` as audio arrives. By default speech interrupts the current reply and 480 ms of silence ends the turn. With an LLM, the final transcript starts a reply. Adjust `session.audio.input.turn_detection` with `"type":"server_vad"`.

| Control | Default | Effect |
| --- | --- | --- |
| `interrupt_response` | `true` | Interrupt the current reply when speech starts |
| `create_response` | `true` with an LLM | Reply to the final transcript |
| `silence_duration_ms` | `480` | Silence that ends the turn. A longer value such as `1280` suits speakers who pause, at the cost of a longer wait. |
| `prefix_padding_ms` | `300` | Audio kept from before speech |
| `threshold` | `0.5` | Minimum speech score from 0 to 1. Higher values detect less speech. |

A partial update keeps the other controls and any active utterance. A null control restores its default. Prefix, speech and closing silence must fit in one 30-second turn.

Smart Turn evaluates the last eight seconds at most once per silence. If the speaker has more to say, the session waits for more speech or a manual action. It limits `silence_duration_ms` to 7,984 with Earshot or 7,968 with Silero.

**Manual turns.** Set `turn_detection` to `null` to bypass both detectors. Append at least 32 ms of audio, then send `input_audio_buffer.commit`. With an LLM, the commit records the words. Send `response.create` for a reply, which waits for recognition. With STT alone, the transcript is final. Whisper still uses Earshot to find speech within each recording.

An optional `after` guards the commit. A stale commit discards its own clip. Once `input_audio_buffer.committed` arrives, cancelling the reply leaves recognition intact.

**Live captions.** Try `wss://127.0.0.1:2682/v1/realtime?stt=zipformer2:en`. With either turn mode, check `session.streaming.stt` in `session.created` or `session.updated`. If true, the session can recognize buffered speech before commit. Short turns and busy workers may skip drafts. Whisper and Parakeet run once after commit.

On `conversation.item.input_audio_transcription.interim`, replace the draft for `item_id` with the entire `transcript`, even if shorter or empty. The commit uses the same ID. Keep only the text from `.completed`. Remove a draft on `.discarded`, `.failed` or disconnect. Only final words can enter history or start a reply.

**Bad audio.** Audio over 30 seconds during detection reports `audio_too_long`. Send `input_audio_buffer.clear` before resuming. A malformed chunk invalidates the current capture. Automatic detection resumes after a pause. In manual mode, clear the buffer or wait for the failed commit before sending fresh audio.

### Playback and interruption

Decode each `response.output_audio.delta` as base64 PCM16 at its `sample_rate_hz`. Some voices, such as Pocket, can start a sentence while the LLM continues.

1. On `input_audio_buffer.speech_started` with interruption enabled, stop the player and discard its queue. For an explicit stop, do the same and send `response.cancel` with `stopped: true` and no ID, even after `response.done` if audio is still queued.
2. For each stopped item, send `conversation.item.truncate` with `item_id`, `content_index: 0` and the actual `audio_end_ms`. Use zero for unplayed items. Round partial milliseconds down and a full drain up.

The correction sets the heard prefix that history keeps. It can follow cancellation. Set `stopped: true` on it if it also reports an explicit stop. Without a report, BouBou estimates playback time. Within a sentence, the last whole word is an estimate.

To cancel one item, add `request_id` for a pending clip or reply, or `response_id` for a created reply. On `response.cancel`, `stopped: false` cancels without marking an explicit stop. It is the default while the user is speaking. Committed user input survives cancellation. A stop during recognition prevents the reply without marking that input cancelled.

A reply cancelled before admission ends with an `error` carrying `response_cancelled`. The server may already have admitted the reply even if you have yet to receive `response.created`. In that case, expect `response.created` followed by `response.done` and check its status. A cancelled `input_audio.transcribe` clip ends with an `error` carrying `transcription_cancelled`. Both errors identify the original request in `error.event_id`.

### Stop wording

BouBou adds no text by default. With an LLM, set `session.stop_note` to the exact text to place before the next question after an explicit stop of a spoken reply before any words were heard.

The note is a user-role message in the model prompt only and counts toward the budget. A direct retry, passive interruption, text reply or reply with a heard prefix skips it. Each request applies its session setting to all retained turns. Omit the field to keep the note. Send `null` or a blank string to clear it.

### Tools

Choose a model with function support. A [text-only GGUF](../../runtime/models/README.md#gguf-text) rejects tool offers, required calls and function exchanges before dispatch. An empty tool list with `"auto"` or `"none"` is valid.

Supply function definitions in `tools` on the session or one response. Set `tool_choice` to `"auto"`, `"none"`, `"required"` or a named function.

Read completed `function_call` items only from `response.output` in `response.done`. Calls have no events of their own. A successful generation returns its whole verified batch even if synthesis fails, with `status: "failed"` and `status_details.error.param: "tts"`. Cancellation, incomplete generation or an invalid call leaves no proposals.

Check each proposal against the current state before acting. BouBou needs no result and starts no follow-up. To share an outcome, put the complete exchange in `context` or `input`, or record it with `conversation.item.create`. List every call, then one output per `call_id`. A separate `function_call_output` is not accepted.

```json
{"type":"function_exchange","items":[
  {"type":"function_call","call_id":"call_1","name":"look","arguments":"{\"room\":\"kitchen\"}"},
  {"type":"function_call_output","call_id":"call_1","output":"The key is under the blue cup."}
]}
```

History keeps, trims and deletes the exchange as one item.

### Sampling and language

Set these on the session or one response.

- **`temperature` and `top_p`.** Qwen defaults to greedy decoding at temperature zero. Use a positive temperature to sample with `top_p`, which defaults to 1.
- **`reply_language`.** Add a language instruction, for example `"zh"` with `"output_modalities":["text"]`. Spoken replies must suit the selected voice. Pocket English accepts `"en"`. Send null to clear it.

### History

Use `conversation.item.create` to add input without a reply. By default, truncation removes whole old turns and reports each deletion. Set `session.truncation` to `"disabled"` to reject overflow instead.

## Choose a context budget

Built-in Qwen models default to 8,192 tokens for the prompt and reply, including 1,024 reserved for the reply. For built-ins, `operations.generation.backends` in `GET /v1/models` lists the defaults, the `context_tokens` ceiling and the `max_prompt_bytes` request limit.

Stored IDs are unlisted. Read the current budget from `session.context_budget`. A GGUF text model can have a smaller trained context.

To change the budget, send both limits in one update.

```json
{"type":"session.update","session":{"context_budget":{"total_tokens":33002},"max_output_tokens":512}}
```

Confirm `session.context_budget` in `session.updated`. Omit the budget to keep it or send `"context_budget":{}` to reset it. A response can override `max_output_tokens`. In either scope, null restores the model default and `"inf"` lets the reply use the tokens left after the prompt.

An update that cannot apply is refused without changing the session.

| `error.code` | Cause |
| --- | --- |
| `invalid_value` | A budget outside the allowed range includes `minimum` and `maximum`. With `param: "llm"`, the model cannot represent the input. |
| `input_too_long` | The prompt cannot fit |
| `insufficient_capacity` | Not enough memory |

Reducing the budget can release memory. Internal cache alignment gives the app no extra tokens.

## Limits and recovery

`GET /v1/capabilities` reports `max_message_bytes` and `max_queued_bytes` under `realtime`.

| Limit | Value | When exceeded |
| --- | --- | --- |
| Messages before `session.created` | 64 messages, 64 KiB total | Close code 1009 |
| One message after `session.created` | 2 MiB | Close code 1009 |
| Requests waiting in a session | 64 requests, 4 MiB total | `input_too_long` with `error.param` set to `request` |
| One encoded server event | 4 MiB | See below |

Conversation edits and new questions sent during a reply wait for it to end. Interruption and playback reports still work when the queue is full.

An oversized `response.done` becomes a failed reply with `result_too_large` and no calls. Earlier input can still be committed. An oversized `conversation.item.retrieved` becomes a `result_too_large` error. An oversized `session.updated` still confirms the update and its position but omits `instructions`, `stop_note`, `tools` and `tool_choice`, which remain in effect.

**Startup.** If loading fails, the server sends `error` and closes with code 1011. For example, missing offline weights give `missing_files` with the stage in `error.param`. No session starts. Once open, a session stays connected while idle.

**Running work.** Worker reads have a 30-second deadline, and decoder progress on a long prompt counts. Audio jobs also time out after 120 seconds without output, excluding output backpressure. A failed memory check reports `inference_failed` or `transcription_failed`.

BouBou never replays a request. After a lost connection, treat its outcome as unknown because the work may already have run. A new connection starts a new session.

The [Stop smoke test](../../tests/smoke/smoke_stopped_reply.py) is a complete WebSocket client. It checks the stored prefix separately from what the recognizer and the next answer say.
