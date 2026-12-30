# Send one prompt or recording

[Start BouBou](../README.md) in the same OS account. Run these commands from the repository root with Node 22.18 or later. No packages are required.

```sh
node server/examples/client.mjs generate qwen3.5:2b "Explain gravity"
node server/examples/client.mjs transcribe whisper sample.wav
```

Approve missing files in Desktop when asked. On Linux, open BouBou from Applications before making a request that needs a download. On a standalone host, first run `boubou pull qwen3.5:2b` for generation or `boubou pull whisper` for transcription in the service's cache.

On hosts advertising `bb1` in `model_pins`, create a [record](../../runtime/models/README.md) once and pass its path after `@`. Keep the quotes for PowerShell. A path without `@` is never opened as a record.

```sh
boubou pin hf.co/unsloth/Qwen3.5-2B-GGUF -o writer.json
node server/examples/client.mjs generate "@writer.json" "Explain gravity"
```

A standalone host needs a copy of the record and `boubou pull "@writer.json"`. It never downloads models described by a remote client.

The client reads the local connection record, certificate and key automatically. For a separate `boubou serve --cache-dir PATH`, set `BOUBOU_HOME` to the same path. For a custom port, put the printed `https://127.0.0.1:PORT/v1` before `generate` or `transcribe`.

For a LAN service, put its trusted HTTPS address in that position and supply its key separately through `BOUBOU_KEY`. Keep keys out of URLs and model records. If connecting by IP, obtain and verify the public `certificate.der` with the operator. Convert it with `openssl x509 -inform DER -in certificate.der -out boubou.pem` and set `NODE_EXTRA_CA_CERTS` to the PEM path before starting Node.

## Use from an app

```js
import { createClient } from "./client.mjs";

const client = createClient(undefined, {
  onState(state) {
    if (state === "awaiting_approval") console.error("Approve the download in BouBou.");
  },
});
const reply = await client.generate("qwen3.5:2b", "Explain gravity");
console.log(reply.response);
```

- **Connection.** Use `createClient()` for local discovery, `createClient(address)` for a custom local port or `createClient(address, { key })` for a LAN service.
- **Inputs.** Pass a built-in name or an unchanged, parsed `{ id, pin }` record. `transcribe(record, recording)` accepts a Blob or audio bytes. Both methods accept a third argument with `backend` and an abort `signal`. Transcription also accepts `language`.
- **Before upload.** The client checks request sizes, including a smaller recording limit advertised by the host, then prepares or verifies the model. A failed or incomplete setup stops the upload.
- **Later calls.** The client reuses readiness for the same operation, model and backend until a call fails, local credentials change or another listener takes the default port. If files disappear between calls, the host may receive the content before reporting the failure. For a custom port or LAN address, create another client when switching hosts.
- **Failures.** Inspect `error.code` and, if available, `error.status`. Each call sends content at most once and follows no redirects. A lost response may hide completed work, so let the app decide whether to call again.
- **Length.** A `done_reason` of `length` means the reply reached the context limit.

Run `node --test server/examples/client.test.mjs` for local protocol tests. They use `openssl` to generate temporary certificates. See [OpenAPI](../openapi.json) for the HTTP contract.
