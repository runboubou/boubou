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

BouBou runs speech and language models on your computer. [Install it once](desktop/README.md) to share the local API and model files across apps in your OS account.

## Try a model in the terminal

```sh
boubou run pocket-tts:english_2026-10 "The ferry is here." -o ferry.wav
boubou run whisper-tiny ferry.wav
boubou run qwen3.5:2b "What is 2 + 2?"
```

On Windows, text generation requires a supported NVIDIA GPU. Run `boubou list` for available models. See the [CLI guide](cli/README.md) for offline use, [Hugging Face models](cli/README.md#try-a-hugging-face-model) and exact versions.

## Connect your app

Open BouBou or run [`boubou serve`](server/README.md#start-a-local-server). Choose a model for each task.

- [Local API](server/README.md#choose-a-route) — generate text, transcribe recordings, synthesize speech or detect voice activity.
- [Example client](server/examples/README.md) — send a prompt or recording from Node.js.
- [Realtime](server/realtime/README.md) — stream a conversation with optional tool calls.
- [Game Link](game-link/README.md) — connect a game mod.

## Voice as an interface

> **“Mark this spot.”**

An audiobook player can save a **bookmark**, a game can drop a **map pin**, and a robot can record a **waypoint**.

Your app chooses the context and tools. BouBou can answer or propose an action. Your app decides what to run and remember.

## Contributors

<img src="https://contrib.rocks/image?repo=runboubou/boubou&amp;max=1000&amp;columns=12" alt="BouBou contributors" />

MIT License · © 2026 BouBou
