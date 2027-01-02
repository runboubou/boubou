<p align="center">
  <a href="https://runboubou.com/"><img src="assets/boubou-logo.png" width="96" height="96" alt="BouBou toucan" /></a>
</p>

<h1 align="center">BouBou</h1>

<p align="center">
  <strong>BouBou is an open-source runtime for local voice AI.</strong><br />
  Run speech and language models on your computer. Share them across apps through one local API.
</p>

<p align="center">
  <a href="https://runboubou.com/download/"><img src="assets/install.svg" width="112" height="40" alt="Install BouBou" /></a>&nbsp;&nbsp;
  <a href="https://discord.gg/boubou"><img src="assets/discord.svg" width="128" height="40" alt="Join Discord" /></a>
</p>

<p align="center">
  <a href="https://runboubou.com/">Website</a> ·
  <a href="https://runboubou.com/docs/">Docs</a> ·
  <a href="https://runboubou.com/research/">Research</a>
</p>

## Install BouBou v0.1.1

Download the installer or run **one** command for your system.

**macOS 15+** (Apple silicon) · [BouBou.dmg](https://dl.runboubou.com/macos/0.1.1/BouBou.dmg)

```sh
curl -fsSL https://runboubou.com/install.sh | sh
```

```sh
brew install boubou
```

**Windows 11** (x64, PowerShell) · [BouBou-Setup.exe](https://dl.runboubou.com/windows/0.1.1/BouBou-Setup.exe)

```powershell
irm https://runboubou.com/install.ps1 | iex
```

```powershell
winget install BouBou
```

**Linux** (x86_64, glibc) · [.tar.gz](https://dl.runboubou.com/linux/0.1.1/BouBou-linux-x64.tar.gz) · [.deb](https://dl.runboubou.com/linux/0.1.1/BouBou-linux-x64.deb) · [.rpm](https://dl.runboubou.com/linux/0.1.1/BouBou-linux-x64.rpm)

```sh
curl -fsSL https://runboubou.com/install.sh | sh
```

After installing a DEB or RPM, open **BouBou Installer**. If your shell can’t find `boubou`, [check your PATH](desktop/README.md#first-use).

## Quick start

### BouBou Run

Turn a sentence into speech directly in your terminal. No server is required.

```sh
boubou run pocket-tts:english_2026-10 "The first boat leaves at sunrise."
```

To save the audio and transcribe it with Whisper, redirect the output to a new filename. The shell can overwrite an existing file. In [PowerShell before 7.4](https://learn.microsoft.com/powershell/module/microsoft.powershell.core/about/about_redirection), replace `> boubou.wav` with `-o boubou.wav` to preserve binary audio.

```sh
boubou run pocket-tts:english_2026-10 "The first boat leaves at sunrise." > boubou.wav
boubou run whisper-tiny boubou.wav
```

BouBou downloads each model on first use. You can then run it offline. No account or cloud API key required.

For a two-way voice conversation, run [`boubou realtime`](cli/README.md#voice-conversation). Speak over a reply to interrupt it.

### BouBou Server

Apps connect to the local API at `https://127.0.0.1:2682`. Choose one way to start it.

- **Desktop** — Open BouBou and approve model downloads when prompted.
- **Terminal** — Leave the server running. Skip `boubou pull` if you already ran Whisper above.

```sh
boubou pull whisper-tiny
boubou serve
```

Clone this repository and open a new terminal at its root. Use the WAV you saved above or download [the sample](https://runboubou.com/examples/sunrise.wav) as `boubou.wav`. Run the [example client](server/examples/README.md) with Node.js 22.18 or later.

```sh
node server/examples/client.mjs transcribe whisper-tiny boubou.wav
```

For the sample, both Run and Server should print **“The first boat leaves at sunrise.”**

## Use cases

| Use case | Example | Try it |
| --- | --- | --- |
| **Speech detection** | Find the start and end of speech in a meeting recording. | [Detect speech](https://runboubou.com/docs/local-ai/server/api/detections/) |
| **Speech to text** | Dictate a message, an email or a prompt instead of typing. | [Transcription guide](https://runboubou.com/docs/local-ai/server/api/transcriptions/) |
| **Text to speech** | Have an audiobook reader narrate a chapter offline. | [Browse voices](https://runboubou.com/#voices) |
| **Voice cloning** | Use a short recording and its transcript to read a new line in your voice. | [Original](https://runboubou.com/examples/reference.wav) · [New line](https://runboubou.com/examples/cloned.wav) |
| **Realtime** | Build a voice assistant you can interrupt mid-sentence. | [Hear a conversation](https://runboubou.com/examples/crossing.wav) |
| **Robots** | Have a robot give directions using a model on a nearby PC. | [Robot demo](https://runboubou.com/products/robots/) |
| **Smart homes** | Say “Dim the lights to 30%.” Your app checks the request and adjusts the lights. | [Tool calls](server/realtime/README.md#tools) |
| **Games and mods** | Give characters a voice or let a rival choose among moves your game allows. | [Game Link](game-link/README.md) |

### Game Link in action · Someone for Project Zomboid

[Someone](https://runboubou.com/someone/) is a Project Zomboid mod built with Game Link. Ask Grace, “Can you wait here while I look for supplies?” She can answer out loud and decide whether to stay. The conversation runs on your PC.

To build your own mod, open BouBou Desktop on macOS or Windows and follow the [Project Zomboid tutorial](https://runboubou.com/docs/game-link/games/project-zomboid/). The [Lua examples](game-link/lua/README.md) cover speech, captions, dialogue and voice chat.

## Documentation

- [BouBou Run](https://runboubou.com/docs/local-ai/run/) — List models with `boubou list` or [run a model from Hugging Face](cli/README.md#try-a-hugging-face-model).
- [BouBou Server](https://runboubou.com/docs/local-ai/server/) — Connect an app to the [local API](https://runboubou.com/docs/local-ai/server/api/), [clone a voice](https://runboubou.com/docs/local-ai/server/api/voice-cloning/) or [start a realtime session](https://runboubou.com/docs/local-ai/server/realtime/).
- [Game Link](https://runboubou.com/docs/game-link/) — Use the [Lua client](game-link/lua/README.md) or implement the [file protocol](game-link/README.md#file-protocol).

[Installation guide](https://runboubou.com/docs/local-ai/installation/) · [Build from source](engines/README.md#build-the-workers) · [Developer guides](https://runboubou.com/docs/) · [OpenAPI](server/openapi.json) · [Docs for AI assistants](https://runboubou.com/llms.txt)

## Explore BouBou

- [Local Voice AI](https://runboubou.com/docs/local-ai/) — See how apps and robots listen and reply.
- [Game Link](https://runboubou.com/products/game-link/) — See local AI in games and mods.
- [OpenMachine](https://openmachine.app/) — Run AI agents that learn from their work on your machine.
- [BouBou Runtime](https://runboubou.com/#architecture) — See how apps share one installation and the same model files.
- [Research](https://runboubou.com/research/) — Hear how fine-tuning changes a voice model.

## Contributors

<a href="CONTRIBUTING.md"><img src="https://contrib.rocks/image?repo=runboubou/boubou&amp;max=1000&amp;columns=12" alt="BouBou contributors" /></a>

[MIT License](LICENSE) · © 2026 BouBou
