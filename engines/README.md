# Native inference workers

[Runtime](../runtime/lib.rs) runs models in native workers without Python.
[Server](../server/README.md) and [Game Link](../game-link/README.md) both use it.

## Models and backends

| Operation | Model ID | Backend | Executable | Result |
| --- | --- | --- | --- | --- |
| Detection | `earshot:1.2` | `earshot` | Built in | Speech spans from a mono 16 kHz PCM16 WAV |
| Detection | `silero-vad:5` | `onnxruntime` | `boubou-onnx` | Speech spans from the same WAV format |
| Detection | `smart-turn:3.2` | `onnxruntime` | `boubou-onnx` | Turn completion probability from the last eight seconds |
| Transcription | [`zipformer2:en`](https://huggingface.co/csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-26/tree/672fbf1b30579d6585301139bb363f42a0ad4a24) | `onnxruntime` | `boubou-onnx` | English, uppercase without punctuation. Live drafts and a final transcript. No language hint or detection. |
| Transcription | `whisper-tiny`, `whisper-base`, `whisper-large-v3-turbo` | `whisper.cpp` | `boubou-whisper` | Final text with an optional language hint |
| Transcription | `parakeet-tdt-0.6b-v3` | `onnxruntime` | `boubou-onnx` | Final text with automatic language detection |
| Generation | Built-in Qwen3.5 or a [compatible GGUF](../runtime/models/README.md#gguf-text) | `llama.cpp` | `boubou-llama` | Text deltas. Qualified Qwen3.5 bindings also return function calls. |
| Speech | `pocket-tts:english_2026-10` | `xn` | `boubou-pocket` | English speech in the selected voice, default `alba` |
| Speech | `phonon:31m-en` | `xn` | `boubou-pocket` | Incremental English speech, default `Zoey` |
| Speech | `mms-tts:eng` | `onnxruntime` | `boubou-onnx` | English speech, voice `eng` |
| Speech | `supertonic:3` | `onnxruntime` | `boubou-onnx` | Multilingual speech, default `M1` |
| Speech | `kokoro:82m` | `onnxruntime` | `boubou-onnx` | Each voice lists its own languages |
| Speech | `kitten-tts:mini-0.8` and other listed Kitten checkpoints | `onnxruntime` | `boubou-onnx` | English speech |
| Speech | `chattts:en` | `onnxruntime` | `boubou-onnx` | English and Mandarin Chinese, voice `314`. Mixed passages can lose English words. |
| Speech | `qwen3-tts:0.6b-customvoice`, `qwen3-tts:1.7b-customvoice` | `candle` | `boubou-candle` | Incremental speech with a stock voice |
| Speech | `omnivoice:0.6b` | `candle` | `boubou-candle` | Stock voice |
| [Voice cloning](../server/README.md#voice-cloning) | `qwen3-tts:0.6b-base`, `qwen3-tts:1.7b-base`, `voxcpm2:2b`, `omnivoice:clone` | `candle` | `boubou-candle` | Speech from a recording and its transcript |

## Build the workers

Use current stable Rust for production (minimum 1.91), CMake, Clang and the
platform C++ build tools. Build the CLI with the workers you need and keep
the binaries together.

```sh
cargo build --locked --release --bin boubou --bin boubou-whisper \
  --bin boubou-llama --bin boubou-pocket --bin boubou-onnx --bin boubou-candle
target/release/boubou serve --headless
```

- **macOS.** Use Apple silicon, macOS 15 or later and the Xcode Command Line Tools.
  Check the minimum Rust version with
  `RUSTFLAGS="-C target-feature=-fp16" cargo +1.91 check --locked --workspace --all-targets --all-features`.
- **Linux.** On Ubuntu, the ONNX worker needs `pkg-config` and `libssl-dev`.
  For NVIDIA generation, use CUDA 13 and a compatible driver. Build the host and
  worker together with both features. Cargo's `--all-features` enables the host
  probe alone. Speech and recognition stay on CPU.

  ```sh
  cargo build --locked --release -p boubou -p boubou-llama \
    --features boubou-runtime/cuda,llama-cpp-2/cuda
  ```

### Windows

Build from the repository root on x64 Windows with MSVC 14.44 (v143) in Visual
Studio 2022 or 2026, LLVM, CMake, Ninja, Rust and Python 3.11 or later. Python
runs the build checks. The installed programs use the Rust executables and their verified DLLs.

```powershell
. ./.github/scripts/windows_toolchain.ps1
python -B desktop/packaging/windows/runtime.py build workers --release --cuda
python -B desktop/packaging/windows/runtime.py receipt workers/tree --unsigned --cuda
$env:BOUBOU_WINDOWS_WORKERS_SHA256 = (Get-FileHash workers/tree/BUILD.json).Hash.ToLowerInvariant()
cargo build --locked --release --target x86_64-pc-windows-msvc --bin boubou --features boubou-runtime/cuda
Copy-Item target/x86_64-pc-windows-msvc/release/boubou.exe workers/tree/
./workers/tree/boubou.exe list
```

Use a new output directory. The CUDA build needs CMake 3.25 or later. It temporarily extracts
pinned NVIDIA CUDA 12.8.1 components and ccache under `target`. Repeat builds reuse matching CUDA
objects there. It does not change the system toolkit or install a driver. For CPU, omit both
`--cuda` flags and the Cargo feature. Keep the host and workers from the same build together.
Run `./workers/tree/boubou.exe pull <model>` for [each requested model](../server/README.md#prepare-models) before using `serve`.

## External models

Before reading a pinned file, [the worker](worker.rs) checks inherited handles and applies [process isolation](isolate.rs). The [macOS](isolate/macos.rs) and [Linux](isolate/linux.rs) policies restrict file access, network use and child processes. [Runtime](../runtime/workers/launch.rs) selects the worker, verifies its build and manages its lifetime. See [reader and device requirements](../runtime/models/README.md#what-can-run).

## Add a model

Start with [a Hub trial](../cli/README.md#try-a-hugging-face-model). A compatible export or speaker needs no catalog change. Use the [reader contracts](../runtime/models/README.md) to distinguish an unrecognized filename, a different model layout and an unsupported device. A new decoder, frontend or execution path needs its own implementation and comparison with native inference.

For a curated default or a new reader, follow these steps. Name model-specific files after the model, shared implementations after the architecture, and helpers after what they do.

1. **Declare a built-in binding.** Add a tested default in hardware preference order under [recognition](../runtime/models/catalog/recognition.rs),
   [detection](../runtime/models/catalog/detection.rs), [generation](../runtime/models/catalog/generation.rs),
   [preset voices](../runtime/models/catalog/voices.rs) or [reference speech](../runtime/models/catalog/speech.rs). Pin each file
   to an immutable revision, size and SHA-256. Files can come from different revisions. Snapshots in one cache reuse a file with the same size and digest.
2. **Verify and load.** [Preparation](../runtime/models/cache/mod.rs) verifies the assets and opens read-only descriptors.
   For a new worker family, define its executable and readiness message in [launch](../runtime/workers/launch.rs).
   [Workers](worker.rs) check the bytes they consume. Keep format checks with [Whisper](whisper/recognition.rs),
   [Parakeet](onnx/parakeet.rs), [GGUF](llama/gguf.rs) or [Pocket](pocket/main.rs). A new tokenizer, decoder or voice format needs a matching implementation.
3. **Exercise the public path.** Test discovery, missing or corrupt files, incompatible exports, a clean download and offline inference.
   Compare standalone and session selections. Add fixtures beside the [asset checks](../runtime/models/catalog/tests/mod.rs).

## Verify

- Check pinned worker isolation outside an existing sandbox. Use an Apple silicon Mac or an x86-64 Linux host with Landlock ABI 3 and seccomp. [Worker isolation](../.github/workflows/worker-isolation.yml) checks PR changes on fresh hosts. [Native CLI acceptance](../.github/workflows/native-cli.yml) repeats it when building candidates. The shared worker test uses the Whisper binary without any model files.

  ```sh
  bash .github/scripts/check_worker_isolation.sh
  ```

- `python3 -B tests/smoke/smoke.py target/release/boubou` checks authentication, discovery, reference validation, Realtime selection and Earshot offline. Only the test client uses Python. The service starts with an empty `PATH` and a disposable cache.
- [The file API check](../tests/smoke/smoke_speech_transcription_api.py) runs Pocket and Whisper together. It verifies backends, downloads, offline restart, streamed audio and transcription. Supply a private, empty cache and a synthetic recording of “Hello. Dinner is ready.”

  ```sh
  python3 -B tests/smoke/smoke_speech_transcription_api.py --boubou "$PWD/target/release/boubou" \
    --cache /absolute/path/to/cache --wav /absolute/path/to/words.wav
  ```

- The [Windows speech check](../.github/workflows/windows-native-speech.yml) runs Pocket, Whisper and Parakeet inference after a merge. Measure GPU and microphone behavior separately on the target hardware.
