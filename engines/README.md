# Local inference

On Apple silicon, Desktop and `boubou serve` run the same local API. Game Link
calls [Runtime](../runtime/realtime/mod.rs) directly. Each connection owns its
conversation. The app chooses the models, instructions, tools and memory policy.
Native speech, transcription and Realtime need neither Python nor a
speech-to-speech server.

## Start a local server

For a source build on an Apple silicon Mac, use macOS 15 or later, the Xcode
Command Line Tools, CMake and Rust 1.91 or later. From the repository root,
build the CLI and keep its three workers beside it.

```sh
cargo build --locked --release --bin boubou --bin boubou-whisper \
  --bin boubou-llama --bin boubou-pocket
target/release/boubou serve --headless
```

The service listens on loopback port 2682 and loads no models at startup.
Use `--apis speech,transcription` to serve only those file operations, or
name just one. For LAN access use `--headless --lan`, HTTPS or WSS, and the
service key. Use `--require-key` to require it from local native clients.
Browser clients always need the key. For a browser WebSocket, offer
`realtime` and `openai-insecure-api-key.<key>` as subprotocols.

## Standalone speech on Apple silicon

In another terminal, list the models and voices, synthesize a WAV and
transcribe it. Only inference requests prepare models.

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
| Transcription | `whisper-base` or `whisper-large-v3-turbo` | `whisper.cpp` on Metal | Final text from WAV, FLAC, MP3 or Ogg Vorbis |
| Generation | `Qwen3.5-4B-Q4_K_M` | `llama.cpp` on Metal | Text deltas and completed function calls |
| Speech | `pocket-tts:english_2026-10` | `xn` on CPU | English speech in the `alba` voice |

Successful native audio requests return `Boubou-Backend`. Speech also returns
`Boubou-Voice`. Each reading accepts up to 4,096 characters and produces
at most 600 seconds of audio. The default is a buffered WAV.
For raw mono 24 kHz signed little-endian PCM16, set
`"response_format":"pcm"`. With `"stream":true`, playback can begin during
synthesis. Live WAV sizes are `0xffffffff`. Require the final HTTP chunk
before treating a stream as complete.

Transcription accepts recordings up to 25 MiB and 600 seconds. Omit
`language` for automatic detection or send one of the selected backend's
`language_codes`. For speech spans alone, post `model` and `file` as
multipart fields to `/v1/audio/detections`. Earshot is built in.

## Realtime

Connect a native WebSocket client to a running service. This example uses
the same recognizer and voice as the file requests.

```text
ws://127.0.0.1:2682/v1/realtime?stt=whisper-base&llm=Qwen3.5-4B-Q4_K_M&tts=pocket-tts:english_2026-10
```

Omit unused stages. For text alone, send only `llm`. To require
a backend, add `stt_backend`, `llm_backend` or `tts_backend` alongside its
model. BouBou validates these fields before upgrading. Allow time for
downloads and loading on the first connection. Check the models and backends
in the `session` object of `session.created`. Reconnect to change them.

Send each line below as one text message. Wait for `session.updated` before
the first turn. An invalid update leaves the previous settings in effect.

```jsonl
{"type":"session.update","session":{"instructions":"Answer in one short English sentence.","audio":{"output":{"voice":"alba"}}}}
{"type":"conversation.item.create","item":{"type":"message","role":"user","content":[{"type":"input_text","text":"When do leaves turn yellow?"}]}}
{"type":"response.create"}
```

- **Listen continuously.** Send `input_audio_buffer.append` events with
  base64 little-endian PCM16 in `audio`. Use mono 24 kHz by default. Set
  either direction to 16 kHz in its `audio/pcm` format if needed. Limit
  each encoded message to 64 KiB and each turn to 30 seconds. To give
  Whisper a language hint, set `session.audio.input.transcription.language`.
  By default Earshot interrupts on speech and ends the turn after 480 ms
  of silence. With an LLM, the final transcript starts a reply. Set
  `interrupt_response` and `create_response` independently in
  `session.audio.input.turn_detection` with `"type":"server_vad"`.
  A partial update keeps the other controls and any active utterance.
  A null control restores its default. Leave room in the turn for the
  requested prefix, speech and closing silence.
- **Commit manually.** Set `session.audio.input.turn_detection` to `null`.
  Append at least 32 ms of audio and send `input_audio_buffer.commit`.
  Send `response.create` for a reply. It waits for recognition. A failed
  transcription cannot stand in for a new instruction.
- **Play and interrupt.** Decode each `response.output_audio.delta` as
  base64 PCM16. Pocket can start on a sentence while Qwen continues. On
  `input_audio_buffer.speech_started` with interruption enabled, stop the
  player and discard its queue. For an explicit stop, clear the player
  and send `response.cancel` for any active reply. For each stopped item, send
  `conversation.item.truncate` with `item_id`, `content_index: 0` and the
  actual `audio_end_ms`, including zero for unplayed items. A correction
  can follow cancellation. Within a sentence, the last whole word is an
  estimate. Committed user input survives cancellation.
- **Use tools.** Supply function definitions in `session.tools` alongside
  instructions and voice. Set `tool_choice` to `"auto"`, `"none"`,
  `"required"` or a named function. Act only on calls from a completed
  `response.done`. The app authorizes each effect. Send one
  `function_call_output` item per `call_id` through
  `conversation.item.create` with the result string in `output`. Request
  a continuation with `response.create`.
- **Choose the reply.** Set `temperature` and `top_p` on the session or
  one response. Qwen defaults to greedy decoding at temperature zero.
  Use a positive temperature to sample with `top_p` (default 1).
  An explicit `session.reply_language` adds a language
  instruction. For example, use `"zh"` with `"output_modalities":["text"]`.
  Spoken replies must also suit the selected voice. Pocket English
  accepts `"en"`. Set `reply_language` to null to clear the instruction.
- **Manage history.** Automatic truncation removes whole old turns and
  reports deletions. Set
  `session.truncation` to `"disabled"` to reject overflow instead. Use
  `"conversation":"none"` in `response` for an isolated request.

### Choose a context budget

Qwen defaults to 8,192 tokens for the rendered prompt and reply together,
with 1,024 reserved for the reply. Check `operations.generation.backends`
in `GET /v1/models` for the selected binding's defaults, `context_tokens`
ceiling and `max_prompt_bytes` limit on the serialized worker request.
For a different budget, send both limits in a single update.

```json
{"type":"session.update","session":{"context_budget":{"total_tokens":33002},"max_output_tokens":512}}
```

Wait for `session.updated`. Its top-level `context_budget_confirmed` gives
the exact `total_tokens` and the binding's `maximum_tokens`. Omit the
budget to keep it or send `"context_budget":{}` to reset it. A response
can override `max_output_tokens`. A null session reply limit restores the
model default. In public Realtime, `"inf"` allows the
reply to use the remaining tokens after counting the prompt.

An invalid range, a prompt that cannot fit or insufficient memory rejects
the update without changing the session. Look for `invalid_value`,
`input_too_long` or `insufficient_capacity`. Reducing the budget can
release memory. Internal cache alignment gives the app no extra tokens.

See the [HTTP and handshake contract](../server/http/openapi.json) and
[WebSocket client](smoke_stopped_reply.py). The client checks the stored
prefix separately from what the recognizer and the next answer say.

## Game Link

On Mac, use [mailbox v2](../game-link/link/protocol.rs). Append one JSON
message per line to `to_boubou.txt`. Put the same stage and optional backend
fields in `hello`. Omit `profiles`. A ready `welcome` in `to_game.json`
confirms the selection for that epoch. Start a new epoch to change it.
Set `context_budget` and a positive integer `max_output_tokens` in
`hello` to request the same limits. With a budget, check the confirmed
`welcome.context_budget`. A game waiting for memory keeps its selection.
The native `hello` also accepts Whisper's `language` hint and the same
`reply_language`, `temperature` and `top_p` as Realtime. Check the ready
`welcome` for each requested value.
Keep acknowledging messages in `status` while the game runs.
The app sends typed input in `turn`, offers actions and decides whether to
execute each `act`. Report the outcome with `result`. Separate action scoring
is unavailable here. Leave `decision_model` omitted.

For held speech, select `stt` and either an LLM or app replies. Request
`talk_key` and `named_key` in `hello`. Wait for `welcome.voice` to be true,
name the button in `status.talk_key` and report presses with `key`. Release
submits the audio. After a focus or device change, press again.

The game must have focus and the player must allow microphone access.
For a shared mailbox at `~/.boubou/apps/<id>`, the signed app bundle must
have the same ID and set `BouBouGameLink` to true in its `Info.plist` to
use the microphone. [Known games](../game-link/link/mailboxes.json)
use their registered executable identity.

With `app_reply` and `decision_turns` enabled, acknowledge the `say` carrying
`heard` and include the matching `review.turn` in `status` within five seconds.
Omit `review.reply` for the model to answer. An app-supplied reply, a
superseding input or a missed review keeps the pending utterance out of
model history. See the [mailbox tests](../game-link/link/tests/native.rs).

## Verify or extend a native model

`boubou list` shows IDs for `boubou pull MODEL` and `boubou doctor MODEL`.
Pull each model the app will request, then run `boubou serve --offline`.
Set `BOUBOU_HOME` to choose a CLI cache. `pull` fetches missing files from
Hugging Face. `doctor` verifies locally. Neither runs inference.

1. **Declare the binding.** Add a compatible export to the hardware order
   in the [speech](../runtime/models/catalog.rs) or
   [recognition and generation](../runtime/models/catalog/native.rs)
   catalog. Use the model's typed asset fields. Pin each file to an
   immutable revision, size and SHA-256. Pocket's tokenizer, voice state
   and weights can come from different revisions. Discovery reads file
   metadata only. `installed` can still be true after same-size corruption.
2. **Verify and load.** [Preparation](../runtime/models/install/local.rs)
   verifies the selected assets and opens read-only descriptors.
   [Workers](worker.rs) check the bytes they consume. Format checks belong
   with [Whisper](whisper/recognition.rs), [Qwen](llama/generation.rs)
   or [Pocket](pocket/main.rs). For native workers, `loaded` means the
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
Game Link also enforces the app's deadline for each ask. After cancellation,
Runtime waits up to 500 ms for a reset before retiring an unresponsive
decoder. A clean standalone worker can stay idle for five minutes.
A broken connection never causes automatic replay.

## Private voices on Mac

The optional [voice editor and private speech runner](mac.py) use Python
and MLX. Their [dependencies](requirements-macos.lock) and model pins
are separate from native conversation. `boubou clone` keeps an editor
library on this Mac. API registration uses `POST /v1/audio/voices`,
`qwen3-tts:0.6b-base`, a service key and explicit consent. Keep the
returned voice key private. Supply it in `Boubou-Voice-Key` along with
service authentication for speech or revocation. The
[registry](../runtime/voices/registry.rs) removes its temporary reference
files on revocation or normal shutdown.

[build_runner.py](build_runner.py) records source and file hashes in
`runtime.json`. The Mac CLI archive carries the manifest and app
scripts separately. When a release finds a verified runner with the same
size and SHA-256, it reuses the earlier asset. Keep that asset available.
See the [Mac checks](../.github/scripts/check_mac_packages.sh).

## Linux and Windows

The [Windows T1 runner](windows/README.md) and x86-64 Linux conversations
still use speech-to-speech. Their [Windows](windows/requirements.lock)
and [Linux](requirements-linux.lock) locks pin the same wheel, built from
upstream commit `358dbfe225c5d91e6887987d781054fe9070146d` with a local
version tag. The [optional action scorer](decision-model.json) stays
separate. On Linux, prepare it with `--decision-model` on a fixed profile
and opt in per session. The app still owns all effects.

### x86-64 Linux with an NVIDIA GPU

The Linux service also supports standalone Pocket speech and Parakeet
transcription on CPU. For a full conversation, the runner uses
nano-parakeet, Qwen3.5-4B Q4_K_M through a local llama.cpp CUDA server,
and the voice from the selected [profile](catalog.json). It shares
PyTorch's CUDA libraries. Use glibc 2.39 or later and NVIDIA driver
580.65.06 or later. Cards older than RTX 30 need driver 615.

Build in a fresh output directory on Ubuntu 24.04 or newer with Python
3.11 or newer and Git.

```sh
cargo build --locked --release --bin boubou
out=target/release/qwen
mkdir "$out"
python3 -B engines/lock_models.py --cuda "$out/models.json"
python3 -B engines/build_runner.py "$out"
target/release/boubou pull kokoro:82m
target/release/boubou serve kokoro:82m --offline
```

The CLI uses a [pinned runner manifest](runner-linux-x64.json).
`sources_sha256` ties it to the Python and llama.cpp pins, wheel lock and
runner data tools. The CLI carries the app scripts separately. Linux
profile and voice data in [catalog.json](catalog.json) refer to the
revisions and files in [model-sources.json](model-sources.json).
`lock_models.py` resolves sizes and hashes for the declared files.
A metadata test alone cannot establish that an export loads or runs.

<details>
<summary>Reproduce the pinned speech-to-speech wheel</summary>

```sh
work="$(mktemp -d)"
git -C "$work" clone -q https://github.com/huggingface/speech-to-speech.git src
git -C "$work/src" checkout -q 358dbfe225c5d91e6887987d781054fe9070146d
sed 's/^version = "1.1.0"$/version = "1.1.0+g358dbfe"/' "$work/src/pyproject.toml" > "$work/pyproject.toml"
mv "$work/pyproject.toml" "$work/src/"
python3 -m venv "$work/tools"
"$work/tools/bin/pip" install -q setuptools==80.9.0 wheel==0.45.1
(cd "$work/src" && SOURCE_DATE_EPOCH=$(git log -1 --format=%ct) \
  "$work/tools/bin/pip" wheel . --no-deps --no-build-isolation -w "$work/dist")
shasum -a 256 "$work"/dist/*.whl
```

Compare the complete digest with the lock before using the wheel.
Use an immutable URL for a new wheel.

</details>

### Manual transcription deadline check

Run [the Linux deadline check](smoke_transcription_deadline.py) offline
with a verified archive, its `.sha256` sidecar, a matching runner and a
read-only seed cache. It stages a temporary copy. Use two different
synthetic English WAVs under 25 seconds, mono 16 kHz PCM16, each containing
the specified marker words. Supply `runtime.json` and `models.json`
SHA-256 digests in that order.

```sh
python3 -B engines/smoke_transcription_deadline.py \
  --scenario connected --service transcription \
  --archive /absolute/path/to/native.tar.gz --runner /absolute/path/to/runner.tar.gz \
  --seed /absolute/path/to/model-cache --version VERSION --source FULL_COMMIT \
  --manifest-sha256 RUNTIME_SHA256 MODELS_SHA256 \
  --wav-a /tmp/a.wav --markers-a hello dinner ready \
  --wav-b /tmp/b.wav --markers-b purple bicycle north
```

Choose `transcription` or `full`. With `connected`, expect `504 runner_timeout`
after 300 seconds. With `disconnect`, the client leaves after 80 seconds.
Both cases require a fresh worker and a successful second request.

### Letters that a Kokoro voice cannot read

Kokoro skips letters it cannot read while leaving them in the transcript.
To check this on Linux, start the service and wait for `Ready`.

```sh
boubou serve kokoro:82m --local
```

Save this script as `letters.py` and use the key file printed by the service.

```python
import asyncio, base64, json, sys, wave
import websockets

ASK = "Repeat the text exactly, with every letter as written. Say nothing else: "
TEXTS = {"mixed": "The Korean word 안녕하세요 means hello.", "unread": "안녕하세요"}


async def main(url, key):
    for name, text in TEXTS.items():
        async with websockets.connect(url, additional_headers={"Authorization": f"Bearer {key}"}) as server:
            for event in (
                {"type": "session.update", "session": {"type": "realtime", "audio": {
                    "output": {"format": {"type": "audio/pcm", "rate": 24000}}}}},
                {"type": "conversation.item.create", "item": {"type": "message", "role": "user", "content": [
                    {"type": "input_text", "text": ASK + text}]}},
                {"type": "response.create"},
            ):
                await server.send(json.dumps(event))
            audio, transcript = b"", ""
            async for message in server:
                event = json.loads(message)
                if event["type"] == "response.output_audio.delta":
                    audio += base64.b64decode(event["delta"])
                elif event["type"] == "response.output_audio_transcript.done":
                    transcript += event["transcript"]
                elif event["type"] in ("error", "response.done"):
                    break
        with wave.open(f"{name}.wav", "wb") as file:
            file.setparams((1, 2, 24000, 0, "NONE", ""))
            file.writeframes(audio)
        status = event["response"]["status"] if event["type"] == "response.done" else event
        print(f"{name}: {status}, {transcript!r}, {len(audio) / 48000:.1f} s of audio")


asyncio.run(main("ws://127.0.0.1:2682/v1/realtime", open(sys.argv[1]).read().strip()))
```

Run it with the key file and listen to `mixed.wav`.

```sh
python3 -m pip install websockets
python3 letters.py KEY_FILE
```

| Reply | Status | Transcript | Audio |
| --- | --- | --- | --- |
| `mixed` | `completed` | The whole sentence, with the Korean word | “The Korean word means hello.” |
| `unread` | `completed` | `안녕하세요` | None, 0.0 s |

If the model paraphrases the prompt, repeat the test.

The runner writes a warning internally. The host discards runner output
after startup because it may contain private text.
