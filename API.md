# Local API

## Choose a model per request

On Apple Silicon, start the desktop app. With the Mac or x86-64 Linux CLI, run `boubou serve` without a profile. Both use `http://127.0.0.1:2682/v1` by default. A native loopback client may omit the key unless the service requires it. Browsers and voice registration always need the service key. See [connection rules](#choosing-a-connection).

`GET /v1/capabilities` returns `selection: "request"`. `GET /v1/models` lists supported IDs, each with its `capabilities`. `installed` and `loaded` are maps keyed by operation. The first checks file presence and sizes. Loading verifies the files. A Realtime entry includes its `components` and `realtime_voices`, default first. Discovery runs no model. First use prepares the selected files. Use `--offline` with previously prepared files.

| Request | Input | Result |
| --- | --- | --- |
| `POST /v1/audio/speech` | JSON with `model`, `input` and optional `voice` and `response_format` | WAV or PCM audio |
| `POST /v1/audio/transcriptions` | Multipart `file` and `model` in either order | Transcript |
| `POST /v1/audio/detections` | Multipart `file` and `model=earshot:1.2`. Send up to 600 seconds of mono PCM16 WAV at 16 kHz. | `segments` with `start_ms` and `end_ms` |
| `GET /v1/audio/voices?model=…` | A public model ID | Built-in voices |
| `GET /v1/realtime?model=…` | WebSocket upgrade with a Realtime model ID | One conversation |

```sh
api=http://127.0.0.1:2682/v1
curl -fsS "$api/audio/speech" -H 'Content-Type: application/json' \
  -d '{"model":"pocket-tts:english_2026-10","input":"Hello there.","voice":"alba"}' -o hello.wav
# Use parakeet-tdt-0.6b-v3 on Linux.
curl -fsS "$api/audio/transcriptions" -F file=@hello.wav -F model=whisper-large-v3-turbo
```

For Realtime, you can also supply `tts`, `stt` and `llm` as query parameters. The combination must identify one supported entry. The handshake returns its ID in `Boubou-Model`. The session keeps this model. Send [voice and tool settings](#realtime-voice) in `session.update`.

Unknown or ambiguous models return `400 unsupported_model`. A busy worker returns `409 busy`. Insufficient memory returns `503 insufficient_capacity`. A failed start returns `503 runner_unavailable`. Independent workers can run together. Idle workers are eligible for reuse for five minutes and can be evicted earlier for capacity. Avoid automatic retries of interrupted audio requests.

### Windows

Open BouBou or run `boubou serve`. The first to start owns `http://127.0.0.1:2682/v1`. Send the key from `%LOCALAPPDATA%\BouBou\api-key` as a Bearer token on every request. The service runs offline. Check `/models` for installed components. A missing model returns `503 runner_unavailable`.

```powershell
$headers = @{ Authorization = "Bearer " + (Get-Content "$env:LOCALAPPDATA\BouBou\api-key" -Raw).Trim() }
Invoke-RestMethod http://127.0.0.1:2682/v1/models -Headers $headers
```

Use `pocket-tts:english_2026-10` for speech, `parakeet-tdt-0.6b-v3` for transcription and `earshot:1.2` for detection. Detection needs no installed runner. Public Realtime and private voice registration remain unavailable on Windows.

A build with a pinned release uses the desktop installation. For an unpacked runner, pass `--runner <directory> --index <file> --index-sha256 <trusted-digest>` together. The fixed-profile `--apis` command keeps its own address, key and queue.

### Register and withdraw a private voice

On Apple Silicon, send a multipart `POST /v1/audio/voices` with `Authorization: Bearer <service-key>`. Include a 3 to 30 second WAV `file`, up to 500 characters of reference `text`, a `language` code, `model=qwen3-tts:0.6b-base` and `consent=true` to confirm permission. The response contains `id`, `model` and a one-time display of `voice_key`. Keep both keys private.

Use the returned `model` and `voice` set to the returned ID for speech. Send both the service key and `Boubou-Voice-Key: <voice_key>` for speech and for `DELETE /v1/audio/voices/{id}`. Revocation cuts off output and removes the reference files. The service keeps temporary files under the current OS user and removes them on normal shutdown. A crash can leave temporary files behind. Private voices never appear in discovery and their workers stop after each request.

## Serve a fixed profile

The remaining examples and [OpenAPI description](docs/openapi.json) describe `boubou serve <profile>` and its selected APIs. They use the fixed alias `boubou`.

Use the printed API URL as the base for the paths below. It already ends in `/v1`. Send the key once, preferably in `Authorization: Bearer <key>`. For browser WebSockets, use the [Realtime offers below](#browser-realtime). [realtime-examples.json](docs/realtime-examples.json) shows the messages of short Realtime conversations, from setup to refused settings.

| Method | Path | Purpose |
|---|---|---|
| GET | `/capabilities` | Identify the running profile, its operations and limits, and check capacity |
| GET | `/models` or `/audio/voices` | List models or voices |
| POST | `/audio/speech` or `/audio/transcriptions` | Read text or transcribe a recording |
| GET with a WebSocket upgrade | `/realtime` | Start a conversation |

## Discover before recording

Before asking for microphone access or sending personal content, request `GET /capabilities` with the [same credentials as `/models`](#choosing-a-connection). For a native client on the same computer, using the default port without `--require-key`, try `curl -fsS http://127.0.0.1:2682/v1/capabilities`.

The read runs no inference and reserves no slot. It returns `model: "boubou"`, the current speech components and the operations available to this client. For example, an idle `boubou serve kokoro:82m` on Linux returns something like

```json
{
  "object": "boubou.capabilities", "api_version": 1,
  "profile": "modular", "profile_id": "kokoro:82m", "model": "boubou", "state": "idle",
  "components": {"stt": "parakeet-tdt-0.6b-v3", "llm": "Qwen3.5-4B-Q4_K_M", "tts": "kokoro:82m"},
  "speech": {
    "ready": true, "formats": ["wav", "pcm"], "sample_rate_hz": 24000,
    "stream": true, "strict_voice": true, "voice_selection": false,
    "default_voice": "default", "max_input_chars": 4096, "max_body_bytes": 65536
  },
  "transcription": {
    "ready": true, "input_formats": ["wav", "flac", "ogg", "mp3"],
    "formats": ["json", "text", "verbose_json"], "stream": false, "language_hint": false,
    "max_file_bytes": 26214400, "max_body_bytes": 27262976, "max_seconds": 600
  },
  "realtime": {
    "ready": true, "sample_rate_hz": 24000, "default_sample_rate_hz": 16000,
    "tools": true, "decision_model": false,
    "turn_detection": ["server_vad", "manual"], "max_turn_seconds": 60, "min_input_ms": 32,
    "item_retrieve": false, "item_truncate": true, "max_message_bytes": 65536
  },
  "queue": {"max_waiters": 8, "max_wait_seconds": 30}
}
```

The `max_` fields in `speech`, `transcription` and `realtime` are the limits this server enforces: Unicode code points of speech `input`, bytes of request body, bytes of the transcription file, seconds of its decoded audio, seconds of audio in [a turn that the app ends](#requesting-a-reply-to-committed-speech) and bytes of one incoming Realtime event. Boubou counts a Realtime event across its frames, Base64 audio included, and does not negotiate WebSocket compression. A larger event closes the session with code 1009 before the voice runner has all of it, so split audio into several `input_audio_buffer.append` events. `queue` gives how many audio POSTs can wait behind an active audio POST, and for how many seconds. `state` is `busy` while a Realtime visit, a phone call or an audio POST holds the voice runner, and until the runner confirms that it has finished that work. During a visit or call, an audio POST gets `409 busy` instead of waiting. A private voice hides speech and Realtime. A custom pipeline reports `custom` instead of publishing local settings. For a built-in voice, check `realtime.tools` and `realtime.decision_model` independently. Treat missing flags as unsupported. A true flag permits negotiation and does not enable the option.

Refresh on connection, configuration changes or a capability error. Stop on an unknown API version. Only a readable `404` response to `GET /capabilities` from an older server allows a compatibility check with `GET /models` using the same credentials. If the browser reports a network error or blocks the preflight, stop.

For that fallback, independently verify that you trust the local installation and that `/models` lists `boubou`. Use only buffered WAV speech with the default voice listed first by `/audio/voices`. Stop if you need an exact voice. Never fall back after denial, infer support from a version string or probe with personal content.

### Strict and generated clients

Read each operation by itself. The components only name the loaded models.

| In the response | Meaning |
|---|---|
| An operation is `null` | This server does not offer it to this client. |
| An operation has `ready: false` | It is offered, but the gateway has lost the voice runner. `state` is `unavailable`. Boubou is starting a new runner, so check again after a moment. With `--apis speech` or `--apis speech,transcription`, `boubou serve` ends instead. If it stays `unavailable`, ask the owner to restart `boubou serve`. |
| `state` is `busy` | A Realtime visit, a phone call or an audio POST holds the voice runner, and `state` does not say which. The operations stay `ready: true`. An audio POST [waits for its turn](#audio-posts) behind another audio POST, but gets `409 busy` during a visit or call. It can stay `busy` for a moment after that work ends, until the runner confirms that it has finished. An audio POST waits for that, and a new Realtime connection waits up to 2 seconds if no audio POST is in line. Otherwise, a new Realtime connection gets `409 busy`. If the runner does not confirm within about 10 seconds, Boubou [replaces it](docs/service.md#if-the-voice-runner-exits-or-gets-stuck), and POSTs still waiting get `503 runner_unavailable`. With `--apis speech` or `--apis speech,transcription` it is not replaced and stays `busy` until it finishes. |
| A component is `null` | That model is not loaded. With `--apis speech,transcription`, both operations work while `llm` is `null`. With an `--apis` list that has `realtime`, all three are loaded even if `speech` or `transcription` is `null`. |

```python
def check(capabilities, operation):
    if capabilities["object"] != "boubou.capabilities" or capabilities["api_version"] != 1:
        raise ValueError("Not a Boubou API that this client knows")
    offer = capabilities.get(operation)
    if offer is None:
        return "not offered"
    if offer.get("ready") is not True:
        return "not ready"
    return "busy" if capabilities["state"] == "busy" else "ready"
```

While `api_version` is `1`, new fields and new `state` values can appear, and a component can become `null`. Ignore fields you do not know, go by `ready` for a `state` you do not know, and accept `null` for every component and operation. Removing a field or changing what it means needs a new `api_version`. [openapi.json](docs/openapi.json) describes exactly one build and rejects fields it does not list, so regenerate a strict client from the file of the build you support.

If you generated a client from a development build before `state: "unavailable"` and `null` components were added, regenerate it. The old description allowed only `idle` and `busy`, `ready: true` and a string for every component. The seven examples under `GET /capabilities` in [openapi.json](docs/openapi.json) cover these cases, and the tests compare them with what the server sends.

## Voice access

With a built-in default, `GET /audio/voices` lists the available speakers, default first. For `POST /audio/speech`, set `voice` to a listed `id` string. Only ASCII letter case can differ. This also works when the list has one entry. Adding, renaming or replacing a local recording leaves the list and the reading unchanged.

The last speaker option for the active synthesizer sets the default. For example, `--voice Kiki --kitten_voice Luna` on KittenTTS 0.8 lists only `luna`. Replacing the synthesizer or its model exposes only `default`, which keeps the configured voice. A reference recording or a private voice stays [restricted](#private-voices).

By default, a missing, blank or unlisted ID uses the first voice for the entire reading. Set the JSON boolean `strict_voice` to `true` to reject these requests before synthesis with `400 voice_not_found` and `error.param` set to `voice`. A private name behaves exactly like an unknown one. Send `voice` and `strict_voice` at most once each.

Every successful reading returns the canonical ID in `Boubou-Voice`, including streamed WAV and PCM. Check the header before playback. Older servers can ignore `strict_voice`, so use this example only with a server known to support it. A [discovery fallback](#discover-before-recording) alone cannot establish that.

With the OpenAI Python client on the same computer, using the default port without `--require-key`, request a WAV in the first listed voice and keep the result in memory.

```python
from openai import OpenAI

with OpenAI(base_url="http://127.0.0.1:2682/v1", api_key="unused", max_retries=0) as api:
    listing = api.get("/audio/voices", cast_to=dict[str, object])
    voice = listing["voices"][0]["id"]
    reply = api.audio.speech.with_raw_response.create(
        model="boubou", input="The next stop is Park Street.", voice=voice,
        response_format="wav", extra_body={"strict_voice": True},
    )
    if reply.headers.get("Boubou-Voice") != voice:
        raise RuntimeError("The server did not confirm the requested voice.")
    wav = reply.content
```

### Private voices

If the owner starts `serve` with a cloned voice or supplies a reference recording to the speech pipeline, `/audio/voices`, `/audio/speech` and the `/realtime` handshake return `403 voice_access_denied` after transport and credential checks. The phone page connects through `/v1/realtime`, so it is refused too. An API key or a robot approval alone never gives access to a cloned voice. Only the owner can [share one](#share-a-local-voice). `GET /models` and `POST /audio/transcriptions` remain available with their usual access checks.

For apps and phones, remove any reference recording options and restart `serve` with a built-in voice or omit `--voice`.

#### Share a local voice

On a Mac with Apple silicon, the owner can let apps with the key read text aloud in one cloned voice:

```sh
boubou serve qwen3-tts:0.6b-customvoice --share-voice NAME
```

Use the clone's lowercase name and any `qwen3-tts` model. The first start with a voice can download the weights that read it. The default voice stays a built-in one. Sharing needs a terminal, so it does not work with `--headless`. It cannot be combined with pipeline options, and `--apis` must include `speech`. A voice that OmniVoice reads needs its terms accepted first.

- Requests with the key find one more entry at the end of `GET /audio/voices`: a random ID such as `shared-7f3a91c2`, the name `Shared voice` and the voice's language. The ID changes at every start, so do not save it. The list never shows the voice's own name.
- Anyone with the key can have the voice read any text with `POST /audio/speech`, until the owner withdraws it or `boubou serve` stops. Realtime, the phone page and other requests cannot use it.
- Without the key, also for local apps and approved robots, the ID behaves exactly like an unknown one.
- The recording, its words and its name stay on the Mac. During a reading, the voice runner keeps a copy that only the owner's account can open. It deletes this copy afterwards. If the runner crashes, Boubou deletes the copy. Only if Boubou itself is killed or the Mac loses power during a reading can the copy stay in the temporary folder.
- To withdraw the voice, press W in the terminal, also during a phone call. The ID leaves the voice list at once. Waiting and new requests for it get `409 voice_unavailable`, with or without `strict_voice`. A reading whose audio has begun is cut off: the connection closes before the last chunk or the announced length. No other voice continues it. Audio already sent cannot be recalled.
- The terminal then says whether the voice runner has cleared the recording. If the runner does not confirm it, Boubou replaces the runner. Requests fail with `503 runner_unavailable` until the new one is ready.
- If either file of the voice changes, Boubou notices within about a second, says so in the terminal and withdraws the voice in the same way. A change of its permissions or Finder tags counts too. Boubou does the same if the voice runner refuses the voice, for example because the disk is full.
- A withdrawn voice stays withdrawn. To share it again, restart `boubou serve`.

#### Inspect a local voice

Run `boubou voices --inspect NAME` with the clone's lowercase name. Use `--voices-dir PATH` to check a different folder. Inspection works offline without loading a model, accepting terms, moving files or repairing the library. It grants no access. Exporting a voice includes its recording and reference words.

Add `--json` for one object with `language` (code), `reader` (Qwen3-TTS, VoxCPM2 or OmniVoice), `terms` (the OmniVoice notice or `null`), `entry_id`, `revision`, `grants_access` and `export_includes`. Keep both identifiers local. Neither is an API voice ID or a credential.

Compare both identifiers to check a selection. Editing only the words or language keeps the local ID of the named recording. The revision covers the audio, exact reference words, language and reader. Copying an entry or replacing either file changes the revision, even with identical contents.

Always inspect and choose again after a restore. The command keeps no history. Restoring the original files with all their attributes intact can reproduce an earlier result.

Keep one lowercase pair, such as `sample.wav` and `sample.json`. Resolve conflicting filenames such as `sample.WAV` first. Both must be regular files without links, up to 64 MiB each. Use a WAV lasting 3 to 30 seconds. Boubou checks the recording against a saved checksum when present. It cannot verify what was said. If the folder setting or either file is invalid or changing, the command exits nonzero and explains the problem on stderr. Wait for sync to finish or specify the folder explicitly.

## Choosing a connection

Connect only to the address printed by `boubou serve`. The modular voice runner uses a separate loopback port and a fresh credential on each launch. Boubou supplies it after admitting the request. The [packaged Linux language model](engines/README.md#x86-64-linux-with-an-nvidia-gpu) uses a private Unix socket per launch and exposes no TCP port. The public API key and robot approvals work only at the gateway.

On a shared computer or behind a proxy, check that `boubou serve --help` lists `--require-key`. Run `boubou serve kokoro:82m --local --require-key`. Put BouBou options before any pipeline overrides such as `--tts`.

With `--require-key`, every API client needs the printed key, including local apps and previously approved robots. Boubou skips approval prompts and keeps saved approvals for future runs. Browser preflights and the phone page keep their usual rules; the phone page connects through `/v1/realtime` with the key.

- **On this computer**, use HTTP or WS on loopback. With the default port, the API base is `http://127.0.0.1:2682/v1` and the Realtime endpoint is `ws://127.0.0.1:2682/v1/realtime`. For [OpenAI Node 7.74.0](https://github.com/runboubou/boubou/issues/170), set the local Realtime base explicitly to `ws://127.0.0.1:2682/v1`. An HTTP base makes this client try WSS.
- **On the LAN**, omit `--local`. Use the printed HTTPS base or WSS endpoint. The only plaintext exception is an approved address-only robot under the default rules below. A proxy connecting to Boubou over the LAN also needs TLS, even if it sends `X-Forwarded-Proto: https`.
- **For LAN access with `--self-signed` or `--offline`**, use the printed LAN IP. Both options work with `--require-key`. For HTTPS or WSS by IP, copy `serve/<LAN IP>/certificate.der` from Boubou's cache over a trusted channel. Configure your client to trust that self-signed certificate for this IP. Keep `key.der` private.

### Running as a service

On Apple Silicon and x86-64 Linux, [`--apis speech`](docs/service/speech.md) serves the locked Pocket English/Alba voice without loading STT or an LLM; [`--apis transcription`](docs/service/transcription.md) serves the locked recognizer, Whisper on a Mac and Parakeet on Linux, without TTS or an LLM. On Linux, neither needs an NVIDIA card. Omitting `--apis` keeps the full service.

On macOS and Linux, add `realtime` to the list for an app that needs live conversation, with any preset that has a voice API and any built-in voice. For example, `boubou serve kokoro:82m --apis realtime` offers Realtime without the audio POSTs and the voice list. Add `speech` for `POST /audio/speech` and `GET /audio/voices`, and `transcription` for `POST /audio/transcriptions`, as in `--apis realtime,speech`. The order does not matter. These lists load the same models as the full service, because Realtime needs all of them, and take the same options. Discovery, robot approvals, the phone page and `--headless` also work the same. An operation left out is `null` in `GET /capabilities`, and its routes answer `400 unsupported_profile`.

To keep Boubou running for apps on this computer without a terminal, for example under launchd or systemd, run `boubou serve kokoro:82m --headless`. Add `--offline` once the model is downloaded. A service listens on loopback only unless you add `--lan`, and offers no phone page. It prints no key, QR code or key-bearing link. When it is ready it prints the API base and the path of the key file, `serve/key` in Boubou's cache. Apps read the key from that file, which must be readable only by its owner. Boubou refuses to start if other users can read it. A service keeps running with stdin closed. When its service manager stops it with SIGTERM, Boubou stops accepting connections and releases the port at once. Requests it had already received but not yet passed to the voice runner get `503 shutting_down`. A connection still sending its request may simply be closed. An audio POST already at the runner gets up to 5 seconds to finish. After that, its program gets `503 shutting_down`, or, if the reply had started, a reply cut short. If Boubou is stuck writing to a program or runner that stopped reading, the connection may instead close without a status. A Realtime session [ends with close code 1001](#when-boubou-stops). Within about a second more, Boubou stops the runner, which has 10 seconds to exit, and Boubou exits with status 0. Allow at least 20 seconds for the stop, which is launchd's default. [Running Boubou as a service](docs/service.md) has example systemd and launchd files and a checklist for them.

A service never asks a question at startup. If it cannot start, it exits with status 1 before it listens, and its error begins with what to do. It checks the network address, the port and an existing key file before it downloads or loads any model. With `--offline`, a missing or damaged download of a model, voice or the runner fails with `Cannot prepare <name> offline. Run it once without --offline`. A service started with `--decision-model` does not start without the action decision package, while interactive `serve` warns and continues without it. If the voice engine stops before it is ready, the error says so first and then shows the engine's last output. If another Boubou using the same cache keeps one of its `serve` folders locked for 10 seconds, the error begins with `Stop the other Boubou that uses <folder>, then retry`.

Add `--lan` to also serve apps on the local network, for example `boubou serve kokoro:82m --headless --lan`. It needs `--headless` and cannot be combined with `--local`. Like interactive `serve`, it then listens on every IPv4 interface, so every peer with a private address can reach it, not only those on the reported network. If no Wi-Fi or Ethernet interface has a private IPv4 address, Boubou exits with an error. Every request from another computer needs HTTPS or WSS: plaintext requests get `403 tls_required`, even with the key, and HTTPS requests without the key get `401 invalid_api_key`. Nobody is at a terminal to approve a robot, so the address-only robot exception and remembered approvals are off. Apps on this computer keep their loopback access. The ready line also gives the network API base and the path of Boubou's own certificate for this computer's address, `serve/<address>/certificate.der` in Boubou's cache. When the names service certified a name, the line gives the named base first, then the address for networks whose router does not let the name reach a local address. Apps that use the address must trust that certificate.

### Migrating saved URLs

Remove `?key=` from HTTP and WS URLs, even on loopback. For REST, use a Bearer header. HTTPS REST accepts query keys for one transition release.

For keyed Realtime on loopback, use a Bearer header or the browser offers. With `--local --require-key`, a client that accepts only a URL cannot connect. The printed WSS link with `?key=` is available only when Boubou listens on the LAN with TLS. Use that link without a key header and keep it private because URLs can appear in logs.

### Default access without `--require-key`

- **Local native app.** Connect directly to the printed loopback address. Both ends of the connection must be on loopback, with one `Host` naming a loopback IP or `localhost` and the printed port. Omit the key or set the SDK API key to `unused` for `Authorization: Bearer unused`.
- **Browser or proxy.** Use the real key even on this computer. Any `Origin` (including `null`), `Sec-Fetch-*` or forwarding header requires it. This includes SDK calls that use Node 24's built-in `fetch`, which sends `Sec-Fetch-Mode`.
- **Realtime robot.** A device connecting directly over a private IPv4 LAN can omit the key or send `Authorization: Bearer DUMMY`. [Approve the connection in the terminal](#approving-a-robot). All API reads and both audio POSTs require HTTPS and the real key.

### Approving a robot

Prefer WSS. With plaintext WS, others on the network may hear the conversation. Check the robot's IPv4 address and transport in the `serve` terminal before answering. Another device can use the approval if it gets that address.

| Key | Decision for this address and transport |
|---|---|
| Enter | Deny until this process exits |
| Y | Allow until this process exits |
| R | Remember until revoked, including across restarts |

Each decision covers only Realtime. WS and WSS need separate approval. Overlapping retries share the question, but each request has its own 60-second deadline. If everyone leaves or times out, Boubou discards the question. At most 4 connections from one address, over WS and WSS together, and 16 in all wait for an answer. A further connection gets `403 device_denied` at once, without a question. Retry after a waiting connection is answered or leaves.

Boubou ignores old `serve/allowed` entries because they recorded only an address. Approve the robot again. At startup Boubou shows remembered approvals and marks them inactive when they cannot be used, including with `--require-key`.

Only R saves an approval to the versioned, owner-only `serve/grants.json` in Boubou's cache. Boubou ignores an invalid, unsupported or exposed file and leaves it untouched. If saving fails, the request is denied.

### Listing and revoking robot approvals

Press **L** in the terminal running `serve`, even during a conversation or an approval question. Check the IPv4 address, WS or WSS, Realtime scope and lifetime. Type the number beside one approval and press **Enter** to revoke it. Press **Enter** alone to cancel. If a phone call starts or ends before you confirm, press **L** to select again.

A waiting robot keeps its original 60-second deadline. Answer when the question appears again.

Revoking an approval ends the conversation using it, even when idle. A new keyless connection needs fresh consent. Other addresses, the other transport, phone calls and clients using the key keep their access.

Temporary approvals apply to this process only. Revoking a remembered approval also removes its entry from `serve/grants.json`. If both lifetimes appear for the same address and transport, revoke each one you want to withdraw.

If several servers share a cache, revoke in the terminal hosting the conversation for an immediate disconnect. Other servers check for removals on admission and periodically during remembered sessions. Approving the same address again does not restore an old session. If the approval changed while the list was open, press **L** to review the new entry. Approvals added elsewhere stay inactive here until restart or fresh local approval.

Boubou reads version 1 approvals and writes version 2 on the next change. Older servers cannot read version 2. Update all instances sharing the cache before making changes.

If removal fails, the remembered approval is inactive here but may still work in another process or after restart. If the cache is busy, press **L** and retry. For a file error, check the file and its owner-only permissions first. To clear all saved approvals, stop all instances of `serve`, move the file out of the cache and restart.

### Rotating the shared key

Stop every `serve` process sharing the cache, remove only `serve/key` from that cache and restart. Give the new key and updated links to trusted clients. Saved robot approvals remain in place.

Use the cache selected by `--cache-dir` or `BOUBOU_HOME`. The usual location is `~/Library/Caches/boubou` on macOS or `~/.cache/boubou` on Linux (`$XDG_CACHE_HOME/boubou` if set).

## Audio POSTs

Send a JSON object with `Content-Type: application/json` to `/audio/speech` and `multipart/form-data` with a `file` part to `/audio/transcriptions`. Let your HTTP client set a single `Content-Length` or use HTTP/1.1 chunked transfer. A speech body can be up to 64 KiB and a transcription body up to 26 MiB, including multipart framing. A larger `Content-Length` gets `413 body_too_large` before the request waits or reaches the voice runner. A chunked upload gets the same error once its data passes the limit.

For speech, encode the JSON as UTF-8, use only finite numbers and send each field at most once. Put up to 4,096 Unicode code points of nonblank text in `input`, counting surrounding spaces. The voice reads it as plain text, so brackets such as `[/red]` are not formatting. Every Kokoro voice reads Latin letters, and only a Chinese, Japanese or Hindi voice also reads the writing of its language. Other letters, such as Korean or Cyrillic ones, come out as noise or as a phrase like "Chinese letter" for each one, and a text with nothing else to read gets `400 invalid_input`. A Greek letter on its own, such as π, is read by its name. In English speech, Kokoro, Pocket TTS, Qwen3-TTS and ChatTTS read phone numbers such as `555-0142`, and other numbers with a leading zero or at least five digits, one digit at a time. A year, a price, a round number such as `12500` or a plain `4817` is read as a number, so write `four eight one seven` or `4 8 1 7` to hear each digit. Write a large quantity with separators, such as `384,401`, to hear it as a number. Qwen3-TTS does not always know that a text is English, so spell every number for it over HTTP with a `-whisper` entry, or on a Mac if the request names a `voice`. In a conversation, a `-whisper` entry knows it only when it directly answers speech recognized as English, not in a reply to a typed message or one started with `response.create`. Set `response_format` to `wav` (default) or `pcm`, and `stream` to a boolean. Boubou refuses reading controls it cannot apply with `400 unsupported_parameter`. Only `speed: 1`, blank `instructions` and `stream_format: "audio"` are accepted, and these keep a buffered reading unless `stream` is `true`. These fields, which some other speech services take, accept only `null` or the value that changes nothing: blank or `"auto"` for `language` and `lang_code`, blank for `emotion` and `style`, 24000 for `sample_rate`, 1 for `volume` and 0 for `pitch`. `temperature`, `top_p` and `seed` accept only `null`. Boubou ignores any other field, such as `metadata`. A string `model` selects nothing.

For transcription, send one `file` part and each setting at most once. Boubou ignores other text fields of up to 1 MiB each. The file can be up to 25 MiB and 600 seconds of decoded audio, sampled at up to 192 kHz with up to 8 channels. Boubou counts frames as it decodes them and stops decoding at the limit. Set `response_format` to `json` (default), `text` or `verbose_json`. Boubou refuses settings it cannot apply with `400 unsupported_parameter`: a prompt, a temperature other than 0, `stream=true`, timestamp granularities, `include`, chunking, speaker references, and `languages` or `languages[]`. Blank `language`, `languages` and `prompt`, `temperature=0` and `stream=false` are accepted. A string `model` selects nothing. In `verbose_json`, `language` is empty when Boubou has no fresh, unambiguous detection, and whenever you sent a [language hint](#language-hint). If recognition fails, Boubou returns `500 inference_failed`, never empty text. This includes a recognizer that logs an error and returns no text. Digital silence has no words: if a recording, mixed to one channel at 16 kHz, never reaches the smallest step of 16-bit audio (1/32768 of full scale), Boubou returns `200` with empty text without running the recognizer.

With `Expect: 100-continue`, Boubou sends `100 Continue` when the upload gets its turn. If you receive a [final error](#request-errors) first, skip the body. If the upload has started, stop sending when you receive the error.

Audio POSTs take turns in arrival order. Up to eight can wait behind the active one. A ninth gets `429 queue_full` with `Retry-After: 1`, and a POST still waiting after 30 seconds gets `503 queue_timeout`. Neither reaches the voice runner, so you can send the request again. While a Realtime visit or phone call is live, an audio POST gets `409 busy` instead of waiting.

Boubou answers up to 32 connections at once, including requests waiting their turn, uploads, Realtime sessions, a phone call and up to 16 robots waiting for approval. It closes a further connection without reading it or answering, so open fewer connections and retry after one ends. Each request head must arrive within 5 seconds, without a pause of 2 seconds, or Boubou closes the connection. A head over 8 KiB or with more than 64 header fields gets `400 invalid_request`. Body bytes sent with the head do not count toward its size.

Once a POST has its turn, its body must keep moving. If the body stops for 30 seconds before it is complete, Boubou answers `408 upload_timeout` and the voice runner never gets the whole request. On a Mac, Boubou can miss that a client reset its connection right after it sent part of the body. The turn then lasts until those 30 seconds are over, and the next audio POST can get `503 queue_timeout`. Time spent waiting in line does not count. A reply that is not streamed, and every transcription, arrives only when the work is done, so Boubou waits for it. The voice runner answers `504 runner_timeout` instead if a reading produces no new audio for 300 seconds before any audio is sent. Boubou answers `504 runner_timeout` to a transcription with no result 300 seconds after the runner got the whole recording. A result that arrives later is discarded. Once a reply has started, if it stops for 300 seconds, Boubou closes the connection, so a streamed reply ends without its last chunk.

If the whole runner hangs before a reading's first audio, no answer comes, so set a time limit in your app. With `stream: true`, 60 seconds for the first audio is enough: up to 30 seconds in line, then audio normally starts within seconds. Without it, allow for the length of the text. When the limit passes, close the connection. A full service then gives up on the runner after about 15 seconds and loads a new one. In a test on Linux it took requests again after about 40 seconds. With `--apis speech` or `--apis speech,transcription` it does not, and later POSTs get `503 queue_timeout` until the owner restarts `boubou serve`.

If the client leaves before recognition starts, the runner stops decoding or waiting and does not recognize the recording. If it leaves later, or after a timeout, it depends on `components.stt` in capabilities. Whisper Large V3 Turbo takes the whole recording at once, so the runner cannot stop before the end. The other recognizers take a long recording in parts of at most 30 seconds, and the runner stops after the part it is on. The exception is the Windows runner for transcription without Realtime, where Parakeet also takes the whole recording at once. If the runner needs more than about 10 seconds to finish, Boubou [replaces it](docs/service.md#if-the-voice-runner-exits-or-gets-stuck), and other requests get `503 runner_unavailable` until the new one is ready. With `--apis speech,transcription` it is not replaced: other audio POSTs wait until it finishes, or get `503 queue_timeout` after 30 seconds. If it never does, the owner has to restart `boubou serve`.

Boubou forwards one operation, its content type and the framed body to the local voice runner. The URL query and client credentials stay at the gateway. Keep secrets out of the body, which passes through unchanged.

### Language hint

If `transcription.language_hint` is `true` in [capabilities](#discover-before-recording), you can name the language of a recording. Check the flag first. It is `true` only for Whisper Large V3 Turbo on a Mac, and only if the owner added no pipeline options. Send one code from `transcription.language_codes` in `language`, such as `language=th`. Case and surrounding spaces do not matter. The hint covers this whole recording and nothing after it. Without it, Whisper detects the language from the first 30 seconds.

Boubou does not check that the hint is right. With a wrong one, Whisper can translate, invent or garble words. In `verbose_json`, `language` is then empty, because a hint is not a detection.

An unknown code gets `400 unsupported_parameter`. So does every hint if the flag is `false`, and then `language_codes` is absent. Several languages at once are never supported: `languages` or `languages[]` gets the same error, or `invalid_request` together with `language`. A Realtime session does not use `language_codes`. It has [its own rules](#realtime-audio-settings).

### Completing a reading

By default, `/audio/speech` returns the complete WAV or PCM with its exact `Content-Length`. If synthesis fails or produces no audio, Boubou discards any buffered samples and returns `500 inference_failed`, or `504 runner_timeout` if the voice stopped producing audio for 300 seconds. With Qwen3-TTS on a Mac, a single sentence that takes more than about two minutes to speak also fails with `inference_failed`. Split it into shorter sentences.

With `stream: true`, playback can start with the first audio block. A `200` confirms only that playback can begin. If synthesis then fails, Boubou closes the transfer without the final HTTP chunk. No JSON follows the audio. On a read error or incomplete transfer, stop playback, discard the partial reading and [do not retry automatically](#request-errors).

## Browser Realtime

Use the printed API URL as `apiURL` and enter the real `key` at runtime only on a page you trust. These WebSocket offers keep the key out of the URL and work with or without `--require-key`.

```js
const url = new URL(`${apiURL}/realtime?model=boubou`);
url.protocol = url.protocol === "https:" ? "wss:" : "ws:";
const socket = new WebSocket(url, ["realtime", `openai-insecure-api-key.${key}`]);
```

Once connected, `socket.protocol` is `realtime`. Wait for `session.created` before sending events. If the handshake fails, the browser reports a connection error and hides the HTTP status and body. To check the key, request `GET /v1/models` with the Bearer header.

See the [Realtime mapping](docs/link.md#realtime-mapping) for app context, events and an isolated text request that neither reads nor changes the conversation.

## Realtime voice

Use the first `session.update` to set `session.audio.output.voice` to an ID in `realtime_voices`. Instructions and tools can travel in the same event. Omit the voice to keep the [startup voice](#voice-access). When the language of recognized speech changes, Kokoro can switch to that language's default speaker. It speaks English, Spanish, French, Italian and Portuguese, and on a Mac also Hindi, Japanese and Chinese. On a Mac it chooses those three from the characters of each sentence, so they also work after a typed message. A typed message does not change a Spanish, French, Italian or Portuguese voice to English, even if the reply is in English. Boubou cannot tell other languages in Latin letters, such as German, from these by their characters. If the model replies in one, the current voice reads it with its own accent, usually an English one. A spoken reply leaves out letters that its Kokoro voice cannot read, such as Korean, Cyrillic or Arabic ones. The transcript keeps them, and a reply with nothing else to read completes without audio.

```json
{"type":"session.update","session":{"type":"realtime","instructions":"Answer in one sentence.","audio":{"output":{"voice":"alba"}},"tools":[]}}
```

An unavailable voice or a change after conversation starts returns `invalid_value`. A voice object, `session.voice` or a per-response voice returns `unsupported_parameter`. Correct the setting and send the update again. A refused event leaves the session unchanged.

Separate [HTTP readings](#audio-posts) and the [local game link](docs/link.md#realtime-mapping) keep their own voice choices.

## Realtime audio settings

Boubou refuses audio settings that it cannot apply. These are accepted, and so is leaving any of them out or sending `null`. In `session.update`, a field that you leave out keeps its earlier value:

| Field | Accepts | Default |
| --- | --- | --- |
| `session.audio.input.format`, `session.audio.output.format`, `response.audio.output.format` | `{"type": "audio/pcm", "rate": 24000}`. G.711 is not supported | 16 kHz for the session. A response uses the session's rate |
| `session.audio.input.turn_detection.type` | `server_vad`, required whenever you send `turn_detection` settings. For [turns you end yourself](#requesting-a-reply-to-committed-speech), send `turn_detection: null` | `server_vad` |
| `session.audio.input.turn_detection.eagerness`, `idle_timeout_ms` | Only `null` | `null` |
| `session.audio.input.turn_detection.min_interruption_words`, `false_interruption_timeout_ms` | A JSON integer of at least 0 words, and one of at least 1 millisecond. Not `"2"` or `2.0` | 0 words and 2000 |
| `session.audio.input.noise_reduction` | Only `null` | `null` |
| `session.audio.input.transcription` | Any `model`, which selects nothing. A `language` of `"auto"`, or a code that both the recognizer and the voice let a session choose. Parakeet, the recognizer on Linux, Windows and most macOS profiles, takes no code, not even for a language it transcribes, so leave `language` out unless you need it. A blank `prompt`, empty `keywords` and `languages`, and a `null` `delay` | `null` |
| `session.audio.output.speed`, `response.audio.output.speed` | 1 | 1 |

Anything else returns an `error` with the full path in `error.param` and your `event_id`. Its `error.code` is `invalid_value` for a wrong interruption value, a wrong value for a field under [Automatic turn detection](#automatic-turn-detection), `turn_detection` settings without a `type`, and a value of the wrong JSON type for an object, `model` or `language`. Otherwise it is `unsupported_parameter`. The whole event is refused: no setting changes, no new reply starts and an active reply continues. If several fields are wrong, the error names one. Correct it and retry on the same connection.

Use 24 kHz, the rate that OpenAI clients expect: set `format` for both `input` and `output`, and check it in `session.updated` before you send audio. A session direction runs at 16 kHz while its `format` or `rate` is left out. To return to 16 kHz, send `"format": null` or `"rate": null`. A `format` without a `rate` keeps the earlier rate.

`session.created` and `session.updated` report the format, speed and turn detection in use, including defaults that you did not set. `min_interruption_words` and `false_interruption_timeout_ms` are left out until you set them. `"rate": null` means 16 kHz, because OpenAI's types allow no other number than 24000. `"turn_detection": null` means that you end the turns yourself. You can send the reported `audio` object back in `session.update` without changing anything.

Boubou has no semantic turn detection. In place of `semantic_vad` and its `eagerness`, send `"turn_detection": {"type": "server_vad"}`.

Boubou ignores fields it does not know, such as the older `input_audio_format`. `session.updated` still repeats them, so an echo does not confirm that a field works.

### OpenAI Agents SDKs

Both SDKs ask for `semantic_vad` by default, and the Python one also for a voice. Override both. This was checked with `openai-agents` 0.29.0 and `@openai/agents-realtime` 0.25.0.

```python
session = await runner.run(model_config={"initial_model_settings": {
    "voice": None,
    "turn_detection": {"type": "server_vad", "interrupt_response": True},
}})
```

```js
new RealtimeSession(agent, { config: { audio: { input: { turnDetection: { type: "server_vad" } } } } });
```

In JavaScript, also leave out `voice` on the agent and in `config`.

## Realtime reply settings

These values are accepted, and so is leaving a field out or sending `null`:

| Field | Accepts | `error.code` for other values |
| --- | --- | --- |
| `session.temperature`, `response.temperature` | Only `null` | `unsupported_parameter` |
| `session.truncation` | `"auto"`, which is the same as leaving it out. On macOS and Linux also `"disabled"`. Not a retention ratio | `unsupported_parameter` |
| `response.truncation` | Only `null` | `unsupported_parameter` |
| `session.max_output_tokens`, `response.max_output_tokens` | A whole number of at least 1, or `"inf"`. On macOS and Linux, the number must be smaller than the session's [context budget](#choose-the-context-budget) | `invalid_value` |

The `error` event carries the full path in `error.param` and your `event_id`. The whole event is refused: no setting changes, no new reply starts and an active reply continues.

Boubou cannot see pictures. It refuses a `conversation.item.create` or `response.create` with an `input_image` in the same way, with `unsupported_parameter` and a path such as `item.content[0].type`. Nothing from that event joins the conversation. An event over `max_message_bytes`, as with most camera pictures, closes the session with code 1009 instead. Pictures reach the language model only if the owner connected another model server with pipeline options, or a local model with `--llm_is_vlm`.

A `max_output_tokens` in `response.create` overrides the session's for that reply, also when it is `"inf"`. [Realtime context limit](#realtime-context-limit) describes what the value does on macOS and Linux.

On macOS and Linux, with `truncation: "auto"`, an automatic reply to speech that does not fit the [context](#realtime-context-limit) removes the oldest whole turns from the conversation until it fits:

- Your app gets `conversation.item.deleted` with the `item_id` of each removed item. The model no longer sees them. The event can arrive before `input_audio_buffer.speech_stopped`, even in a short pause of the speech, because Boubou prepares the reply early. The items stay removed if the user then goes on speaking.
- A turn is what your app and the user added since the last reply, with that reply, its calls and their results. The instructions, your input since the last reply and the turn of a result that came since then always stay. There is one exception: an assistant message or a function call that your app adds itself ends a turn too. Boubou keeps the turns that it ends longer than older ones, but removes them if the rest does not fit.
- Boubou removes more than it must, usually down to about three quarters of the room, so that not every reply has to remove something.
- A call whose result you have not sent yet can be removed too. The model still knows that it runs, and it comes back when you send the result. When there is no room, Boubou forgets such calls, the oldest first: above 16, or if removing old turns is not enough. The result of a forgotten call is refused, so send a result for every call.
- If the latest turn does not fit even alone, the reply fails with `input_too_long` and nothing is removed. A later turn that fits is answered, and can remove the one that failed.
- With `truncation: "disabled"`, nothing is removed to make room. The reply fails with `input_too_long` until you delete items yourself.

Unlike OpenAI, `"auto"` covers only automatic replies to speech. A `session.update`, `conversation.item.create` or `response.create` that does not fit is [refused](#realtime-context-limit) and removes nothing. Near the limit, that can be the result of a call. Delete old items, then send it again. An app that requests its replies with `response.create` and never deletes items gets `input_too_long` once the context is full. That includes typed input and [committed speech](#requesting-a-reply-to-committed-speech) with `turn_detection: null`.

Until then every message stays word for word, however many there are. Earlier versions summarized a conversation above 30 user messages without an event. To keep old facts, summarize them yourself before the context is full:

1. Request a summary with a [text reply outside the conversation](docs/link.md#realtime-mapping). Put the old text in its `input`.
2. Delete the old items with `conversation.item.delete`. Delete a call together with its result.
3. Add the summary with `conversation.item.create`. It joins the end of the conversation, so say in its text that it is a summary of what came before.

The Windows runner does not check the context yet, and refuses `"disabled"`. So do the other runners with a language model that they cannot check, such as another model server from the pipeline options, and with a vision model on a Mac, whose pictures they cannot count. They still check the text of that vision model: a reply to speech that does not fit fails with `input_too_long`, so delete old items yourself. All of these shorten a conversation by its number of user messages, without an event:

- When a reply completes, Windows removes the oldest turns above 30 user messages. The others let the language model summarize everything before the latest user message in the background, except function calls that still wait for a result. If that fails, they try again after the next reply.
- Above 60 user messages, each new one removes the oldest turn.

## Exact instructions

On modular profiles, Boubou adds rules of its own to every system message, such as the reply language. For a text reply outside the conversation you can turn that off, for example to get another language or only JSON:

```json
{"type":"session.update","session":{"type":"realtime","exact_instructions":true}}
```

Wait for `"exact_instructions_confirmed":true` in `session.updated`. Older runners may echo the field without that receipt. The setting belongs to this session. Request `false` to restore the default. Any other value returns `invalid_value` for `session.exact_instructions` and changes nothing.

From then on, the system message of a `response.create` with `conversation: "none"` and `output_modalities: ["text"]` is its `instructions`, character for character. The model's own chat template can still trim spaces at the ends. Without `instructions`, the reply uses the session's, also unchanged. A system message that starts `input`, or the conversation if you leave out `input`, follows them. A later `session.update` of this setting does not affect a request that you already sent.

Spoken replies and text replies in the conversation keep all their rules. See the [Realtime mapping](docs/link.md#realtime-mapping) for a request that also leaves out the history. The [local game link](docs/link.md#use-your-instructions-exactly) has the same setting.

## Reply language

On modular profiles, Boubou tells the model to reply in the voice's language, or in the language of the user's latest message on the profiles that follow it. A sentence in your `instructions`, such as "Always answer in English.", often does not change that. Choose the language with a setting instead:

```json
{"type":"session.update","session":{"type":"realtime","reply_language":"en"}}
```

Wait for `"reply_language_confirmed":true` in `session.updated`. Older runners may echo the field without that receipt. From then on, `session.reply_language` in every `session.updated` is the setting in effect. The setting belongs to this session. An update without the field keeps it, and `null` restores the default. After `null`, Kokoro can keep its last voice until the user speaks.

The value is one language code that the running voice speaks. Case and surrounding spaces do not matter. Kokoro takes `en`, `es`, `fr`, `it` and `pt`, and on a Mac also `hi`, `ja` and `zh`. A voice with one fixed language takes only that one. Any other value returns `invalid_value` for `session.reply_language`. The message lists the codes that work, and the whole event changes nothing.

The setting covers all replies requested after it, spoken or as text, to speech, typed messages and tool results, also with other `instructions` in `response.create`. The voice reads them in that language. The model can still miss it now and then.

The one exception is a text reply with [exact instructions](#exact-instructions). It gets no rule at all, so name the language in its `instructions`. You can use both settings in one session, and `session.updated` shows both.

This is not `session.audio.input.transcription.language`, which is about what the user speaks.

## Length of spoken replies

On modular profiles, Boubou tells the model to keep spoken replies to one or two sentences unless the user asks for more. To decide the length in your own `instructions`, for example to have a whole passage read out, leave that rule out:

```json
{"type":"session.update","session":{"type":"realtime","app_reply_length":true}}
```

Wait for `"app_reply_length_confirmed":true` in `session.updated`. Older runners may echo the field without that receipt. The setting belongs to this session and to the replies requested after it. Request `false` to restore the default. Any other value returns `invalid_value` for `session.app_reply_length` and changes nothing.

All other rules stay, and so does [`max_output_tokens`](#realtime-reply-settings), which can still cut a long reply. Without `instructions` of your own, Boubou's default ones ask for less than 20 words. The [local game link](docs/link.md#choose-how-long-spoken-replies-are) has the same setting.

## Automatic turn detection

By default Boubou detects when the user starts and stops speaking. Change it with these fields of `session.audio.input.turn_detection`, next to `type: "server_vad"`. The defaults are those on macOS and Linux. On Windows, `silence_duration_ms` starts at 30000:

| Field | Accepts | Default | Effect |
| --- | --- | --- | --- |
| `threshold` | 0 to 1 | 0.6 | How sure the detector must be that a sound is speech. At 0.15 or below, detected speech never ends by itself |
| `silence_duration_ms` | Whole number, at least 0 | 64 | Minimum silence that ends speech |
| `prefix_padding_ms` | Whole number, 0 to 30000 | 500 | Audio kept from before the detected start, if that much exists since the last turn's audio |
| `create_response` | `true` or `false` | `true` | Reply when the user stops speaking |
| `interrupt_response` | `true` or `false` | `true` | Stop a reply when the user starts speaking |

The end-of-turn model can wait longer than `silence_duration_ms` when a sentence sounds unfinished. Padding only adds audio. It does not count as speech or change whether a sound continues the last turn.

A field that you leave out of a later update keeps its value. `null` restores its default. Changing to `turn_detection: null` and back to `server_vad` starts from the defaults, and so does a new session.

A value that is not accepted returns an `error` with `invalid_value` in `error.code`, the full path in `error.param` and your `event_id`. The whole event is refused and no setting changes. Correct the value and retry on the same connection.

## Letting the assistant speak first

A `response.create` works before the first user message, for example with `instructions` that ask for a greeting. The same goes for a reply outside the conversation with an empty `input`.

A `response.create` right after a reply, without a new message, gives another reply. Say in its `instructions` what it is for.

None of this has been tried on Windows yet.

## Requesting a reply to committed speech

Your app can end each turn itself, for example with a push-to-talk button, if `realtime.turn_detection` in [capabilities](#discover-before-recording) lists `manual`. That is only the name in capabilities, not a value to send:

1. Send `turn_detection: null` in `session.update` and wait for `session.updated`.
2. Send the audio with `input_audio_buffer.append`. A pause does not end the turn. To discard it, send `input_audio_buffer.clear`.
3. Send `input_audio_buffer.commit` and wait for `input_audio_buffer.committed`. No reply starts by itself.
4. Send `response.create`.

You can also send `response.create` right after the commit. You never have to wait for the transcript. Boubou holds the request until every turn committed before it has been transcribed, then checks its size and answers with those words in the conversation. Events that you send after it wait behind it in order.

- If a transcript is empty or fails, the reply still starts. It answers the conversation without that turn. To avoid that, wait for `conversation.item.input_audio_transcription.completed` and look at `transcript` before you ask for a reply.
- If the commit is refused, for example because the button was only tapped, the reply still starts without the new speech. To avoid that, wait for `input_audio_buffer.committed` before you ask for a reply.
- `response.cancel` withdraws a held request. No event follows for that request, and you can send the next one. The committed words stay in the conversation.
- Wait for the transcript before you add other items. An item added earlier comes before the spoken words in the conversation, so the model reads those words as the latest message.
- A second `response.create` fails with `conversation_already_has_active_response` in both `error.code` and `error.type`, as it does during a reply.
- A request with `conversation: "none"` does not wait.

A turn can hold `max_turn_seconds` of audio, 60 seconds. One sample more discards the whole turn with `input_audio_buffer_too_long` in `error.code`, and later audio is ignored until you send `input_audio_buffer.clear` or `input_audio_buffer.commit`. That commit returns `input_audio_buffer_commit_empty`, because nothing was kept, and the next audio starts a new turn.

A commit with less than `min_input_ms` of audio, 32 ms, returns an `error` with `input_audio_buffer_commit_empty` in both `error.code` and `error.type`. Unless the turn was discarded for its length, the audio is kept, so you can add more and commit again.

If the owner started the service with their own speech pipeline options, `profile_id` is `custom`. Capabilities then list only `server_vad` and leave out both limits, because turns that the app ends have not been tested with such pipelines.

## Realtime tool choice

Apps choose which functions to expose for each decision. BouBou preserves the requested set and validates proposals against it. There is no protocol quota on the number of functions. The size of a serialized event and the capacity of the selected model are separate constraints. See the context checks below and the [Link contract](docs/link.md#content-limit).

Offer only functions the user may request. Use distinct names of 1–64 ASCII letters, digits, underscores or hyphens. Give each function an object parameter schema, including an empty one for a function with no arguments. The packaged models validate completed calls locally. Schema references must resolve inside the submitted schema.

The defaults are an empty list, `tool_choice: "auto"` and `decision_model: "disabled"`. A `response.create` can replace the session tools and choice independently for one reply. Omission inherits. An empty list clears. Automatic speech replies use the session settings at the start of generation.

| Effective choice | Result |
| --- | --- |
| `"auto"` with no tools, or `"none"` | Speech or text only |
| `"auto"` with tools | Native language-model choice, or the agreed local check below |
| `"required"` | One validated proposal for an offered function |
| `{"type":"function","name":"lookup"}` | One validated proposal for `lookup` |

Forced and named choices skip the decision model. A required choice needs a nonempty list. The named function must be in that list. Invalid combinations produce an error. An interrupted, invalid or incomplete call grants no permission to act.

### Decision turns

By default a spoken reply calls a tool only when the user's latest words ask for it. To let the model decide on its own whether to speak or propose an offered function, also after an app event, request native decision turns:

```json
{"type":"session.update","session":{"type":"realtime","decision_turns":true}}
```

Wait for `"decision_turns_confirmed":true` in `session.updated`. Older runners may echo the field without that receipt. Decision turns use native choice, so the runner rejects them together with `decision_model: "enabled"`. Request `false` to restore the default. A proposal still grants no permission: check it against your current state before acting. The [local game link](docs/link.md#decision-turns) uses the same field.

### Optional decision model

For Realtime, the operator provisions the [separate package](engines/README.md#optional-action-decisions) of about 600 MB with `boubou serve <model> --decision-model`. Discovery and API requests cannot download weights or supply a model path. The [local desktop link](docs/link.md#optional-decision-model) can prepare the component automatically for a connected app.

On a fresh socket, request assistance before offering any tools. To change strategy later, finish outstanding work and clear the session tools first. A robot without access to discovery can use the same exchange.

```json
{"type":"session.update","session":{"type":"realtime","tools":[],"tool_choice":"auto","decision_model":"enabled"}}
```

Wait for **both** fields shown in this abbreviated server event. Older runners may echo arbitrary session fields.

```json
{"type":"session.updated","decision_model_confirmed":true,"session":{"decision_model":"enabled"}}
```

Then send the next update with your functions. To turn assistance off, request `"disabled"` with empty tools and wait for matching confirmation. A rejection leaves settings unchanged. Without confirmation, keep tools empty or deliberately choose native behavior. Negotiate again after reconnecting.

On a new user request with eligible tools, the optional model scores the latest words, recent conversation since the last tool result, app context and offered descriptions locally. The language model can propose a call, ask for a missing detail or answer without acting. For this check the local model sees prior outcomes as context, without earlier call syntax to imitate. The conversation still contains the original calls and results. Context, an event or a tool result cannot authorize work. Scoring failures and timeouts end the reply without a call. Never retry these automatically with a different strategy.

- **Keep descriptions short.** The decision model reads at most 64 tokens of a tool's name and description together. Languages differ: 46 Chinese characters can take 66 tokens. One longer tool fails every request that the decision model checks, whatever the user says. No call starts. The `error` event has code `invalid_value` and param `response.tools`, also when the tool came from the session. Its message names the tool and the limit. A `response.create` gets it instead of `response.created`. An automatic reply to speech [fails](#failed-realtime-replies) with it. Shorten the name or description before you try again.
- **Expect a limit on long messages.** The decision model reads at most 256 tokens of the latest message, a few of which Boubou uses itself. That is about 200 words of plain English or 170 Chinese characters, and fewer with names, numbers or technical terms. Boubou never cuts a longer message, because that could hide the words that forbid an action. Instead the request fails with code `invalid_value` and param `response.input`, and no call starts. The error's message names the limit, never the words. It arrives like the one for a long description. Send a shorter message, or set `tool_choice` to `"none"` or a named function, which skips the decision model. A transcript stays in the conversation, so a `response.create` with that choice can still answer it.
- **Say when a request means act now.** Boubou has no rule for your kind of app. If it books or changes appointments, say in its instructions or a tool description that such a request should be proposed now. For example: "An explicit request to book, change or cancel an appointment is a request to act now." Only the language model reads the instructions. A tool description also reaches the decision model and counts toward its 64 tokens.
- **Offer a small set.** All offered tools share one scoring deadline of about five seconds. A long list can miss it on a slow or busy computer, and the request then fails.

## Realtime tool results

On modular profiles, your client decides whether to request a follow-up. When you receive `response.function_call_arguments.done`, wait for the matching `response.done` with status `completed` before acting. Check the call against the final output and your current permissions, user intent, arguments and exact target. Execute it at most once per `call_id` in the session. Also protect the operation itself against duplicates with a new ID. Cancel stale proposals and report success only after verifying the effect.

Return each result once with `conversation.item.create`. Set the item's `type` to `function_call_output`, reuse the original `call_id` and send `output` as a string. Boubou records the result and sends `conversation.item.created` without starting another model request.

Wait for a receipt for every result. If you need a reply, send one `{"type":"response.create","response":{"tools":[],"tool_choice":"none"}}` for the batch. This clears tools for that reply only. Skip the follow-up if the action only started or was cancelled.

## Interrupting a Realtime reply

Stop playback. Send `response.cancel` once for an active reply and wait for its `response.done` before requesting another.

- A cancel can take effect late, after the runner has checked the events you sent before it. On packaged Linux each check can take up to 5 seconds. The reply can still finish as `completed` in that time.
- Once you cancel, ignore that request's audio and calls, whatever its final status.
- If it finished with a function call, return a `function_call_output` for each `call_id`. `response.create` fails with `function_call_output_pending` only while the conversation ends with a result and another call since the user's last message has none. Otherwise the reply starts, and the model is told which calls still run.
- With the decision model on, a cancel can arrive before `response.created`. No event follows for that request, and you can send the next one.

If the user stops a reply before any of it was heard, the next reply is told that the request was cancelled, so it answers only the new message. This applies to typed requests, and to spoken ones if your app ends each turn itself with `turn_detection: null`. When the runner detects the end of speech, a cancel can also mean that the user paused and went on. Then the next reply answers both messages.

If the user really stopped the reply, for example with a stop button, say so with this exact `event_id`:

```json
{"type": "response.cancel", "event_id": "boubou-stopped"}
```

Then the next reply is told that this request was cancelled too. Keep the plain cancel for a user who goes on speaking. To withdraw a request completely, delete its message with `conversation.item.delete`.

On modular profiles, you can send the next `response.create` as soon as the cancelled reply ends. Generation waits for the previous model and speech workers to finish, even for text-only requests outside the conversation. You can cancel a waiting reply the same way.

If cleanup takes more than 10 seconds, the runner stops and the connection closes. Discard pending requests. Boubou starts a new runner, so open a fresh session once `/v1/capabilities` reports `idle` again.

After an interruption, the conversation keeps only the words that were heard, by the runner's estimate. If `realtime.item_truncate` is `true` in the [capabilities](#discover-before-recording), your app can tell it where playback stopped. Send this after any `response.cancel`:

```json
{"type": "conversation.item.truncate", "item_id": "item_123", "content_index": 0, "audio_end_ms": 1500}
```

- Take `item_id` from the reply's `response.output_audio.delta` events. `audio_end_ms` counts the milliseconds of that item's audio that played. If more items waited in your player, send one event for each, with 0 for those that nobody heard.
- The conversation keeps the words that fit in that time, which is an estimate too. With 0, the spoken text is removed. A position past the end of the audio keeps all the text that was spoken.
- Unlike OpenAI, Boubou sends no `conversation.item.truncated`, and no `error` for an item that it does not know, that has no audio or whose reply is still active. It ignores those events. An event with a missing or malformed field returns `unknown_or_invalid_event` in `error.type`.

## Failed Realtime replies

When a reply fails, Boubou sends an `error` event with `response_failed` in `error.type`, then `response.done` with status `failed`. Only that status decides whether a reply succeeded. Discard any text or audio that arrived before the failure. A reply that fails before its first words has none. With Qwen3-TTS on a Mac, a reply also fails if one piece of its speech, usually a sentence, takes more than about two minutes, because the voice cannot finish it.

On a Mac with Qwen3-TTS or Kokoro, the text of a spoken reply arrives as the reply is spoken, not all at once. The text of a long reply can take as long to arrive as its speech takes to make. Text-only replies are not affected.

While the connection stays open, you can send the next `response.create` after `response.done`. If the failed reply was an automatic answer to speech, the events that end that speech, from `input_audio_buffer.speech_stopped` to its transcript, can arrive after `response.done`.

## When Boubou stops

When `boubou serve` is asked to stop, it closes an open Realtime session at once with WebSocket close code 1001. A reply that is still speaking is cut off, and no `response.done` or `error` event follows. A pending tool call gets no further reply. Reconnect after the restart and start a new conversation. A connection that was still being set up gets `503 shutting_down` instead.

## Realtime context limit

With the packaged Linux language model, the voice runner checks `session.update`, `conversation.item.create` and `response.create` before applying them. The model server counts the request for the reply that would follow: instructions, tools, conversation and new input. For an update or item, it assumes a reply in the session's `output_modalities`. A `response.create` is counted in its own `output_modalities`. Without them the reply speaks, even in a text-only session. Boubou keeps room for that reply: `max_output_tokens` from the response or session when it is a number, otherwise 256 tokens. With the decision model enabled and `tool_choice: "auto"`, the check of an update or item leaves out the tools.

An ordinary reply stops at that `max_output_tokens`. Without a number, it can use the rest of the context. A reply that reaches the limit or fills the context ends with status `incomplete` and `max_output_tokens` in `status_details.reason`, even if it ended by itself on the last token. It starts no function call.

On every platform, a required or named function, or one that the decision model selects, follows `max_output_tokens` too. The call can use up to that number of tokens, 256 without a value, or the rest of the context with `"inf"`. A call that reaches its limit or fills the context ends the reply as `failed`, without any function call event.

On Linux and macOS, and for Link on Windows, Boubou keeps `max_output_tokens` free for such a call when it is a number, otherwise 256 tokens. Earlier versions gave these calls at most 256 tokens. A large session value now takes that much room from the prompt, so one that fitted before can get `input_too_long`. Set a smaller `max_output_tokens` in the session, or in the `response.create` that asks for the call.

On every platform, a reply that ends as `incomplete` stays out of the conversation but the user's message stays, so an app that wants to move on can delete that message with `conversation.item.delete`. There is one exception, with `turn_detection.min_interruption_words` above 0: if such a spoken reply was interrupted and then carried on, its delivered text stays as an assistant message with status `incomplete`.

A `session.update` is checked only when it sets `instructions`, `tools`, `tool_choice`, `max_output_tokens`, `output_modalities`, `decision_model` or `context_budget`.

If the request and its reply do not fit the model's context or the session's [context budget](#choose-the-context-budget), Boubou rejects the entire event. The `error` event carries `input_too_long` in `error.code`, `session`, `item` or `response` in `error.param` and your `event_id` in `error.event_id` if you supplied a string. No settings or conversation items change and no reply or function call starts. Send less, delete earlier items with `conversation.item.delete` or lower `max_output_tokens`, then retry on the same connection. Boubou does not report the ID of a message sent in `response.input`, so give long ones your own `id` to delete them later.

A `max_output_tokens` as large as the whole context or [context budget](#choose-the-context-budget) leaves no room for any request. Boubou rejects an event that sets one with `invalid_value` in `error.code` and `session.max_output_tokens` or `response.max_output_tokens` in `error.param`. The message contains that size. The earlier settings stay in effect.

Automatic replies to speech are checked after transcription and tool selection, before generation. If the selected request does not fit, Boubou [removes the oldest turns](#realtime-reply-settings). If that is off or not enough, Boubou sends `response.created`, then an `error` with type `response_failed`, code `input_too_long` and param `response`, then a matching `response.done` with status `failed` and empty output. No assistant message or function call starts. The user transcript and earlier conversation remain available; reduce the context and retry on the same connection. The final transcription event can arrive after the failed response. If this automatic count fails, the reply fails without reporting an unmeasured overflow.

With the decision model enabled and `tool_choice: "auto"`, the model chooses before a reply is counted, on Linux and macOS. If it chooses words, no tool counts. If it chooses a function, every offered tool counts, not only the chosen one. One large tool can then push a request for a small one over the limit. Name the function in `tool_choice` to count only that one.

This is separate from the `max_message_bytes` limit on one event. If counting an explicit event fails, the event applies unchecked. The Windows runner does not check yet.

On macOS, the same events and automatic replies are checked in the same way, with the same errors. The request and its reply share 8,192 tokens on every Mac, unless the session chooses another [context budget](#choose-the-context-budget). A reply in words takes its room from `max_output_tokens`:

| `max_output_tokens` | Kept free for the reply | The reply stops at |
| --- | --- | --- |
| Left out of the response and session | 1,024 tokens, which leaves 7,168 of 8,192 for instructions, tools, conversation and new input | 1,024 tokens |
| A number | That number. Above 1,024, less room is left for the request | That number |
| `"inf"` | 1,024 tokens | The end of the context or budget, so it can be much longer than 1,024 tokens. Some Realtime clients send `"inf"` by default |

This applies to spoken and text replies, to automatic replies, which follow the session's value, and to replies for which the decision model selected no function. A reply keeps the value it was requested with, even if a later `session.update` changes the session's or a brief noise interrupts it and Boubou starts it again. A [required, named or selected function](#realtime-context-limit) keeps 256 tokens free instead of 1,024 unless the value is a number.

If the words are cut off at their limit, the reply ends as `incomplete` with `max_output_tokens` in `status_details.reason` and starts no function call. Unlike on Linux, a reply that ends by itself on its last token is `completed`. Keep requests much shorter if you can: on a 16 GB M1 Pro, the first text takes about 23 seconds at 7,168 tokens and about 10 seconds at 3,072.

### Choose the context budget

The context budget is the number of tokens that a request and its reply can use together. Set it for one session on macOS or Linux:

```json
{"type":"session.update","session":{"type":"realtime","context_budget":{"total_tokens":33002}}}
```

Wait for the server-only receipt in `session.updated`. Older runners may echo the field without it:

```json
{"type":"session.updated","context_budget_confirmed":{"total_tokens":33002,"maximum_tokens":262144},"session":{"context_budget":{"total_tokens":33002}}}
```

| Runner | Default | Largest budget |
| --- | --- | --- |
| macOS | 8,192 | The model's own limit, 262,144 for every packaged Qwen model |
| Linux | 32,768 | 32,768 |
| Windows | 8,192 | None. The field returns `unsupported_parameter` for `session.context_budget` |

Leave the field out to keep the session's budget. Send `"context_budget":{}` to restore the default. A `response.create` cannot set it. A new connection starts with the default.

Boubou uses the number exactly or refuses it. The smallest budget is one token more than the room kept for a reply: 1,025 on macOS and 257 on Linux without a numeric `max_output_tokens`. If the same update sets a number, the smallest is 2, and that number must be below the budget. Any other value returns `invalid_value` for `session.context_budget.total_tokens`, with the range in the message and in `error.minimum` and `error.maximum`. A budget too small for the conversation and the other settings in the update returns `input_too_long`. In both cases nothing in the update applies. An update never drops turns to fit a budget. A later automatic reply to speech [can](#realtime-reply-settings).

The budget applies to every later request. A reply that you already requested keeps the budget it was requested with. On Linux, a session that sets a budget has each request counted again just before generation. If that count fails, the reply fails.

The maximum is the model's limit, not a promise about speed or free memory. Long prompts are slow, and a large budget can use much more memory. On macOS, Boubou keeps what the packaged Qwen models have read until the session ends, so an ordinary reply reads only what is new. It reads the whole prompt again after changed instructions or tools or after old turns were removed. In a long conversation, it also does so after a forced function call or a reply with its own settings. The [local game link](docs/link.md#choose-the-context-budget) has the same setting, and drops old turns for its typed turns and events too.

## Request errors

Boubou checks the size of the request head, then the route, method and upgrade, then the transport, credentials and voice access, before asking for approval or reserving the model. Refusals that a restart would not change, `unsupported_profile` and a private voice's `voice_access_denied`, come before `shutting_down`. When the gateway refuses a request, read `error.code` in the JSON response. This includes paths outside `/v1` and a refused phone connection. A `HEAD` response has no body. Errors from the model server can have a different format.

| Status and code | What to do |
|---|---|
| 404 `not_found` | Check the path. API paths start with `/v1`. |
| 405 `method_not_allowed` | Use the method in `Allow`. |
| 400 `invalid_request` | Keep the request head within 8 KiB and 64 header fields. Use a WebSocket upgrade for Realtime only. For an [audio POST](#audio-posts), check body framing. For speech, send a UTF-8 JSON object with finite numbers and each field at most once. For transcription, send valid multipart with one `file` part and each setting at most once. Correct the type of the field in `error.param`, such as `voice` as a string and `strict_voice` as a boolean. |
| 400 `invalid_input` | Put nonblank text in `input` that [the voice can read](#audio-posts). |
| 400 `invalid_format` | Set `response_format` to `wav` or `pcm` for speech, or `json`, `text` or `verbose_json` for transcription. |
| 400 `invalid_audio` | Send the recording as WAV, FLAC, MP3 or Ogg (Vorbis or Opus) in the `file` part, sampled at up to 192 kHz with up to 8 channels. |
| 400 `empty_audio` | Send a recording that contains audio frames. Silence is fine. |
| 400 `unsupported_parameter` | Omit the field in `error.param` or use its default, such as `speed: 1`. |
| 400 `voice_not_found` | Choose an ID from [the current voice list](#voice-access) before requesting strict matching. |
| 415 `unsupported_media_type` | Set `Content-Type: application/json` on a speech request and `multipart/form-data`, spelled in lowercase, on a transcription. |
| 403 `tls_required` | Reconnect over HTTPS or WSS before sending a key on the LAN. |
| 403 `voice_access_denied` | Ask the owner to [restart with a built-in voice](#voice-access). Changing keys or requesting another voice cannot enable speech. |
| 403 `device_denied` | Check the [terminal decision](#approving-a-robot). Time spent behind other prompts counts toward the deadline. An immediate refusal means too many robots were already waiting. Reconnect after a timeout or use WSS with the real key. |
| 400 `ambiguous_credentials` | Send one key by Bearer header, WebSocket offer or query. Remove duplicates even if they agree. |
| 400 `key_in_url` | Remove the `key` query parameter entirely, even if its value is empty. Use a Bearer header or the browser offers. |
| 401 `invalid_api_key` | Use the key from `serve`. It prints the key or, as a service, the path of its key file. The two placeholders work only in Bearer headers under the default rules above. |
| 400 `unsupported_profile` | `--apis` left out this operation. Restart `boubou serve` with it in the list, or without `--apis`. |
| 409 `busy` | Wait for the active request or conversation to finish. |
| 409 `voice_unavailable` | The owner withdrew the [shared voice](#share-a-local-voice), its files changed, or the voice runner could not read it. Choose another one from [the list](#voice-access), or ask the owner to restart `boubou serve`. |
| 413 `body_too_large` | Keep speech JSON within 64 KiB and the whole transcription upload within 26 MiB. |
| 413 `input_too_long` | Split the text into readings of at most 4,096 characters. |
| 413 `file_too_large` | Send a recording file of at most 25 MiB. |
| 413 `audio_too_long` | Split the recording into parts of at most 600 seconds. |
| 429 `queue_full` | Eight audio POSTs are already waiting. Retry after the seconds in `Retry-After`. |
| 503 `queue_timeout` | The POST waited 30 seconds without its turn and was not started. Try again later. |
| 503 `runner_unavailable` | The voice runner could not take the request. Either Boubou could not reach it, it closed the connection before replying, or it waited 10 seconds after receiving the whole POST for earlier work to finish. No audio or text was returned. A POST also gets this answer if the voice runner exits or is replaced while the POST waits or before its reply starts. A reply that has started is cut short. Boubou [replaces a runner that exits or gets stuck](docs/service.md#if-the-voice-runner-exits-or-gets-stuck), except with `--apis speech` or `--apis speech,transcription`. There, `boubou serve` ends if the runner exits. Try again later. If it keeps happening, ask the owner to restart `boubou serve`. A Realtime connection gets this answer instead of the upgrade when Boubou cannot reach the runner. |
| 503 `shutting_down` | `boubou serve` is stopping. **Do not repeat an audio POST automatically.** The service stopped before it could return a result, and processing may have started. A POST that was still waiting for its turn gets the same answer, so you cannot tell the two apart. After `serve` restarts, let your caller decide whether to send it again. Any other request did no work, including a robot's that was waiting for approval. Try it again after the restart. |
| 408 `upload_timeout` | Keep sending the body without a 30-second pause. The voice runner did not get the whole request, so you can send it again. |
| 504 `runner_timeout` | The voice produced no audio for 300 seconds and the reading was stopped, or a transcription had no result after 300 seconds. Try a shorter recording, or ask the owner to check the voice or recognition model before trying again. |
| 500 `inference_failed` | Speech synthesis failed before audio was sent, or recognition failed. Ask the owner to check the voice or recognition model before trying again. |

For both audio POSTs, disable automatic retries in the OpenAI SDK (`max_retries=0` in Python or `maxRetries: 0` in JavaScript). If the reply is lost, the work may already have started. A browser can also send the POST again by itself when the connection closes before the reply starts, so one `fetch()` can run the work twice. Your app cannot detect this.

Browsers can preflight each path with `OPTIONS`, including on a private network. A `204` lists the method and allowed headers, including `Authorization`, `Content-Type` and SDK metadata. It grants no access. Send the API key with the actual request. Cross-origin clients can read `Allow`, `Retry-After`, `Boubou-Voice` and `WWW-Authenticate` when present.
