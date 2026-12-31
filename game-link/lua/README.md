# Game Link for Lua

Copy [BouBou.lua](BouBou.lua) and the [MIT license](../../LICENSE) into your
mod. No other Lua modules are required. Use a client and Desktop that agree
on the [file format](../README.md#file-protocol).

## Try it in Project Zomboid Build 42

1. Start BouBou Desktop. Create a local mod with its own ID, a `common/`
   directory and `42/mod.info`.
2. Put `BouBou.lua`, [Demo.lua](examples/Demo.lua) and **one** example below
   in `42/media/lua/client/BouBouDemo/`.
3. Enable the mod in a single-player save. Follow the note above the player
   to approve downloads and, for held speech, microphone access.

| Example | F8 when ready | Result |
| --- | --- | --- |
| [stt.lua](examples/stt.lua) | Hold and release | Display the transcript. No history write or reply. |
| [tts.lua](examples/tts.lua) | Tap | Speak a supplied line without an LLM. |
| [llm.lua](examples/llm.lua) | Tap | Ask a question and display a silent answer. |
| [all.lua](examples/all.lua) | Hold and release | Recheck the player, submit the transcript and play the answer. |

Wait for `Microphone ready` before speaking. **F7** stops a request or playback.
After setup, pause or Stop, release both keys before pressing again. Tap F8
to retry a failed or lost setup. Change the keys in `Demo.lua` for conflicts.
Some Mac keyboards need Fn or Globe. Only the hold examples use the mic.

The examples choose the keys and draw the notes. Your mod can show subtitles,
route results to its own UI or display nothing. Use your own Lua path and
adjust `require` when copying the examples. Use one client per mod folder.
BouBou discovers `Zomboid/mod_storage/<mod id>/` automatically.

## Connect your app

```lua
local BouBou = require("MyMod/BouBou")
local link = BouBou.open({ game = "projectzomboid", llm = "Qwen3.5-4B-Q4_K_M" })

Events.OnTickEvenPaused.Add(function()
    link.tick(getTimestampMs(), isGamePaused())
end)
```

In plain Lua, pass the absolute [app directory](../README.md) as the second
argument to `BouBou.open`, set `game` to its ID and call `link.tick(ms, paused)`
with Unix milliseconds. See [session settings](../README.md#configure-a-session)
and [pinned models](../README.md#pinned-models).

Wait for `link.state.ready`. If the player disappears briefly, keep ticking
as paused without a talk key. Pause blocks initial activation and revokes
capture. A ready link can still accept text. On disable, death, player or
save change, exit or model change, call `link.leave()` and stop ticking that
instance. In single-player PZ, leave in `OnPostSave` before Lua reloads.

### Choose an operation

- `link.reply({ user_text = words, context = facts, tools = offers }, memo)`
  keeps the question and delivered reply. Facts and offers apply once.
  Use [Realtime items](../../server/realtime/README.md#compose-a-reply) for
  context and a flat list such as `{ { type = "function", name = "look" } }`
  for tools. Use `output_modalities = { "text" }` for a silent answer.
- `link.record({ user_text = words })` saves input without answering.
  Supply `user_text` or `item` with optional `source` and `after`. Other
  options return `nil, "invalid_request"`. Record a complete
  [function exchange](../../server/realtime/README.md#speech-tools-and-history)
  to keep a lookup. `link.reply({})` answers the latest unanswered input.
- `link.say("Hello.")` speaks at the current position without generation.
  `link.say("Inventory full.", { conversation = "none" })` skips history too.
- For a private decision, send a complete `input` and `conversation = "none"`.
  Using `input` alone replaces the prompt but can still save the answer.
  Add `background = true` and text output to yield to the player. The
  [deadline](../README.md#requests-and-results) covers queueing. Handle
  `busy`, `timeout` and `cancelled` without assuming the work ran.
- For delayed work, save the event's position in a callback or
  `link.state.position` at the start. Pass `after = saved` to `reply`, `record`
  or `say`. A stale position fails. Chain lines from `result.position`.

### Hold to talk

Call `link.tick(ms, paused, key, down, remember)`. Pass `{ key = scanCode }`
(1–255 except 128, add 128 for extended keys) or `{ mouse = button }` (1–5).
Pass `nil` when ineligible. Report every change, even between polls.
An invalid key revokes the grant and returns `nil, "invalid_key"`.

Check `link.state.voice` and `link.state.armed`. A fresh press calls
`remember()` once and saves its return value in `press.state`.
`link.onCaptureLimit(press)` can end the recording indicator at 30 seconds.
Wait for the final transcript or failure. Release before pressing again.

In `link.onTranscript(press, words, language)`, ignore the words or pass
`source = press` once to `reply`, `record` or `say`. Check `link.current(press)`
and the original target first. A transcript can arrive late. Its grant
expires within five seconds. A newer question or pending press can cause
`stale_source`. Language is optional. Empty speech ends in `no_speech`.

To answer immediately, use `link.reply({ source = press, user_text = words })`.
If you record speech first, wait for `onRecorded` and reply with
`after = event.position`. A rejected source can leave an older question
unanswered, which `link.reply({})` would still target.

A matched press cuts output even for silence. Windows skips the previous
sound's tail. New `user_text` without `after` cuts after validation, before
token counting. See [microphone and interruption](../README.md#microphone)
to queue replies instead.

## Prepare files before play

Set `prepare_only = true` to request the files from an Enable button, even
while the game is paused. BouBou asks once and never becomes `ready` on this
link. The client sends only the game, models, backends, voice,
`context_budget` and `max_output_tokens`, so it can share the settings used for play.

```lua
return function(app, BouBou)
    local settings = {
        game = "projectzomboid", llm = "Qwen3.5-4B-Q4_K_M",
        instructions = "Answer in one short sentence."
    }
    local link, preparing

    -- Call on disable, death, a save change and exit.
    function app.disable()
        if link then link.leave() end
        link = nil
    end

    -- Call from an Enable or Retry button.
    function app.enable()
        app.disable()
        preparing = true
        link = BouBou.open(setmetatable({ prepare_only = true }, { __index = settings }))
    end

    -- Call every frame, even while paused. Set playable when the player can act.
    function app.tick(ms, paused, playable)
        if not link then return end
        link.tick(ms, paused)
        if preparing and link.state.status == "files_ready" and playable and not paused then
            app.disable()
            preparing = false
            link = BouBou.open(settings)
        end
        app.show(link.state)
    end
end
```

Use `app.show` to present [progress and retry actions](../README.md#prepare-before-play).
Keep ticking the same link through approval and waiting. The client looks
for BouBou until the first answer. If setup loses contact after that,
`files_ready`, `failed` and `missing_files` stay visible. Other states become
`lost` with `disconnected` or `host_changed`. Reopen on deliberate retry.

## Handle results

Pass a local memo as the last argument of `reply`, `record` or `say`.
Use `request.state` to route private work and recheck the original recipient
before showing text or errors. A completed answer replaces the provisional
`link.state.caption`. The mod decides what to do with incomplete text.

```lua
function link.onDone(request, result)
    if not result.completed then return end
    for _, call in ipairs(result.calls or {}) do
        if not link.current(request) then return end
        app.consider(request, call.call_id, call.name, BouBou.json.decode(call.arguments))
    end
end
```

The client retires proposals before calling your code. In `app.consider`,
check intent, permissions and feasibility before each effect. Reconcile
unknown outcomes with the game before acting again. Stop cannot undo effects.

- `onInput(request, event)` and `onRecorded(request, event)` report committed
  items and positions. Refused records go to `onDone`.
- `onDone(request, result)` reports `admitted`, `status`, any `code` and `field`.
  Speech failure (`field == "tts"`) can carry valid calls. The example
  skips them. `result_too_large` carries none. Check admission and position.
- `onPlayback(event)` reports request number, item ID, status, sample count
  and rate, even after completion or Stop. Missing `text` means the heard
  prefix is unknown. A dialogue `say` here defaults to the event or active
  request's saved position and returns `nil, "no_position"` if both are absent.
- `onLost(reason, pending)` receives unsettled published handles by sequence.
  Their outcomes are unknown. A previously ready link reopens without replay.

### Errors and cancellation

Submission returns a handle or `nil, reason`. Check for `full` (queue),
`too_large` (one request) and `invalid_value` (encoding). The handle gets an
`id` on publication. After a refusal, reuse a source only if still current.
`link.current(request)` tests freshness and can stay true after completion.

`link.cancel(request)` targets a press or reply. Before publication it returns
`true` and retires queued replies dependent on that question. After publication
it returns a cancellation handle with its own `onDone`. Stop, cancellation
and supersession suppress obsolete callbacks. Track pending work separately.

`link.stop()` cuts playback even after synthesis. A lost unpublished question
makes a bare reply return `nil, "invalid_conversation_item"`. Send new words
or use an explicit `after`. An optional `stop_note` at open adds the app's
text before the next question only when the player stopped speech before
hearing a word. Direct retries skip it.

Use `link.report()` only on explicit request. Use `BouBou.json.array()` for
an empty array, `{}` for an object and `BouBou.json.null` for null. Sequences
encode as arrays. Empty `tools` and `context` also accept `{}`.

Run `lua5.1 game-link/lua/tests/run.lua` from the repository root to try the
setup flow and all four examples with simulated game input and storage.
