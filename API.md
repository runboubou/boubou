# Requests to `boubou serve`

The printed API URL already ends in `/v1`. Use the paths below relative to that base. Send the key once. Prefer `Authorization: Bearer <key>` when you can set headers. The Realtime WebSocket link from `serve` already includes the key in `?key=`. Keep that link private and omit the header when using it.

On a shared computer or behind a proxy, check that `boubou serve --help` lists `--require-key`. Run `boubou serve kokoro:82m --local --require-key`. Put BouBou options before any pipeline overrides such as `--tts`.

With `--require-key`, every API client needs the printed key, including local apps and previously approved robots. This applies to every operation below, even model discovery on Liquid. Boubou skips approval prompts and keeps saved approvals for future runs. Browser preflights, the phone page and `/talk` keep their usual rules.

`--require-key` also works with `--offline`. To connect over the LAN, omit `--local` and use HTTPS or WSS with a certificate your client trusts. With `--offline` or `--self-signed`, Boubou uses its own certificate.

| Method | Path | Purpose |
|---|---|---|
| GET | `/models` or `/audio/voices` | List models or voices |
| POST | `/audio/speech` or `/audio/transcriptions` | Read text or transcribe a recording |
| GET with a WebSocket upgrade | `/realtime` | Start a conversation |

**Default access without `--require-key`**

- **Local native app.** Connect directly to the printed loopback address. Both ends of the connection must be on loopback, with one `Host` naming a loopback IP or `localhost` and the printed port. Omit the key or set the SDK API key to `unused` for `Authorization: Bearer unused`.
- **Browser or proxy.** Use the real key even on this computer. Any `Origin` (including `null`), `Sec-Fetch-*` or forwarding header requires it. This includes SDK calls that use Node 24's built-in `fetch`, which sends `Sec-Fetch-Mode`.
- **Realtime robot.** A device connecting directly over a private IPv4 LAN can omit the key or send `Authorization: Bearer DUMMY`. Approve its address in the terminal. Approval covers only Realtime. Listing models or voices and sending either audio POST require the real key.

**Browser Realtime**

Use the printed API URL as `apiURL` and enter the real `key` at runtime only on a page you trust. These WebSocket offers keep the key out of the URL and work with or without `--require-key`.

```js
const url = new URL(`${apiURL}/realtime?model=boubou`);
url.protocol = url.protocol === "https:" ? "wss:" : "ws:";
const socket = new WebSocket(url, ["realtime", `openai-insecure-api-key.${key}`]);
```

Once connected, `socket.protocol` is `realtime`. Wait for `session.created` before sending events. If the handshake fails, the browser reports a connection error and hides the HTTP status and body. To check the key, request `GET /v1/models` with the Bearer header.

**Request errors**

Boubou checks the route and credentials before asking for device approval or reserving the model. When the gateway refuses a request, read `error.code` in the JSON response. A `HEAD` response has no body. Errors from the model server can have a different format.

| Status and code | What to do |
|---|---|
| 404 `not_found` | Check the path. In the default mode, check that a robot without the key has approval. |
| 405 `method_not_allowed` | Use the method in `Allow`. |
| 400 `invalid_request` | Use a WebSocket client for Realtime and ordinary HTTP for the other paths. |
| 400 `ambiguous_credentials` | Send one key by Bearer header, WebSocket offer or query. Remove duplicates even if they agree. |
| 401 `invalid_api_key` | Use the key printed by `serve`. The two placeholders work only in Bearer headers under the default rules above. |
| 400 `unsupported_profile` | Liquid supports the phone page and returns an empty model list to admitted clients. For the voice API, switch to `kokoro:82m` and keep your access options. |
| 409 `busy` | Wait for the active request or conversation to finish. |

For both audio POSTs, disable automatic retries in the OpenAI SDK (`max_retries=0` in Python or `maxRetries: 0` in JavaScript). If the reply is lost, the work may already have started.

Browsers can preflight each path with `OPTIONS`, including on a private network. A `204` lists the method and allowed headers, including `Authorization`, `Content-Type` and SDK metadata. It grants no access. Send the API key with the actual request. Cross-origin clients can read `Allow`, `Retry-After`, `Boubou-Voice` and `WWW-Authenticate` when present.
