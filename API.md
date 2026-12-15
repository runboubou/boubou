# Requests to `boubou serve`

The printed API URL already ends in `/v1`. Use the paths below relative to that base. For Realtime, use the printed WebSocket link.

| Method | Path | Purpose |
|---|---|---|
| GET | `/models` or `/audio/voices` | List models or voices |
| POST | `/audio/speech` or `/audio/transcriptions` | Read text or transcribe a recording |
| GET with a WebSocket upgrade | `/realtime` | Start a conversation |

Boubou checks the route before asking for device approval or reserving the model. When the gateway refuses a request, read `error.code` in the JSON response. A `HEAD` response has no body. Errors from the model server can have a different format.

| Status and code | What to do |
|---|---|
| 404 `not_found` | Check the path and API key. |
| 405 `method_not_allowed` | Use the method in `Allow`. |
| 400 `invalid_request` | Use a WebSocket client for Realtime and ordinary HTTP for the other paths. |
| 400 `unsupported_profile` | Liquid supports the phone page and returns an empty model list to key holders. For the voice API, try `boubou serve kokoro:82m --local`. |
| 409 `busy` | Wait for the active request or conversation to finish. |

For both audio POSTs, disable automatic retries in the OpenAI SDK (`max_retries=0` in Python or `maxRetries: 0` in JavaScript). If the reply is lost, the work may already have started.

Browsers can preflight each path with `OPTIONS`, including on a private network. A `204` lists the method and allowed headers, including `Authorization`, `Content-Type` and SDK metadata. It grants no access. Send the API key with the actual request. Cross-origin clients can read `Allow`, `Retry-After` and `Boubou-Voice` when present.
