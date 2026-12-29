# Run one model

```sh
boubou list
boubou run Qwen3.5-2B-Q4_K_M
boubou run pocket-tts:english_2026-10 "The last ferry leaves at sunset." --voice alba -o ferry.wav
boubou run whisper-tiny ferry.wav
boubou run earshot:1.2 speech-16k.wav --offline
```

`boubou run MODEL [INPUT] [--backend ID] [--voice NAME] [--offline] [-o PATH]`

Use a CLI build that includes `run` and keep the [matching workers](../engines/README.md#build-the-workers) beside it. Choose a model from `boubou list`. The model determines the task. Use `--backend` to require a specific backend. An online run downloads and verifies any missing model files. Use `--cache-dir PATH` or set `BOUBOU_HOME` to choose the cache. With `--offline`, missing files cause an error.

| Task | Input | Standard output |
| --- | --- | --- |
| Chat | UTF-8 text that fits a 2 MiB encoded request and the model context | One streamed answer per turn |
| Transcription | WAV, FLAC, MP3 or Ogg file | Transcript and newline. Silence can produce a blank line. |
| Speech | Up to 4,096 characters of UTF-8 text | Absolute path to a mono 24 kHz PCM16 WAV |
| Detection | Mono 16 kHz PCM16 WAV file | JSON with `model` and either `segments` with `start_ms` and `end_ms`, or turn completion `probability` |

Audio inputs can be up to 25 MiB and 600 seconds long. Quote text and paths containing spaces. Put `--` before input beginning with a hyphen. Use `-` for standard input, or omit the input when piping. Explicit input takes precedence. For sensitive text, a pipe avoids putting it in shell history or process arguments.

In a terminal, omit the chat prompt to start a conversation. Each line starts a turn. Pipe long prompts to avoid terminal line limits. The session retains history within the model’s context budget. A turn that exceeds the context or produces an incomplete answer returns to the prompt. Partial answers stay out of history. End input to leave, or press Ctrl-C to interrupt. A single question supplied as an argument or through stdin can use all the tokens left after counting the prompt.

Only speech accepts `--voice` and `-o`. Use the default voice or name a built-in one. For a reference recording, use the [speech API](../server/README.md#voice-cloning). BouBou saves `boubou.wav` in the working directory, then `boubou-2.wav` and so on. Supply a new path with `-o`. On Windows, choose a volume that supports private access control lists (ACLs). BouBou never replaces an existing file or plays the audio. With redirected stdout, `-o -` emits the complete WAV alone. Prefer a path if your shell converts binary output to text.

## Run alongside apps

`run` uses its own workers. It needs no Desktop app, listener or API key. An existing service can keep running. Even with shared model files, separate workers need memory. If capacity is unavailable, wait for other work to finish or choose a smaller model. For the local API, use [`boubou serve`](../server/README.md#start-a-local-server).

Prompts, progress and errors go to stderr. Check the exit code before using output. An interrupted or failed answer can leave partial text on stdout.

| Exit | Meaning |
| --- | --- |
| 0 | Success |
| 1 | Runtime or I/O failure, including an incomplete reply |
| 2 | Invalid options, model choice or input |
| 130 | Interrupted |
