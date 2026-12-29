# Send one prompt or recording

Use Node 22.18 or later. No packages are required. Create a record for each model once, then include it with the app.

```sh
boubou pin hf.co/unsloth/Qwen3.5-2B-GGUF -o writer.json
boubou pin hf.co/ggerganov/whisper.cpp/ggml-tiny-q8_0.bin -o stt.json
```

Open Desktop or start [a standalone host](../README.md#start-a-local-server). For a standalone host, copy the records there and run `boubou pull @writer.json` and `boubou pull @stt.json` in the service's cache. The server never downloads models described by a remote client.

```sh
node server/examples/client.mjs http://127.0.0.1:2682 generate writer.json "Explain gravity"
node server/examples/client.mjs http://127.0.0.1:2682 transcribe stt.json sample.wav
```

For a keyed listener, set `BOUBOU_KEY` in the client's environment. Keep it out of URLs and records. Use the trusted HTTPS origin for a remote host. If connecting by IP with BouBou's self-signed certificate, obtain and verify the public `certificate.der` with the operator. Convert it to PEM before starting Node.

```sh
openssl x509 -inform DER -in certificate.der -out boubou.pem
export NODE_EXTRA_CA_CERTS="$PWD/boubou.pem"
```

## Use from an app

```js
import { readFile } from "node:fs/promises";
import { createClient } from "./client.mjs";

const client = createClient("http://127.0.0.1:2682", {
  key: process.env.BOUBOU_KEY,
  onState(state) {
    if (state === "awaiting_approval") console.error("Approve the download in BouBou.");
  },
});
const writer = JSON.parse(await readFile("writer.json", "utf8"));
const reply = await client.generate(writer, "Explain gravity");
console.log(reply.response);
```

- Pass a built-in name or an unchanged `{ id, pin }` record. `transcribe(record, recording)` accepts a Blob or audio bytes. Both methods accept a third argument with `backend` and an abort `signal`. Transcription also accepts `language`. Each call reads its options once and listens to the original signal until the reply ends.
- The client checks the encoded JSON, multipart body and recording against the [request limits](../README.md) before requesting setup or uploading content. It also honors a smaller recording limit advertised by the host. The model’s context limit still applies.
- The [client](client.mjs) requires explicit approval states on Desktop. It checks the advertised operation and prepares or verifies it before sending content. It reuses readiness for that host, operation, ID and backend. Create another client when switching hosts. Each call sends content at most once and follows no redirects.
- A `done_reason` of `length` means the reply reached the context limit. On failure inspect `error.code` and, if available, `error.status`. An incompatible host, missing files or uncertain preparation ends the call before upload. If content delivery fails, a lost response may hide completed work. Let the app decide whether to call again.

Run `node --test server/examples/client.test.mjs` for local protocol tests. See the [HTTP contract](../README.md#readiness-and-trusted-hosts) and [record format](../../runtime/models/README.md).
