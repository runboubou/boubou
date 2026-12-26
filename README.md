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

## Connect your app

On Apple Silicon or Windows, open BouBou. From the CLI on those systems or x86-64 Linux, run `boubou serve`. Connect to `http://127.0.0.1:2682/v1`. Your app picks the model on each request. Discovery starts no models. On Windows, [use the local key](https://runboubou.com/docs/api/#windows) for speech, transcription and detection.

| Task | Local API | Result |
| --- | --- | --- |
| Transcribe a recording | `POST /v1/audio/transcriptions` | Text |
| Read text aloud | `POST /v1/audio/speech` | WAV or PCM audio |
| Find speech in a recording | `POST /v1/audio/detections` | Speech intervals |
| Register a private voice on Apple Silicon | `POST /v1/audio/voices` | Voice ID and key |
| Talk in real time | `WebSocket /v1/realtime` | Live audio and events |

<details>
<summary>Try it on a Mac or Linux with curl</summary>

List the models, then read one line with Pocket TTS. On Apple silicon, [standalone speech](engines/README.md#standalone-speech-on-apple-silicon) runs in Rust without Python, a recognizer or a language model.

```sh
curl -fsS http://127.0.0.1:2682/v1/models
curl -fsS http://127.0.0.1:2682/v1/audio/speech \
  -H 'Content-Type: application/json' \
  -d '{"model":"pocket-tts:english_2026-10","voice":"alba","input":"The last ferry leaves at sunset."}' \
  -o ferry.wav
```

</details>

See the [API guide](https://runboubou.com/docs/api/) for model selection, private voices and Realtime. You can also [serve a fixed profile](https://runboubou.com/docs/api/#serve-a-fixed-profile) or [connect through local files](https://runboubou.com/docs/mailbox/).

## Voice as an interface

> **“Mark this spot.”**

An audiobook player can save a **bookmark**, a game can drop a **map pin**, and a robot can record a **waypoint**.

1. **Context.** Your app chooses what information to share and which tools to offer.
2. **Conversation.** BouBou interprets speech locally. With Realtime tools enabled on `main`, it can answer directly or propose a tool call.
3. **Action.** Your app checks permissions, runs approved actions and returns the result. It decides what to remember.

## Contributors

<img src="https://contrib.rocks/image?repo=runboubou/boubou&amp;max=1000&amp;columns=12" alt="BouBou contributors" />

MIT License · © 2026 BouBou
