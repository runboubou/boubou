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
boubou run hf.co/unsloth/SmolLM3-3B-GGUF "Explain gravity"
boubou run whisper-tiny sample.wav
boubou run kitten-tts:nano-0.8-int8 "Hello"
boubou run silero-vad:5 speech-16k.wav
```

Use the command bundled with [BouBou](desktop/README.md) or [build the CLI and workers](engines/README.md#build-the-workers) together. The command downloads missing files and runs the model directly. Speech saves a WAV and prints its path. Use `--offline` to stay local. On Apple silicon and supported x86-64 Linux hosts, [try a compatible Hugging Face export and save the exact version](cli/README.md#try-a-hugging-face-model).

## Connect your app

Open BouBou from the Mac menu bar, the Windows tray or Applications on Linux. For a standalone service, run `boubou serve`. Apps in the same OS account share the [local API](server/README.md) and model files.

Try the [example client](server/examples/README.md) from the repository root with Node 22.18 or later. It reads the local credentials and checks that the model is ready before sending your prompt.

```sh
node server/examples/client.mjs generate qwen3.5:2b "Explain gravity"
```

| Task | Local API | Result |
| --- | --- | --- |
| Generate a single reply | [`POST /api/generate`](server/README.md#plain-generation) | Text, streamed by default |
| Transcribe a recording | `POST /v1/audio/transcriptions` | Text |
| Read text in a built-in or [reference voice](server/README.md#voice-cloning) | `POST /v1/audio/speech` | WAV or PCM audio |
| Find speech in a recording | `POST /v1/audio/detections` | Speech intervals |
| Ask a text question, use tools or talk by voice | [`WebSocket /v1/realtime`](server/realtime/README.md) | Text, proposed calls or audio |

Choose models independently for each operation. See [curl examples](server/README.md#call-the-local-api-with-curl) for direct requests and [Game Link](game-link/README.md) for the local mod interface.

## Voice as an interface

> **“Mark this spot.”**

An audiobook player can save a **bookmark**, a game can drop a **map pin**, and a robot can record a **waypoint**.

1. **Context.** Your app chooses what information to share and which tools to offer.
2. **Conversation.** BouBou interprets speech locally. It can answer directly or propose a tool call.
3. **Action.** Your app checks permissions and runs approved actions. It decides what to remember and what to share with the next request.

## Contributors

<img src="https://contrib.rocks/image?repo=runboubou/boubou&amp;max=1000&amp;columns=12" alt="BouBou contributors" />

MIT License · © 2026 BouBou
