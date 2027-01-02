# Run one model

```sh
boubou list
boubou run qwen3.5:2b
boubou run phonon "Hello"
boubou run phonon "The last ferry leaves at sunset." > ferry.wav
boubou run whisper-tiny ferry.wav
boubou run earshot:1.2 speech-16k.wav --offline
```

`boubou run MODEL [INPUT] [--backend ID] [--voice NAME] [--offline] [-o PATH]`

[Install BouBou](../desktop/README.md) or [build the CLI and workers together](../engines/README.md#build-the-workers). Choose a listed model, a short name like `qwen3.5:2b` or a [Hugging Face export](#try-a-hugging-face-model). The model selects the task. Use `--backend` to require a backend and `--offline` to prevent downloads.

| Task | Input | Standard output |
| --- | --- | --- |
| Chat | UTF-8 text that fits a 2 MiB encoded request and the model context | One streamed answer per turn |
| Transcription | WAV, FLAC, MP3 or Ogg file | Transcript and newline. Silence can produce a blank line. |
| Speech | Up to 4,096 characters of UTF-8 text | Playback in a terminal, mono 24 kHz PCM16 WAV when redirected |
| Detection | Mono 16 kHz PCM16 WAV file | JSON with `model` and either `segments` with `start_ms` and `end_ms`, or turn completion `probability` |

Audio files can be up to 25 MiB and 600 seconds. Quote paths and text with spaces. Use `--` before input starting with a hyphen. For long or sensitive text, pipe stdin and omit the input or pass `-`. Explicit input takes precedence.

**Chat.** Omit the prompt in a terminal for a conversation. Each line starts a turn. If a prompt is too long, try a shorter one. A truncated reply leaves your question in the chat and omits the partial answer. Inference errors end the session. Press Ctrl-C to interrupt.

**Speech.** Run `boubou run phonon` to type one line at a time and hear it read aloud. Enter `/bye` to leave. Playback keeps no file. Piped text is read as one input. Choose a voice with `--voice`. For a reference recording, use the [speech API](../server/README.md#voice-cloning).

Redirect or pipe the output for a WAV without playback. Your shell can overwrite the destination even if synthesis fails. Use `-o PATH` to protect existing files, to get an absolute path on stdout or in PowerShell before 7.4, which treats redirected output as text. On Windows, named files require a volume with private ACLs. Explicit `-o -` still requires redirection.

## Voice conversation

```sh
boubou realtime
```

The terminal shows the recognition model, language model, speech model and voice. On first use, confirm any missing download. Allow microphone access when prompted. Wait for `Listening...`, then speak. The default voice speaks English. Use headphones to keep the microphone from picking up replies.

- Speak over an answer or press Space to interrupt. While idle, Space mutes or resumes the microphone.
- Press Enter to type a question, then Enter to send it.
- Press Tab to choose models with the arrow keys. Enter starts a fresh session and prints a command you can reuse. Esc cancels the change.
- Press Esc during a conversation or Ctrl-C to finish.

You can set any stage directly with `--stt`, `--llm`, `--tts` or `--voice`. For example, `boubou realtime --llm qwen3.5:2b --voice Juniper` keeps the default recognition and speech models.

Conversation runs locally in an interactive terminal. BouBou keeps no recording or transcript file. Text can remain in terminal scrollback.

## Try a Hugging Face model

```sh
boubou run hf.co/unsloth/SmolLM3-3B-GGUF "Explain gravity"
boubou run hf.co/unsloth/gemma-3-1b-it-GGUF:Q5_K_M "What makes rainbows?"
boubou run https://huggingface.co/ggerganov/whisper.cpp/blob/main/ggml-tiny-q8_0.bin sample.wav
```

Use a public Hugging Face page or `hf.co/owner/repo[@commit][/path]`. Pin revisions with a full 40-character commit. For chat, choose a single-file GGUF with a built-in template. The installed llama.cpp worker checks compatibility, including for unlisted models. Check the reported chat capabilities again after an update.

A single candidate runs directly. For several quantizations of the same GGUF, BouBou prefers a unique standard `Q4_K_M`. An explicit file, quantization, backend or voice must match exactly. When several choices remain, use the terminal menu or copy one of the commands printed to stderr. Scripts never have to answer a prompt. Only the selected files download.

If discovery skips a complete GGUF in an adapter or projector folder, paste the file's page URL. BouBou checks the file itself. Adapters, projectors and individual shards cannot run on their own.

Repeat the same command to reuse the saved revision, even offline. Equivalent links share a name. A repository, an explicit file or quantization and a different `--voice` each have separate selections.

```sh
boubou doctor hf.co/unsloth/SmolLM3-3B-GGUF
boubou pull hf.co/unsloth/SmolLM3-3B-GGUF
```

`doctor` checks the local copy. `pull` updates the selected file and speaker, keeping the previous version if the update fails. Use `pull --offline` for local verification or `pull ID` to repair an exact version online.

See [reader and device requirements](../runtime/models/README.md) for Apple silicon and x86-64 Linux with worker isolation.

## Save an exact version

```sh
boubou pin hf.co/unsloth/SmolLM3-3B-GGUF -o writer.json
boubou run @writer.json "Explain gravity" --offline
boubou pin hf.co/ggerganov/whisper.cpp/ggml-tiny-q8_0.bin -o stt.json
boubou doctor @stt.json
boubou run @stt.json sample.wav --offline
boubou pin hf.co/strangelab/silero-vad-v6.3-16k-onnx-fp16-storage > vad.json
```

`pin` exports the version that `run` would use. With a saved name it verifies the files locally. On first use it can download the model. Ship the small JSON record with your app. A later `pull` leaves that record unchanged.

For speech, select one or more English speakers. The first is the default. Bundling multiple speakers leaves single-speaker selections unchanged. Kokoro uses the speaker ID from the same export. A separate Phonon voice needs the base and its own source. Quote labels with spaces.

```sh
boubou pin hf.co/onnx-community/Kokoro-82M-v1.0-ONNX/onnx/model_uint8.onnx \
  --voice af_sky --voice "Second voice=am_michael" -o speech.json
boubou run @speech.json "Time to leave" --voice "Second voice" -o line.wav
boubou pin phonon:31m-en \
  --voice Marlowe=hf.co/gradium/phonon-voices/voices/Bla6SbVMczYnOhfK.safetensors -o narrator.json
```

On another host, use `boubou pull @speech.json` to stage the default speaker. Repeat with `--voice "Second voice"` for each additional speaker you need offline. Verified shared files count once. Use `boubou doctor @speech.json` to check the selection locally.

`boubou list --pins` prints saved IDs. Replace `ID` below with a complete `bd1.` ID.

- `boubou pin ID -o copy.json` exports the saved record without contacting the Hub.
- `boubou forget ID` releases the ID and its saved names. Shared files stay on disk. Keep the original JSON to restore it with `boubou pull @file.json` or `boubou pull --offline @file.json` if the assets are still cached.

## Model storage

Desktop, `run` and `serve` share one data root per OS account.

| System | Default model directory |
| --- | --- |
| macOS and Linux | `~/.boubou/models` |
| Windows | `%LOCALAPPDATA%\BouBou\models` |

Back up `models` for all files, saved names, IDs and partial downloads. Keep [service credentials](../server/README.md#connect-from-the-same-account) in `serve` private.

Desktop uses the account default. For another CLI or service root, pass `--cache-dir PATH` or set `BOUBOU_HOME`. The flag takes precedence. Use the same root for `pull`, `run` and `serve`. Each needs a writable local directory. Worker memory reservations span all roots.

## Run alongside apps

`run` needs no server or API key. It shares model files with [`boubou serve`](../server/README.md#start-a-local-server) but starts its own workers, which need separate memory.

Prompts, progress and errors go to stderr. Check the exit code before using stdout. A failed answer can leave partial text.

| Exit | Meaning |
| --- | --- |
| 0 | Success |
| 1 | Runtime or I/O failure, including an incomplete reply |
| 2 | Invalid options, model choice or input |
| 130 | Interrupted |
