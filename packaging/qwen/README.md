# Qwen runner

On an Apple Silicon Mac, from a clean checkout on macOS 15 or newer, use Python 3.11 or newer and Xcode Command Line Tools to build the shared interpreter and resolve the pinned model manifests. Keep the output outside the checkout so the archive build can verify its source commit.

```sh
candidate="$(mktemp -d)"
version=$(python3 -c 'import tomllib; print(tomllib.load(open("Cargo.toml", "rb"))["package"]["version"])')
python3 -B packaging/qwen/lock_models.py "$candidate/models.json"
python3 -B packaging/qwen/build_runner.py "$candidate" \
  --url "https://github.com/runboubou/boubou/releases/download/v$version/boubou-qwen-runner-$version-darwin-arm64.tar.gz"
cargo fetch --locked
python3 -B packaging/build-macos.py --qwen "$candidate"
```

To run every Mac check of a pull request instead. The last line also loads two voices and downloads about 10 GB:

```sh
work="$(mktemp -d)"
bash .github/scripts/check_mac_packages.sh build "$work"
bash .github/scripts/check_mac_packages.sh check "$work"
bash .github/scripts/check_mac_packages.sh voices "$work"
```

Every runner pins speech-to-speech at upstream `main` commit
`358dbfe225c5d91e6887987d781054fe9070146d`, which PyPI does not publish. The
wheel is built from that commit with only the version changed, so the build
is reproducible, and is hosted beside the Linux runner on Hugging Face:

```sh
work="$(mktemp -d)"
git -C "$work" clone -q https://github.com/huggingface/speech-to-speech.git src
git -C "$work/src" checkout -q 358dbfe225c5d91e6887987d781054fe9070146d
sed -i '' 's/^version = "1.1.0"$/version = "1.1.0+g358dbfe"/' "$work/src/pyproject.toml"
python3 -m venv "$work/tools"
"$work/tools/bin/pip" install -q setuptools==80.9.0 wheel==0.45.1
(cd "$work/src" && SOURCE_DATE_EPOCH=$(git log -1 --format=%ct) \
  "$work/tools/bin/pip" wheel . --no-deps --no-build-isolation -w "$work/dist")
shasum -a 256 "$work"/dist/*.whl # 88be44a9…, as every lock pins
hf upload runboubou/runtimes "$work"/dist/*.whl qwen/wheels/speech_to_speech-1.1.0+g358dbfe-py3-none-any.whl
```

`requirements-macos.lock`, `requirements-linux.lock` and `windows/requirements.lock`
name the wheel by the URL of the commit that upload created. Never replace an uploaded
wheel. `requirements-linux-cpu.lock` does not use this wheel.

The runner archive holds the interpreter, native wheels, Silero, NLTK and
phonemizer data. The Release workflow publishes it at that URL, and the Mac
command-line archive carries its manifest. Boubou's own scripts,
clone page, runtime catalog and voice data (`APP` in `build_runner.py`) stay
out of the runner: each command-line archive carries them in `qwen/` beside the manifest,
and `boubou` runs them with the runner's interpreter. The first
`pull` downloads and verifies the runner, then fetches only the selected
profile's verified weights. Profiles reuse the same runner. `runtime.json` also
records a digest of the unpacked runner, so each start hashes the installed
files on several threads instead of re-reading the archive, which is removed
once installed.

New runner builds store each tar entry in its own gzip member and record file
hashes and compressed byte ranges in `runtime.json`. When a runner changes,
Boubou copies matching files from an installed runner and downloads only changed
files with HTTP Range requests. It verifies the complete assembled tree before
activation, leaving older runners and model caches intact. A cold install, a
legacy manifest without this index, a server without Range support, or a change
to more than half of the archive uses the full archive. Savings depend on which files change,
not a fixed byte or percentage guarantee.

`runtime.json` records `sources_sha256`, a digest of the Python and llama.cpp
pins, the wheel lock, `bundle_data.py`, `build_runner.py` and `smoke.py`. Editing Boubou's scripts
or voice data does not rebuild either runner. Rebuilding with unchanged sources
produces the same files: the build drops the deleted entry scripts, whose
shebangs name the build folder, from each wheel's `RECORD`.

So a release builds the runner, then looks for a GitHub release asset with the
same SHA-256 and size. If there is one, it checks Range support, downloads it in
full and puts its address in `runtime.json`. People who update then keep the
runner they installed. If there is none, the archive names the address of its
own version, which answers 404 until that release uploads the runner. The
**Qwen Mac runtime** workflow does the same. Its `native_evidence` summary lists
the archive, manifest and runner digests to quote in a hardware check.

The [runtime catalog](runtimes.json) is
shared by the client, asset locking and runner arguments. Its `guided` entries
are Qwen 0.6B CustomVoice with fixed Aiden, Pocket TTS English
(`english_2026-10`, Alba) and Phonon 31M English. All use Parakeet and
Qwen3.5-4B. Guided startup lists the Liquid Audio and Liquid Omni integrated
voices first, then these. On a Mac it ends with a Mandarin conversation,
`qwen3-tts:0.6b-customvoice-whisper --language zh`, spoken by Vivian. On Linux
it offers Pocket TTS and Phonon when the glibc and NVIDIA driver checks pass,
and otherwise says which one failed.

The [profiles and stock voices](catalog.json) are shared by the client and asset
locking. Add or rename a profile, a Kokoro, Supertonic, Phonon or Pocket TTS
voice, or a Pocket TTS language there.

Other voices, including Qwen 1.7B CustomVoice, the other Whisper language modes
and the 2B, 9B and 27B LLM combinations, require explicit developer selection.
Memory groups and budgets are estimates for device
testing. More parameters do not imply better replies or voice quality.

`kokoro:82m` and its larger-LLM variants speak with the American English `af_heart` voice, or with `--voice` any of Kokoro's 37 voices in American or British English, Spanish, French, Italian or Brazilian Portuguese, the languages Parakeet hears. On a Mac, `kokoro:82m` also takes the 17 Hindi, Japanese and Mandarin voices and starts `kokoro:82m-whisper`, which hears them. A voice's first letter is its language; Qwen CustomVoice English entries use `Aiden`. The 2B entry uses Whisper tiny; other curated English entries use Parakeet. `phonon:31m-en` speaks on the CPU with its checkpoint's voice, or with `--voice` any of the 37 English voices in Phonon's voice catalog, named with dashes for spaces (`zoey`, `captain-silas-blackwater`), `supertonic:3` uses Supertonic 3's `M1` voice on ONNX Runtime's CPU provider, or with `--voice` any of its ten voice styles, `m1` to `m5` and `f1` to `f5`, and `chattts:en` uses one fixed ChatTTS speaker on the CPU. Each `pocket-tts:<config>` runs one Pocket TTS 4.0.1 stock config with its default voice on the CPU, or with `--voice` any of the SDK's 27 preset voices, which then speaks the config's language. Boubou downloads another preset's voice state for that config only when `--voice` names it. Each `kitten-tts:<checkpoint>` runs its ONNX checkpoint with `expr-voice-3-m` on the CPU, or with `--voice` any of its eight voices: by name on 0.8 checkpoints, where `expr-voice-3-m` is Bruno, and by ID on earlier ones. `boubou list` shows supported IDs.

Test the archive from outside the checkout on an idle Mac. Use the same new cache for every command. Grant microphone access and test multi-turn conversation in the profile's language, audible interruption, a new turn, offline restart, and Ctrl+C for each model. Report the machine and measurements in [#5](https://github.com/runboubou/boubou/issues/5).

Before the release exists, place the built runner where `pull` would download it:

```sh
export BOUBOU_HOME="$(mktemp -d)"
sha=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["sha256"])' "$candidate/runtime.json")
mkdir -p "$BOUBOU_HOME/qwen/runtimes/$sha"
cp "$candidate/runner.tar.gz" "$BOUBOU_HOME/qwen/runtimes/$sha/"
# The archive that build-macos.py printed as "Development candidate".
archive=/absolute/path/to/boubou-<version>-darwin-arm64.tar.gz
folder="$(mktemp -d)"
tar -xzf "$archive" -C "$folder" --strip-components 1
boubou="$folder/boubou"
"$boubou" run qwen3-tts:1.7b-customvoice
"$boubou" run qwen3-tts:0.6b-customvoice
"$boubou" run kokoro:82m
"$boubou" run kitten-tts:mini-0.8
"$boubou" run phonon:31m-en
"$boubou" run supertonic:3
"$boubou" run chattts:en
"$boubou" run pocket-tts:french_24l
```

## Optional action decisions

The base runner and its model list exclude the [action model](https://huggingface.co/runboubou/action-decider-149m). The CLI uses explicit selection. The [desktop app](../../docs/link.md#optional-decision-model) on Apple silicon and Windows can prepare it for a live local app. The host chooses the directory and verifies the pinned revision, sizes, SHA-256 hashes and complete snapshot from [decision-model.json](decision-model.json) before allowing the runner to load it. The [Windows host](windows/README.md) keeps and verifies the same files outside its base tree.

An [explicit session update](../../API.md#optional-decision-model) loads the encoder in the existing process. It uses CUDA FP16 on Linux, MPS FP32 on Mac and CPU FP32 on Windows. The R2-S1 threshold is 0.13. The latest request must fit in 256 tokens and each name plus description in 64 tokens. Older context uses the remaining space. These token sizes belong to this encoder. It scores independent options in batches sized by tokens and compares all logits with one speech option in a single softmax. The existing scoring deadline covers the entire request. A failure never falls back to another provider. To evaluate a change to the weights, tokenization or tool policy, use the [paired checks](../../eval/actions/README.md).

## Microphones and speakers

On macOS, `boubou devices` lists Core Audio microphones and speakers, their device UIDs,
and the current system defaults. This is diagnostic only: it does not open the microphone,
request permission, or change any settings. Conversations still use the system defaults;
`--microphone` and `--speaker` are Linux-only.

On Linux, a conversation can use other devices than the system's default ones. This needs
PulseAudio or PipeWire on the same computer:

```sh
boubou devices
boubou run pocket-tts:english_2026-10 --microphone NAME --speaker NAME
```

`boubou devices` lists the names. Either option works alone, and the other side keeps the
default device. The system's own settings do not change. If a chosen device is missing or
goes away, the run ends with an error instead of using another one. Put these options before
any pipeline options.

## Manual transcription deadline check

This opt-in assay uses a verified native development archive, its `.sha256`
sidecar, the matching runner archive and a read-only model seed cache. It copies
them into a private temporary directory and runs offline. Run on the supported
native host with sufficient disk, memory and, for full Linux service, NVIDIA
resources. Gate the command with `~/.omp/bin/heavy-gate` where available. It
does not run in normal CI.

Create two different short synthetic English recordings. For example, on Linux
with `espeak-ng` and SoX:

```sh
espeak-ng -w /tmp/a-source.wav 'Hello dinner is ready.'
espeak-ng -w /tmp/b-source.wav 'Purple bicycle travels north.'
sox /tmp/a-source.wav -r 16000 -c 1 -b 16 -e signed-integer /tmp/a.wav
sox /tmp/b-source.wav -r 16000 -c 1 -b 16 -e signed-integer /tmp/b.wav
```

The assay validates mono PCM16, 16 kHz, non-silence and duration under 25
seconds, and preflights the disjoint marker words. Run one scenario per
invocation; choose `connected` or `disconnect`, and `transcription` or `full`.
Use the candidate's actual version, full source commit and trusted SHA-256
digests of its `runtime.json` and `models.json`, in that order:

```sh
~/.omp/bin/heavy-gate -- python3 -B packaging/qwen/smoke_transcription_deadline.py \
  --scenario connected --service transcription \
  --archive /absolute/path/to/native.tar.gz --runner /absolute/path/to/runner.tar.gz \
  --seed /absolute/path/to/model-cache --version VERSION --source FULL_COMMIT \
  --manifest-sha256 RUNTIME_SHA256 MODELS_SHA256 \
  --wav-a /tmp/a.wav --markers-a hello dinner ready \
  --wav-b /tmp/b.wav --markers-b purple bicycle north
```

Both scenarios hold the first recognition. Connected waits for `504 runner_timeout`
after 300 seconds. Disconnect closes the request after 80 seconds. Each then requires
recovery with a new worker, a fresh second request and a clean recognition trace.
Failures deliberately suppress transcript text, response bodies and service logs.

## Talk from WAV files

Any conversation model can answer recordings instead of the microphone. This needs no
terminal or audio device:

```sh
boubou run kokoro:82m --input first.wav --input second.wav --output reply.wav
```

Each input is one turn: a PCM16 mono 16 kHz WAV of up to 30 seconds with recognizable
speech. The turns share one conversation, in order. The reply text goes to stdout. The
output is one PCM16 mono 24 kHz WAV with all replies. Once the model is ready, BouBou
removes an earlier file of that name. It saves the new one at the end, so a run that fails
or is cancelled leaves no file. If a Liquid model answers a turn without speech, the run
fails but the other replies are still saved. Add `--offline` for a model that is already
prepared. Put these options before any pipeline options.

## Letters that a Kokoro voice cannot read

A Kokoro voice skips letters it cannot read, such as Korean ones. Their words stay in the
transcript. To check this on macOS or Linux, start a packaged service and wait for `Ready`:

```sh
boubou serve kokoro:82m --local
```

It prints the path of its API key file. Save this script as `letters.py`:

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

Run it with the key file and listen to `mixed.wav`:

```sh
python3 -m pip install websockets
python3 letters.py KEY_FILE
```

| Reply | Status | Transcript | Audio |
| --- | --- | --- | --- |
| `mixed` | `completed` | The whole sentence, with the Korean word | “The Korean word means hello.” |
| `unread` | `completed` | `안녕하세요` | None, 0.0 s |

If a transcript differs from its text, the model did not repeat it. Run the script again.

**The service shows no warning, and that is correct.** The voice runner writes one internal
line for such a reply, `Kokoro's voice cannot read some of the letters in a reply.` The host
discards the runner's output once the service is ready, also with `--headless`, because it
could contain private text. Only the runner's own tests check that line.

## Other English TTS families

These entries use Parakeet TDT v3 and Qwen3.5-4B-4bit and require explicit
developer selection. OmniVoice speaks with one fixed voice, designed as a young
American man.

| ID | Local TTS engine | Weight terms |
| --- | --- | --- |
| `mms-tts:eng` | Transformers VITS on CPU | CC-BY-NC 4.0 |
| `omnivoice:0.6b` | OmniVoice on MPS; its audio codec runs on CPU | CC-BY-NC, no version stated |

For these two and ChatTTS, `pull`, `run` and `serve` first print on stderr that
the weights allow noncommercial use only, with a link to the pinned model card.
`pull` and `run` do so for cloned voices read by OmniVoice too, and `boubou clone`
always does, because its page may need OmniVoice. They ask nothing, so scripts are
not held up. `boubou doctor ID` shows the line for the profile's own weights.
Speech-to-speech options that replace a profile's own models are not checked. The
[catalog](catalog.json) holds the terms.

Use `boubou pull ID`, `boubou doctor ID`, then `boubou run ID --offline`.
MMS currently exposes only the English checkpoint; this does not establish
support for the full MMS language catalog in Issue #34. Model cards and license
texts supplied upstream are retained with the pinned weights. Review their terms
before redistribution or commercial use.

## Choose a speech recognizer

The default entries keep Parakeet TDT 0.6B v3 for fast English conversations.
Choose a Whisper entry explicitly for Chinese or Chinese/English conversations:

| TTS | Default: Parakeet | Optional: Whisper large-v3-turbo |
| --- | --- | --- |
| Qwen3-TTS 0.6B | `qwen3-tts:0.6b-customvoice` | `qwen3-tts:0.6b-customvoice-whisper` |
| Qwen3-TTS 1.7B | `qwen3-tts:1.7b-customvoice` | `qwen3-tts:1.7b-customvoice-whisper` |
| ChatTTS | `chattts:en` | `chattts:whisper` |
| Kokoro | `kokoro:82m` | `kokoro:82m-whisper` |

Whisper entries detect the input language and reply in that language. The Kokoro
entry tells the model to reply in English when Kokoro does not speak that language.
Both Kokoro entries, and the one on Linux, ask for English again beside a message
that is mostly in a script that Kokoro does not read, such as Korean. The Whisper
entry also repeats its language rule beside a message that is mostly in Chinese,
Japanese or Hindi characters. An app can choose one of the voice's languages for
all replies with [`reply_language`](../../API.md#reply-language), on every entry.
Qwen3-TTS uses automatic synthesis language and the `Vivian` voice in
these entries; its default entries keep English with `Aiden`. `--language` names one of
Qwen3-TTS's ten languages for any speaker: `--voice ryan --language de` starts
the Whisper entry, reads replies as German and tells the language model to
reply in German. Both ChatTTS entries use the same
fixed speaker. Kokoro's Whisper entry starts with the voice `--voice` names and reads
Mandarin with jieba and pypinyin, and Japanese with fugashi and unidic-lite. The light 2B English runtime uses Whisper tiny; other profiles retain Parakeet.

Supertonic stays with Parakeet. `--language` names one of the 24 languages
that Supertonic 3 speaks and Parakeet hears: `supertonic:3 --voice f1 --language fr`.
Upstream reads each reply in the language it detects in what Parakeet heard, and
in the named language when it cannot tell; Boubou also tells the language model
to reply in that language.

A profile downloads only its selected recognizer. Paired entries share TTS
weights and the same 4-bit Qwen3.5-4B language model. Whisper adds recognition
latency: on four English clips on an idle M5 Max, warmed STT medians were
35.3 ms for Parakeet and 393.4 ms for Whisper. This excludes endpointing, LLM,
TTS and startup; it does not predict performance on other Macs.

Whisper's MLX conversion and OpenAI processor files are pinned separately. The
runner combines them in temporary storage, so `--offline` needs no Hub request
and does not modify the verified model snapshots. This implementation requires
Apple Silicon and macOS 15 or newer. Other Whisper implementations need their
own model formats and dependencies; changing another component's backend does
not switch this package's STT engine.

The packaged profiles use `mlx-lm` on a Mac and `responses-api` with local
llama.cpp on Linux. Upstream also supports `transformers` and `chat-completions`.
Speech-to-speech options after the model can replace a component. On a Mac,
these options can load weights from the Hugging Face Hub. On Linux, Hub weights
must already be local. An explicit provider URL sends model requests to that
provider.

## x86-64 Linux with an NVIDIA GPU

The Linux runner follows upstream's llama.cpp setup on CUDA: Parakeet TDT 0.6B
v3 through nano-parakeet, Qwen3.5-4B as Unsloth's Q4_K_M GGUF through
llama.cpp b11960's CUDA 13 build, and Kokoro through its PyTorch package.
Phonon, Supertonic, MMS, OmniVoice, Pocket TTS and KittenTTS load the same
weights as on a Mac, and OmniVoice runs on CUDA.
llama.cpp uses the CUDA libraries installed with PyTorch, so the runner carries
one CUDA 13 line and no CUDA toolkit is needed. `pull` checks for glibc 2.39
and NVIDIA driver 580.65.06 before downloading anything. A card older than
RTX 30 needs driver 615.

The runner starts llama.cpp on a private Unix socket for each launch. It
checks the child process and model readiness before warm-up. Conversations
and history summaries use that same socket. If the model stops, restart
Boubou. The runner never falls back to another provider.

Build on Ubuntu 24.04 or newer with Python 3.11 or newer and Git. Put the
runner next to a release build, where `boubou` looks for it. Use an empty folder:
after a change to `requirements-linux.lock`, the scripts do not work with a runner
that was built before it.

```sh
cargo build --locked --release
out=target/release/qwen
rm -rf "$out"
mkdir -p "$out"
python3 -B packaging/qwen/lock_models.py --cuda "$out/models.json"
python3 -B packaging/qwen/build_runner.py "$out"
target/release/boubou pull kokoro:82m
target/release/boubou run kokoro:82m --offline
```

The Linux command-line archive carries the Linux CLI with
[`runner-linux-x64.json`](runner-linux-x64.json), which points at the runner
published on Hugging Face. The Linux runner is rebuilt only when its sources
change, and `build-macos.py --linux` refuses a manifest whose
`sources_sha256` no longer matches them. To publish a new one, build it as
above, then upload it and record its commit-pinned URL:

```sh
sha=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["sha256"])' "$out/runtime.json")
hf upload runboubou/runtimes "$out/runner.tar.gz" "qwen/linux-x64/$sha.tar.gz"
```

Copy `$out/runtime.json` to `packaging/qwen/runner-linux-x64.json` and set
`url` to `https://huggingface.co/runboubou/runtimes/resolve/<commit>/qwen/linux-x64/<sha256>.tar.gz`,
with the commit the upload created. Never replace an uploaded runner.

`boubou serve --apis` with `speech`, `transcription` or both runs on the CPU. It
downloads a second runner without the CUDA libraries, the language model server
and the conversation packages: 0.33 GB, 1.1 GB unpacked. The package carries its
manifest as `qwen/runtime-cpu.json`. An installed full runner serves these too, and
the first conversation downloads the full runner. Build the CPU runner in a folder of its
own, then publish it the same way, with its manifest as
[`runner-linux-x64-cpu.json`](runner-linux-x64-cpu.json):

```sh
python3 -B packaging/qwen/build_runner.py --cpu "$cpu"
```

`requirements-linux-cpu.lock` repeats the versions of `requirements-linux.lock`,
with PyTorch's CPU build. Change both together. A source build whose full runner is
not installed yet needs `runner-linux-x64-cpu.json` as `$out/runtime-cpu.json` for `--apis`.

The full runner is one 3.6 GB archive, 6.2 GB unpacked, shared by every profile.
PyTorch and its CUDA libraries are 2.7 GB of its 3.3 GB of wheels, and all
voice packages together are 0.17 GB, so voices are not separate downloads.
Every profile shares 5.3 GB of models (Parakeet and Qwen3.5-4B); a voice adds
0.02 to 3.3 GB.

Measured on Ubuntu 24.04 with an RTX 5090 (driver 595.84), a Ryzen 9 9950X and
about 110 MB/s from Hugging Face:

| Step | Result |
| --- | --- |
| First `pull kokoro:82m` from a source build | 87 s |
| Runner and models from Hugging Face, eight connections | 27–110 MB/s (one connection: 10–21 MB/s) |
| Verify the runner and models on each start | 1.7 s |
| `run` until it is ready to talk | 14–16 s |
| Peak GPU memory | 6.3–7.3 GiB; OmniVoice 8.3 GiB |
| First audio after a text turn (`smoke.py`) | 0.5–0.8 s for most voices; up to 1.2 s |

Not on Linux: ChatTTS, which takes about 9 s to voice its first sentence on
CUDA too. Not yet: Qwen3-TTS, whose CUDA 13 qwentts.cpp wheel lacks RTX 50
kernels and whose PyTorch path fails with Transformers 5.18; the Whisper
entries and so Mandarin conversations; and the presets with other Qwen3.5 sizes
or Whisper tiny.
