# Model records

Use [`boubou pin`](../../cli/README.md#save-an-exact-version) to create a record. Bundle it unchanged with the app. A name from `boubou list` keeps its tested binding for this build. A record freezes an export independently of the built-in list.

## What can run

An installed reader defines the model layout, the code that prepares its inputs and the meaning of its outputs. New weights can use that contract without a catalog entry. The CLI recognizes [specific Hub layouts](pin/hub/export.rs) and checks the actual contents. It cannot import training checkpoints, Python code, adapters, split weights or external ONNX tensors. Evaluate the chosen export on the app's inputs and target device before recommending it.

Pinned workers run on Apple silicon or x86-64 Linux with Landlock ABI 3 or later and seccomp. Linux generation requires a CPU binding. A CUDA binding never silently changes to CPU. Windows and other unqualified hosts retain their built-ins. Use the matching [native workers](../../engines/README.md#build-the-workers).

| Reader and variant | Ordered roles and per-file ceilings in MiB | Contract |
| --- | --- | --- |
| `gguf`, [file dimensions](#gguf-text) | `weights` 65536 | A standalone text decoder with a usable chat template. No function calls. |
| `qwen35`, `0.8b` or `2b` | `weights` 2560 | Single Qwen3.5 text GGUF. Standard `Q4_K_M`, `Q5_K_M` or `Q8_0`. |
| `qwen35`, `4b` or `9b` | `weights` 3400 or 7200 respectively | `Q4_K_M` only. All sizes require matching tensor types and shapes, vocabulary, merges, template, tool syntax and stop tokens. |
| `whisper`, `tiny`, `base` or `large-v3-turbo` | `weights` 80, 150 or 1600 respectively | Multilingual GGML. F16, Q5_0, Q5_1 or Q8_0 with matching filters, tokens and tensors. |
| `tdt`, `int8` | `features` 1, `encoder` 768, `decoder` 32, `vocab` 1 | One folder containing `nemo128.onnx`, `encoder-model.int8.onnx`, `decoder_joint-model.int8.onnx` and `vocab.txt`. The named joint width must equal the ordered vocabulary including a final blank plus five durations. No language hint. |
| `zipformer2`, `int8` | `encoder` 128, `decoder` 4, `joiner` 2, `vocab` 1 | Streaming Zipformer2 with 16 layers, chunk 16, left context 64 or 128 and 500 ordered symbols. No language hint. |
| `silero`, `16k` | `graph` 4 | One 16 kHz stream. Each input combines 64 context samples and a 512-sample window. State has shape [2, 1, 128]. |
| `kokoro`, `en` | `graph` 400, `tokenizer` 1, each `voice` 1 | English ONNX graph in `onnx/`, sibling `tokenizer.json` and `voices/`. English speaker IDs begin with `af_`, `am_`, `bf_` or `bm_`. Each style file has 510 rows of 256 finite float32 values. |
| `phonon`, `31m-en` | `config` 1, `tokenizer` 1, `weights` 110, `index` 1, each `voice` 1,114,120 bytes | Use the exact English base. Source 1 holds `voices.jsonl` and English `voices/*.safetensors` with at most 512 frames of width 512. |

ONNX inputs must accept the reader’s actual shapes. TDT consumes a variable-length waveform and feature sequence, then decodes one step at a time. Kokoro requires a variable number of input tokens. Zipformer2 requires fixed input widths, a 45-frame window and fixed state sizes except for the batch dimension.

For Zipformer2, choose the encoder, for example `encoder-epoch-99-avg-1-chunk-16-left-64.int8.onnx`. The decoder and joiner must share its suffix. Keep all three files and `tokens.txt` in one directory.

Check that the export expects 16 kHz mono samples scaled to `[-1, 1)` and 80 Kaldi log-mel bins from 20 to 7,600 Hz. The reader uses 25 ms frames with 10 ms hops, no dither and no edge snipping. A graph can pass the [tensor checks](../../engines/onnx/inspect.rs) without matching that feature convention or the built-in model's language.

Pinned Kokoro uses two to four CPU threads, even when only one core is available. On x86-64 Linux it uses ONNX Runtime's explicit layout optimization level. Pinned Whisper on Linux caps decoding at four available CPUs.

File ceilings bound inspection. Launch also needs the reader's working memory, context, current capacity and isolation. See [profiles](pin.rs), [format checks](pin/inspect.rs) and [admission](../workers/budget.rs). Verification can succeed before a later load or inference fails. A checksum cannot establish training quality, voice identity, language alignment or the correctness of a tool call.

### GGUF text

Use `boubou run hf.co/owner/repo` to try an export. Use `boubou pin` to share the exact selection. The CLI keeps the `qwen35` binding for exports that meet its stricter contract. Other text models can use `gguf` without a family entry.

- The [reader](../../engines/llama/gguf/decoder.rs) requires GGUF v3, an embedded vocabulary and a default chat template. It checks tensor storage separately from the declared quantization. The selected quantization must match the file's recipe. Individual tensors can use other precisions. Some layout and memory checks need the full file, so a download can finish before the reader rejects it.
- The reader covers causal transformers with a bounded attention cache, including hybrids with verifiable short convolution or state-space layers. It excludes embedding-only, encoder, diffusion and mixture-of-experts models and low-rank K/V attention layouts. The header limit is 16 MiB. The installed llama.cpp must recognize the file, and the [template renderer](../../engines/llama/text.rs) must be able to represent the messages. No remote code runs.
- An isolated worker checks a new model without allocating its weights. It renders and tokenizes a synthetic turn using temporary memory and no app content. BouBou records the reader version separately from the pin. Readiness checks the files and this local reference without starting a worker. After a reader change, prepare the same pin again. BouBou reuses verified weights and keeps the same ID.
- The worker recognizes reasoning controls by the sampled token and the active template. Ordinary tokens spelling the same tags stay visible. If the template starts a known reasoning block without a dedicated closing token, preparation fails. A request that selects such a prefix also fails before generation. Unrepresentable history fails the request.
- Decoding stops at vocabulary end tokens or a repeated single-token assistant header after a complete answer line. Unexpected controls, an unclosed reasoning block or reasoning without a visible answer fail the request, even at the token limit. This reader does not execute tools.
- The default context is the smaller of 8192 tokens and the trained limit. A chat reserves up to half of that context for the answer, capped at 1024 tokens. One-shot prompts can use the remaining context. Runtime charges weights, loading space, working memory and the padded decoder cache at the selected context.

Runtime encodes the variant as `architecture:context:width:layers:heads:kv_heads:key:value:vocab:quant:stage:tied:recurrent`. The numeric fields are unsigned decimal integers. Layers count each pass over repeated blocks. The last four are the GGUF file type, largest tensor size in bytes, reused embedding size in bytes (zero with a separate output matrix) and recurrent state elements per layer. The reader charges both attention and recurrent state, even when layers alternate. Inspection allows up to 256 MiB of recurrent state. The host recomputes these facts from the verified file. Older builds that lack this reader refuse the pin. Existing records keep their IDs.

## Format

A record is a UTF-8 JSON object with two required strings, `id` and `pin`. The file is at most 65,536 bytes including any trailing newline. The pin fits in 65,470 ASCII bytes. Reject unknown or duplicate keys. The encoded manifest has exactly these fields in this order.

| Field | Value |
| --- | --- |
| `reader`, `variant` | Strings from the table above |
| `sources` | Ordered objects with `repo` (public `owner/repo`) and `revision` (40 lowercase hexadecimal digits). One source except for Phonon. |
| `files` | Ordered objects with `role`, `source` (zero-based index), `path` (relative to the repo), `size` (positive byte count) and `sha256` (64 lowercase hexadecimal digits over the raw file). No repeated source and path pair. |
| `voices` | Array of distinct, printable labels, paired in order with the trailing `voice` files. First is the default. Preserve case and spaces. Use `[]` outside synthesis. |

Serialize the manifest as compact UTF-8 JSON in the specified order using decimal unsigned integers and the string escaping of `serde_json::to_vec`. Keep printable Unicode and `/` unescaped. There is no final newline in the manifest. Use unpadded URL-safe Base64 in both steps.

1. `pin = "bb1." + base64url(manifest_bytes)`
2. `id = "bd1." + base64url(SHA256(ascii(pin)))`

The hash includes the prefix. Reordering voices, changing a label or moving to another commit changes the ID. The backend, runtime budget, local paths, credentials and download decisions never enter the pin.

### Test vector

The following single line encodes to a 439-byte pin, including its prefix.

```json
{"reader":"silero","variant":"16k","sources":[{"repo":"strangelab/silero-vad-v6.3-16k-onnx-fp16-storage","revision":"e6f14c1fb51af4e484883ec4d4c08aab876d69a8"}],"files":[{"role":"graph","source":0,"path":"silero_vad.onnx","size":635493,"sha256":"bbf0c02927ad1911d48a6e47743559487a70a156c005ef7c45b83e3621eee1cf"}],"voices":[]}
```

The resulting ID is `bd1.5ANTF3Svap0w_7fe-6B1cv2gSsKkC9aAmT-PZPXok2c`. The [executable vector](pin/tests.rs) includes the exact pin and rejects alternate encodings and mismatched pairs.

## Storage and execution

The host verifies selected bytes by length and SHA-256. Authoring checks all declared speakers. Preparing a model checks the chosen speaker. The host can reuse verified bytes across records in the same cache. Each record needs its own ID mapping, even when the bytes are shared.

The [record store](cache/records.rs) publishes a verified mapping atomically and allows up to 16 MiB of records per cache. At the limit it retains existing entries and allows repairs. [List or forget a record](../../cli/README.md#save-an-exact-version) to make room. Removing a mapping preserves the model files and a running selection. Keep the original record for recovery. An ID is linkable and grants no authority to download or run a model.

An isolated worker verifies the inherited files before native load. Idle reuse requires the same reader, isolation mode, backend, startup settings and ordered file digests and sizes, including a speaker loaded at startup. Jobs still need capacity. The app owns prompts, quality checks, retries and actions.
