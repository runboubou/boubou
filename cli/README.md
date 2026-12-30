# Run one model

```sh
boubou list
boubou run qwen3.5:2b
boubou run pocket-tts:english_2026-10 "The last ferry leaves at sunset." --voice alba -o ferry.wav
boubou run whisper-tiny ferry.wav
boubou run earshot:1.2 speech-16k.wav --offline
```

`boubou run MODEL [INPUT] [--backend ID] [--voice NAME] [--offline] [-o PATH]`

Use a CLI build that includes `run` and keep the [matching workers](../engines/README.md#build-the-workers) beside it. Choose a model from `boubou list` or try a compatible Hub export. The model determines the task. Use `--backend` to require a specific backend. Use `--cache-dir PATH` or set `BOUBOU_HOME` to choose the cache. The first run can download files. Pass `--offline` to require a local copy.

| Task | Input | Standard output |
| --- | --- | --- |
| Chat | UTF-8 text that fits a 2 MiB encoded request and the model context | One streamed answer per turn |
| Transcription | WAV, FLAC, MP3 or Ogg file | Transcript and newline. Silence can produce a blank line. |
| Speech | Up to 4,096 characters of UTF-8 text | Absolute path to a mono 24 kHz PCM16 WAV |
| Detection | Mono 16 kHz PCM16 WAV file | JSON with `model` and either `segments` with `start_ms` and `end_ms`, or turn completion `probability` |

Audio inputs can be up to 25 MiB and 600 seconds long. Quote text and paths containing spaces. Put `--` before input beginning with a hyphen. Use `-` for standard input, or omit the input when piping. Explicit input takes precedence. For sensitive text, a pipe avoids putting it in shell history or process arguments.

In a terminal, omit the chat prompt to start a conversation. Each line starts a turn. The session retains history within the model’s context budget. An oversized turn or an answer cut short by the output limit returns to the prompt. Partial answers stay out of history. Inference errors end the session, including a GGUF reply that ends inside a reasoning block. End input to leave, or press Ctrl-C to interrupt.

Pipe long prompts to avoid terminal line limits. A single question supplied as an argument or through stdin can use all the tokens left after counting the prompt.

Only speech runs accept `--voice` and `-o`. Use the default voice or name a built-in one. For a reference recording, use the [speech API](../server/README.md#voice-cloning). BouBou saves `boubou.wav` in the working directory, then `boubou-2.wav` and so on. Supply a new path with `-o`. On Windows, choose a volume that supports private access control lists (ACLs). BouBou never replaces an existing file or plays the audio. With redirected stdout, `-o -` emits the complete WAV alone. Prefer a path if your shell converts binary output to text.

## Try a Hugging Face model

```sh
boubou run hf.co/unsloth/SmolLM3-3B-GGUF "Explain gravity"
boubou run hf.co/unsloth/gemma-3-1b-it-GGUF:Q5_K_M "What makes rainbows?"
boubou run https://huggingface.co/ggerganov/whisper.cpp/blob/main/ggml-tiny-q8_0.bin sample.wav
```

For text chat, try a single-file GGUF with a built-in chat template. The family can be absent from `boubou list`. BouBou checks the selected file with the installed llama.cpp worker. No model settings are required. After an online `pull`, check the reported chat capabilities. An update can change them. Use `boubou doctor @writer.json` to check an exact version locally.

Use a public repo, file or folder on Hugging Face. Paste its HTTPS page or type `hf.co/owner/repo[@commit][/path]`. For a fixed revision, use the full 40-character commit.

A single candidate runs directly. For several quantizations of the same GGUF, BouBou prefers a unique standard `Q4_K_M`. An explicit file, quantization, backend or voice must match exactly. When several choices remain, use the terminal menu or copy one of the commands printed to stderr. Scripts never have to answer a prompt. Only the selected files download.

If discovery skips a complete GGUF in an adapter or projector folder, paste the file's page URL. BouBou checks the file itself. Adapters, projectors and individual shards cannot run on their own.

After the first successful setup, repeat the same command offline. Even online, BouBou skips the Hub and shows the saved file and revision on stderr. Equivalent links share a name in this cache. A bare repository, an explicit file or quantization and a different `--voice` each have their own selection.

```sh
boubou doctor hf.co/unsloth/SmolLM3-3B-GGUF
boubou pull hf.co/unsloth/SmolLM3-3B-GGUF
```

`doctor` checks the local copy. `pull` checks for an update to the selected file and speaker. If the update fails, the previous version stays available. Use `pull --offline` to verify it locally or `pull ID` to repair that exact version online. Older caches without saved names need one online setup by name. Existing IDs and JSON still work offline with the files present.

The [reader and device requirements](../runtime/models/README.md) cover Apple silicon and x86-64 Linux with worker isolation. A matching filename alone cannot guarantee compatibility. A trial prints its selection and a command to reproduce it even if the repository changes.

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

Desktop, `run` and `serve` share one data directory per OS account. Use `boubou list --pins` and `boubou forget ID` for the shared store. The separate `--desktop` switch is gone.

| System | Default directory |
| --- | --- |
| macOS | `~/Library/Application Support/boubou/desktop` |
| Windows | `%LOCALAPPDATA%\BouBou` |
| Linux | `$XDG_DATA_HOME/boubou` or `~/.local/share/boubou` |

On Linux the first write needs a writable `~/.local/state/boubou`. BouBou saves the data path in `location` and any previous CLI store path in `previous-cache`. A graphical login and a shell can then find the same models and credentials with different XDG settings.

The first write imports saved model selections from earlier defaults. Files are verified as needed. The original store remains available for rollback. If a name already points to another revision, that choice stays in place. Use the exact ID to select the other revision.

To work separately, set `BOUBOU_HOME` or pass `--cache-dir PATH`. The flag takes precedence. A different directory has its own models and service credentials.

## Run alongside apps

`run` uses its own workers. It needs no Desktop app, listener or API key. An existing service can keep running. Even with shared model files, separate workers need memory. If capacity is unavailable, wait for other work to finish or choose a smaller model. For the local API, use [`boubou serve`](../server/README.md#start-a-local-server).

Prompts, progress and errors go to stderr. Check the exit code before using output. An interrupted or failed answer can leave partial text on stdout.

| Exit | Meaning |
| --- | --- |
| 0 | Success |
| 1 | Runtime or I/O failure, including an incomplete reply |
| 2 | Invalid options, model choice or input |
| 130 | Interrupted |
