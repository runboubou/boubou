<p align="center">
  <img src="assets/boubou-logo.png" width="80" height="80" alt="BouBou toucan" />
</p>

<h1 align="center">BouBou</h1>

<p align="center">
  <strong>Open-source infrastructure for local voice AI.</strong><br />
  Runs offline after setup. No account or cloud API key required.
</p>

<p align="center">
  <a href="https://runboubou.com/download/"><img src="assets/install.svg" width="112" height="40" alt="Install BouBou" /></a>&nbsp;&nbsp;
  <a href="https://discord.gg/boubou"><img src="assets/discord.svg" width="128" height="40" alt="Join Discord" /></a>
</p>

<p align="center">
  <img src="assets/boubou-runtime.svg" width="1040" alt="Dictation apps, audiobook readers, games and robots can use BouBou for speech recognition, language models and speech synthesis." />
</p>

BouBou downloads and runs speech and language models on your computer. Apps can use the same local runtime without bundling their own models.

## What you can build

- **Dictation.** Turn a recording into editable text and insert it at the cursor.
- **Audiobooks.** Narrate a chapter in the reader’s chosen voice and resume from a bookmark.
- **Games.** Let players talk to characters who know what just happened in the game.
- **Robots.** Run the models on a nearby computer so a small robot can hold a conversation.

## Try a model in the terminal

```sh
boubou run qwen3.5:2b "What is 2 + 2?"
boubou run hf.co/unsloth/Qwen3.5-2B-GGUF "Explain gravity"
boubou run whisper-tiny sample.wav
boubou run kitten-tts:nano-0.8-int8 "Hello"
boubou run silero-vad:5 speech-16k.wav
```

Use a CLI build with `run` and the [matching workers](engines/README.md#build-the-workers). The command downloads missing files and runs the model directly. Speech saves a WAV and prints its path. Use `--offline` to stay local. On Apple silicon and supported x86-64 Linux hosts, [try a compatible Hugging Face export and save the exact version](cli/README.md#try-a-hugging-face-model).

## Connect your app

On a Mac with Apple silicon or a Windows PC, open BouBou. From the CLI on those systems or x86-64 Linux, run `boubou serve`. Connect to `http://127.0.0.1:2682/v1`. Your app picks the model on each request. Discovery starts no models. On Windows, [use the local key](server/README.md#start-a-local-server) for every request.

| Task | Local API | Result |
| --- | --- | --- |
| Generate a single reply | [`POST /api/generate`](server/README.md#plain-generation) | Text, streamed by default |
| Transcribe a recording | `POST /v1/audio/transcriptions` | Text |
| Read text in a built-in or [reference voice](server/README.md#voice-cloning) | `POST /v1/audio/speech` | WAV or PCM audio |
| Find speech in a recording | `POST /v1/audio/detections` | Speech intervals |
| Ask a text question, use tools or talk by voice | [`WebSocket /v1/realtime`](server/README.md#realtime) | Text, proposed calls or audio |

Use the [Node example](server/examples/README.md) to check the host and prepare a built-in or pinned model before sending content.

<details>
<summary>Try it on a Mac or Linux with curl</summary>

List the models, then read one line with Pocket TTS. With Desktop, [prepare the selected model and voice](server/README.md#desktop-preparation) before sending text. The [native workers](engines/README.md) run offline once the requested files are installed.

```sh
curl -fsS http://127.0.0.1:2682/v1/models
curl -fsS http://127.0.0.1:2682/v1/audio/speech \
  -H 'Content-Type: application/json' \
  -d '{"model":"pocket-tts:english_2026-10","voice":"alba","input":"The last ferry leaves at sunset."}' \
  -o ferry.wav
```

For [voice cloning](server/README.md#voice-cloning), send 3–30 seconds of
WAV, FLAC, MP3, Ogg (Vorbis or Opus) or M4A (AAC-LC) audio with its words
and the new text. The app handles consent and storage.

```sh
curl -fsS http://127.0.0.1:2682/v1/audio/speech \
  -F model=qwen3-tts:0.6b-base -F input='The ferry is here.' \
  -F file=@reference.m4a -F reference_text='We can see the boats from the shore.' \
  -F language=en -o arrival.wav
```

</details>

Choose the models independently for each [Realtime connection](server/README.md#realtime). A text chat needs only `llm`. Here is a voice connection with all three stages.

```text
ws://127.0.0.1:2682/v1/realtime?stt=whisper-base&llm=Qwen3.5-4B-Q4_K_M&tts=pocket-tts:english_2026-10
```

See [Game Link](game-link/README.md) for the local mailbox and the [API guide](https://runboubou.com/docs/api/) for examples.

## Voice as an interface

> **“Mark this spot.”**

An audiobook player can save a **bookmark**, a game can drop a **map pin**, and a robot can record a **waypoint**.

1. **Context.** Your app chooses what information to share and which tools to offer.
2. **Conversation.** BouBou interprets speech locally. It can answer directly or propose a tool call.
3. **Action.** Your app checks permissions and runs approved actions. It decides what to remember and what to share with the next request.

## Contributors

<img src="https://contrib.rocks/image?repo=runboubou/boubou&amp;max=1000&amp;columns=12" alt="BouBou contributors" />

MIT License · © 2026 BouBou
