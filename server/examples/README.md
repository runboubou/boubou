# Send one prompt or recording

[Start BouBou](../README.md) in the same OS account. Run these commands from the repository root with Node 22.18 or later. No packages are required.

```sh
node server/examples/client.mjs generate qwen3.5:2b "Explain gravity"
node server/examples/client.mjs transcribe whisper sample.wav
```

For downloads, open BouBou first and approve the request when prompted. For a standalone service, [stage the files](../README.md#check-local-files) with `boubou pull qwen3.5:2b` or `boubou pull whisper` in its store.

On hosts advertising `bb1` in `model_pins`, create a [record](../../runtime/models/README.md) once and pass its path after `@`. Keep the quotes for PowerShell. A path without `@` is never opened as a record.

```sh
boubou pin hf.co/unsloth/Qwen3.5-2B-GGUF -o writer.json
node server/examples/client.mjs generate "@writer.json" "Explain gravity"
```

A standalone host needs a copy of the record and `boubou pull "@writer.json"`. It never downloads models described by a remote client.

## Connect to another service

The client reads [local credentials](../README.md#connect-from-the-same-account) automatically.

- **Local.** For a custom store, set `BOUBOU_HOME` to the server’s `--cache-dir`. For a custom port, insert the printed `https://127.0.0.1:PORT/v1` before `generate` or `transcribe`.
- **LAN.** Use the trusted HTTPS address there and supply `BOUBOU_KEY` separately. For an IP address, verify `certificate.der` with the operator, convert it with `openssl x509 -inform DER -in certificate.der -out boubou.pem` and set `NODE_EXTRA_CA_CERTS` to the PEM path before starting Node.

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

- **Connection.** Use `createClient()` locally, `createClient(address)` on another port or `createClient(address, { key })` on a LAN.
- **Inputs.** Both methods accept a built-in name or a parsed `{ id, pin }` record. Pass `backend` and an abort `signal` in the third argument. `transcribe(model, recording)` accepts a Blob or bytes and supports `language`.
- **Readiness.** The client checks size limits and [prepares the selection](../README.md#prepare-models) before upload. It reuses readiness until a call fails, credentials change or the default listener changes. Recreate the client when switching custom hosts.
- **Errors.** Check `error.code` and `error.status` if present. A failed setup prevents upload, but files can disappear after setup. A lost reply may hide completed work. The client sends content at most once per call.

Run `node --test server/examples/client.test.mjs` for local protocol tests. They use `openssl` to generate temporary certificates. See [OpenAPI](../openapi.json) for the HTTP contract.
