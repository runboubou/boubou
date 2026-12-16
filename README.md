<p align="center">
  <img src="assets/boubou-logo.png" width="104" height="104" alt="Boubou toucan logo" />
</p>

<h1 align="center">Boubou</h1>

<p align="center">
  <strong>Talk with AI out loud, on your own machine.</strong><br />
  Open voice models. One command. No account.
</p>

<p align="center">
  <a href="https://runboubou.com/"><img src="https://img.shields.io/badge/Website-runboubou.com-141414?style=flat-square" alt="Website" /></a>
  <a href="https://discord.gg/SPz5v4Qf86"><img src="https://img.shields.io/badge/Discord-Join-5865F2?style=flat-square&amp;logo=discord&amp;logoColor=white" alt="Discord" /></a>
  <a href="https://x.com/RunBoubou"><img src="https://img.shields.io/badge/X-Follow-181717?style=flat-square&amp;logo=x&amp;logoColor=white" alt="X" /></a>
</p>

<p align="center">
  <a href="https://runboubou.com/"><strong>runboubou.com</strong></a> · <a href="https://runboubou.com/models/">Models</a> · <a href="https://runboubou.com/connect/">Phones and robots</a>
</p>

<p align="center">
  <img src="assets/boubou-banner.svg" width="1040" alt="Boubou — Talk to AI. Keep it on your machine. Open models. One command. A natural conversation." />
</p>

## Quick start

```sh
npx boubou@beta
```

Apple Silicon Mac with macOS 13.3+ and Node.js 18+. Allow microphone access, then speak.

1. **One command.** `npx boubou@beta` opens Boubou in your terminal.
2. **Voices that fit your Mac.** Boubou checks the chip, memory and free disk, and lists only the voices this Mac can run.
3. **Pick a language and a voice.** On [runboubou.com/models](https://runboubou.com/models/), open a model, choose a language and a voice, and copy the command the page writes. Boubou sets up the rest: what hears, what thinks and what speaks. Each page says which Mac it needs.

   ```sh
   npx boubou@beta run qwen3-tts:0.6b-customvoice --voice ono_anna
   ```

4. **Talk from a phone or a robot.** Scan a QR code with a phone or give a Realtime robot the address and port printed by `serve`. [Guides with pictures](https://runboubou.com/connect/)

   ```sh
   npx boubou@beta serve qwen3-tts:0.6b-customvoice
   ```

<p align="center">
  <img src="assets/terminal-demo.svg" width="1040" alt="Run boubou, choose a local model, speak, hear a reply, and interrupt by speaking again. An illustrative terminal workflow." />
</p>

<p align="center">
  <sub>Illustrative conversation; setup time condensed.</sub><br />
  <kbd>Esc</kbd> pause · <kbd>Enter</kbd> resume · <kbd>Ctrl+C</kbd> quit
</p>

Pause to send a turn. After 30 seconds of continuous speech, Boubou sends the turn automatically and listens for the next one after a brief pause.

<details>
<summary>Linux and building from source</summary>

`npx boubou@beta` also opens the menu on x86-64 Linux, with the Liquid models that fit the computer. Voices that need an NVIDIA GPU are on [runboubou.com/models](https://runboubou.com/models/): copy a command there and paste it into the menu's last row.

To build from source, you need Rust 1.91+ and Xcode Command Line Tools on macOS. On Linux, install a C compiler, `pkg-config` and ALSA development headers.

```sh
git clone https://github.com/runboubou/boubou.git
cd boubou
cargo build --locked --release
./target/release/boubou
```

Liquid models also run on arm64 Linux built from source. Linux needs glibc 2.38+, OpenSSL 3 and `libgomp`.

</details>

<details>
<summary>More commands</summary>

```sh
npx boubou@beta list
npx boubou@beta pull LFM3-Omni-2B
npx --offline boubou@beta run LFM3-Omni-2B --offline
npx boubou@beta doctor LFM3-Omni-2B
npx boubou@beta ask LFM3-Omni-2B photo.png "What is in this picture?"
npx boubou@beta clone
npx boubou@beta voices
```

Use [`voices --inspect NAME`](API.md#inspect-a-local-voice) to check one clone's reader, terms and revision without changing the library.

`clone` opens a page in your browser on the Mac. Record yourself reading a sentence or upload a clip. Preview the voice, give it a name, then talk with it on this Mac using the `run` command printed by `voices`. Your library stays private from phones and API clients, even with the API key.

The first time, `clone` downloads Qwen3-TTS Base weights, which clone, and Whisper, which writes down what a clip says. A Mac with about 24 GB of memory or more clones with the 1.7B weights, which misread fewer words; others use the 0.6B ones. Voices in 20 more languages, such as Arabic, Hindi, Thai and Vietnamese, are read by VoxCPM2 (Apache-2.0), which Boubou downloads (3.2 GB) the first time such a voice speaks; a conversation with one hears through Whisper and replies in its language. Voices in the other 70 languages Whisper hears, such as Cantonese, Ukrainian and Persian, are read by OmniVoice, whose model allows noncommercial use only (CC BY-NC 4.0): they speak once you accept its terms on the clone page or with `voices --accept-noncommercial`, which Boubou records on this computer. The commands `voices` prints use the same size. The page checks each take before you save it: whether the voice is faint, distorted or noisy, how much of it is speech, and whether it says the words it should. `voices --check <wav>` checks a file the same way.

`voices` lists your voices with the commands that use them. They stay in `~/Library/Application Support/boubou/voices` on macOS or `~/.local/share/boubou/voices` on Linux: each is `<name>.wav` and `<name>.json`, its words. A WAV of one voice, 3 to 30 seconds, put there becomes a voice once `clone` writes down what it says; renaming the file renames the voice. On a Mac, each voice also gets `<name>.command` there: double-click it to talk with the voice. Choose another folder on the clone page or with `voices --folder <path>`; `--voices-dir` uses one for a single command. `voices --export <zip> [names]` and `voices --import <zip>` copy voices between computers; the page has the same buttons.

With a built-in voice, `serve` prints a browser link and a QR code for a phone on the same Wi-Fi. One client can use the conversation at a time. Keep the printed link private: it contains the access key. `--local` listens only on this computer. By default, `serve` requests a trusted certificate from `lan.runboubou.com`, whose name includes the host's local IP address; its private key stays on the host. `--local`, `--self-signed` or `--offline` avoids that service.

Modular models also expose [OpenAI-compatible Realtime, speech and transcription endpoints](API.md) through `serve`. `GET /v1/models` lists `boubou`. `POST /v1/audio/transcriptions` writes down a WAV, FLAC, Ogg or MP3 recording with the model's own speech recognition. The `-whisper` entries hear languages other than English. With a built-in default, `GET /v1/audio/voices` lists the available built-in speakers, default first. The speech endpoint uses the requested `voice` from that list. Unlisted names use the default unless you request [strict matching](API.md#voice-access). Texts sent together are read one after another, in the order they came.

Starting `serve` with a cloned voice leaves model listing and file transcription available. The voice list, speech, Realtime and phone calls are blocked. [Restart with a built-in voice](API.md#voice-access) or omit `--voice` to enable them.

Apps with file access can use the [local mailbox](docs/link.md) to talk to a modular model in `run` and handle its action requests.

On a shared computer or behind a proxy, add `--require-key` to `serve`. Every API client then needs the printed key. By default, native apps using the printed loopback URL can omit the key. Web apps and clients behind a proxy always need it. LAN calls require HTTPS or WSS, except for direct, address-only Realtime robots approved in the terminal. See [API connections and key migration](API.md#choosing-a-connection).

Each model page on the website also lists its versions and how to [swap a component](https://runboubou.com/models/qwen3-tts/#swap-title) of a modular model. Use `npx boubou@beta --help` or `npx boubou@beta <command> --help` for every option.

</details>

<details>
<summary>Updates and the cache</summary>

The npm launcher checks for updates before a command, at most once an hour. In a terminal it asks before updating to the newest version on your release channel; in scripts it updates without asking. If the check or installation fails, it warns and uses the last available version. `--offline`, `doctor` and `BOUBOU_NO_UPDATE_CHECK=1` skip the check.

Models and runtimes stay in `~/Library/Caches/boubou` on macOS or `~/.cache/boubou` on Linux across updates; set `BOUBOU_HOME` to choose another folder. Voices you clone stay outside the cache; Boubou moves those that earlier versions kept in its `voices` folder. A runtime update downloads only the files that changed.

</details>

## How it works

Rust connects your microphone and speakers to a local model server, with echo cancellation and speech detection.

- **One audio model:** Liquid models hear, think and speak through llama.cpp.
- **A modular pipeline:** speech recognition → Qwen → your choice of voice. See [models and runtimes](packaging/qwen/README.md).

**Inference runs on your machine.** No account, cloud model API key or telemetry. With `run`, audio stays on this computer. After downloading the models, use `--offline` to run without a network; with npx, pass `--offline` before the package name too. Update checks go through npm to your configured registry and never include audio, transcripts or model files.

## Contributors

Built in the open. Thanks to everyone helping Boubou find its voice.

<a href="https://github.com/runboubou/boubou/graphs/contributors">
  <img src="https://contrib.rocks/image?repo=runboubou/boubou&amp;max=1000&amp;columns=12" alt="Boubou GitHub contributors" />
</a>

[All contributors](https://github.com/runboubou/boubou/graphs/contributors) · [Contribute to Boubou](CONTRIBUTING.md) · [Report a security issue](SECURITY.md)

---

[MIT](LICENSE), except the character on `serve`'s phone page ([`src/serve/character.webp`](src/serve/character.webp)): © 2026 bella chai, all rights reserved. It may be used only as part of Boubou.
