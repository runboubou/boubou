# Game Link for Lua

Copy [BouBou.lua](BouBou.lua) and the [MIT license](../../LICENSE) into your mod.
The client includes an ASCII-safe JSON codec. It needs no other Lua modules.
Use Game Link v3 on both sides. Upgrade BouBou Desktop and the Lua client
together. If setup stalls, check the versions and use one client per folder.

## Try it in Project Zomboid Build 42

1. Start BouBou Desktop. Use a local mod with its own ID, a `common/`
   directory and a `42/mod.info` file. Test in a single-player save.
2. In the mod's `42/media/lua/client/BouBouDemo/` directory, put `BouBou.lua`,
   [Demo.lua](examples/Demo.lua) and **one** example from the table.
3. Enable the mod and enter the save. The note above the player shows setup
   status. Allow the requested models and, for held speech, microphone access.
4. Use **F8** when ready. **F7** stops a request or playback, even after generation
   has finished. Choose other keys in `Demo.lua` if these are already bound.

| File | F8 | What the mod does |
| --- | --- | --- |
| [stt.lua](examples/stt.lua) | Hold and release | Display the transcript and finish. |
| [tts.lua](examples/tts.lua) | Tap | Speak one supplied line. |
| [llm.lua](examples/llm.lua) | Tap | Ask a text question and display the answer. |
| [all.lua](examples/all.lua) | Hold and release | Recheck the original player, submit the words and play the reply. |

The game creates `Zomboid/mod_storage/<mod id>/`. BouBou discovers the folder
automatically. Use one writer per mod. Keep the module under your own mod's
Lua path and change the `require` paths when adopting the examples.

## Connect your app

```lua
local BouBou = require("MyMod/BouBou")
local link = BouBou.open({ game = "projectzomboid", llm = "Qwen3.5-4B-Q4_K_M" })

Events.OnTickEvenPaused.Add(function()
    link.tick(getTimestampMs(), isGamePaused())
end)
```

In plain Lua, create `~/.boubou/apps/<app-id>/` and pass the absolute directory
as the second argument to `BouBou.open`. Set `game` to that app ID. Call
`link.tick(unixMilliseconds, paused)` from the app loop. Open a fresh client
for a different model selection. Retire the old writer first.

- Read `link.state` after a tick. Wait for `ready` before submitting. It also
  reports setup status, the current position, provisional captions and playback.
  Pause gates initial model preparation and revokes microphone access and any
  unused transcript source. Once ready, the app can still send typed requests,
  record facts or supply a line while paused. The examples wait for resume.
- For held speech, pass `link.tick(ms, paused, key, down, remember)`. Supply
  `{ key = scanCode }` or `{ mouse = button }` and your observed down state.
  Use scan codes 1–255 except 128 or mouse buttons 1–5. An invalid binding
  revokes the grant and returns `nil, "invalid_key"`. Pass `nil` for the key
  when ineligible. Report every change, including pauses
  between polls. After `state.armed`, a fresh up-to-down transition calls
  `remember()` once. Keep its result in the app as `press.state`.
- At 30 seconds of confirmed hold, macOS and Windows submit the valid clip
  once. Use `link.onCaptureLimit(press)` to show that recording ended.
  Wait for the transcript or failure. Release the key before pressing again.
  A lost grant or device still invalidates capture.
- In `link.onTranscript(press, words, language)`, ignore the words or return them once
  with `source = press` to `link.record`, `link.reply` or `link.say`. The client
  checks the handle's binding and sends the original press number. A source
  expires five seconds after transcription or earlier on revocation.
  Check `link.current(press)` before answering. A transcript can arrive
  after the recording grant expires. A newer question, even with `after`,
  retires the old source. A pending press can also cause `stale_source`.
  The recognizer may omit `language`. Empty speech ends in `no_speech`.
  `link.say(text, { source = press })` uses the position delivered with the
  transcript. Keep intent, permissions and argument choices tied to the original
  target.
- Use `link.reply({ user_text = words, context = facts, tools = offers }, memo)`
  for a complete request. The optional memo stays local on `request.state`.
  The facts apply to this reply only. Supplying `input` instead replaces
  the prompt for one reply. To keep the answer out of history too, use
  `conversation = "none"` with `input`.
- Use `link.record({ user_text = words })` to save words without a reply.
  Pass `user_text` or `item`, with optional `source` and `after`.
  Other options return `nil, "invalid_request"` before submission.
  To keep a lookup, record a whole `function_exchange` item with all calls
  followed by their outputs. See the [request contract](https://github.com/runboubou/boubou/issues/1241).
- `link.say("Hello.")` captures the position once. Inside a callback it uses
  that event's position even if several results arrive together. For delayed
  work, keep the position and pass `link.say(text, { after = saved })`
  or `link.reply({ after = saved, context = facts })`. A stale guard ends the
  request. To chain lines, submit the next one from `onDone` with
  `after = result.position`. It can play after the first line drains.
- Use `link.say("Inventory full.", { conversation = "none" })` for speech
  outside dialogue. Even when all three models are ready, it skips the LLM
  and leaves history alone. A third argument stays local on `request.state`.
- For work that can yield, pass `background = true` with
  `conversation = "none"` and text output. For generation, supply complete
  `input` and optional `tools`. A text-only `say` also works. It returns
  text or proposals without a press, history write or playback. The queue
  can return `busy`. The 30-second default (`timeout_ms`) includes waiting
  and final validation. Expiry returns `timeout` on `timeout_ms`. Check
  freshness again when the callback runs.
- By default a matched press cuts output before capture, even for silence.
  On Windows, wait for the microphone to be ready before speaking. The
  recorder skips the end of the previous sound, including a short device
  tail. The 30-second limit still starts at the press.
  A new `user_text` without `after` cuts after settings validation, before
  token counting. Set `interrupt_response = false` in `BouBou.open` to
  queue questions and keep earlier replies. A hold overlapping playback
  then fails with `busy` on `playback`, even if the last sample plays
  before the key is verified. Playback includes gaps between chunks of an
  open item. During capture, sound waits for release.

## Handle results

```lua
function link.onDone(request, result)
    -- This app skips proposals when speech fails.
    if not result.completed then return end
    for _, call in ipairs(result.calls or {}) do
        if not link.current(request) then return end
        app.consider(request, call.call_id, call.name, BouBou.json.decode(call.arguments))
    end
end
```

`app.consider` belongs to your app. Check the original intent and the current
world before every effect. Reconcile an unknown outcome with the world before
trying the action again. No result message is required. The client retires the
proposal before the callback. A private decision or a refused press leaves
the original turn eligible. `link.current(request)` can stay true after
completion. Use it to check freshness. Stop cannot undo an effect.

- `onInput(request, event)` and `onRecorded(request, event)` report committed
  items and their positions. A refused record goes to `onDone`.
  `onDone(request, result)` includes `admitted`,
  `status` and any failure code and field. Use final text in place of a caption.
  A synthesis failure (`status == "failed"` and `field == "tts"`) can still
  include the whole verified batch in `calls`. Decide whether the action
  depends on speech. A successful reply alone cannot confirm playback.
  A compact `result_too_large` failure carries no calls. Check `admitted`
  and `position` before deciding what to do next.
- `onPlayback(event)` reports the request number, item ID, status, sample
  count and rate. It can arrive after a terminal or Stop. `text` estimates
  the delivered prefix. If absent, check `code` and `field`. The prefix
  is unknown. Chain dialogue from `onDone`.
- `link.cancel(request)` targets one pending press or reply. For published work
  the cancellation has its own handle and `onDone` result. Local cancellation,
  Stop and supersession suppress the old callback. A background job preempted
  by the host can still report `cancelled` through `onDone`. `link.stop()`
  cuts playback even after synthesis. Pause revokes capture separately.
  BouBou adds no words to the prompt by default. Set `stop_note` in
  `BouBou.open` to include your own text before the next question if the
  player explicitly stopped a spoken reply before hearing a word. A direct
  retry skips the note.
  Use `link.report()` only on an explicit request for a local report.
- Submission returns a handle or `nil, reason`. An unpublished handle waits
  for room and gains `id` on first publication. `full` means the local queue
  cannot take another request. `too_large` means it cannot fit alone.
  `invalid_value` means the request could not be encoded. After a refusal,
  check `link.current(press)` again. If the host kept the source, a corrected
  request can still use it until revocation or expiry.
  The advertised limits are 4 MiB to BouBou and 128 KiB to the app, including
  escaping and framing. The client reserves room for counters, input changes
  and cancellation.
- `onLost(reason, pending)` receives published requests still awaiting a
  terminal, keyed by sequence. Their outcomes are unknown. The client opens
  a fresh binding automatically and never replays these requests.

Use `BouBou.json.array()` for an empty array in a schema, `{}` for an empty
object and `BouBou.json.null` for JSON null. Ordinary Lua sequences encode
as arrays. The client also accepts `{}` for empty `tools` and `context` lists.

Run `lua5.1 game-link/lua/tests/run.lua` from the repository root to exercise
the protocol and all four examples with simulated game input and storage.
