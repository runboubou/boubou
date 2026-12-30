# Game Link

On macOS and Windows, a mod exchanges two local files with BouBou Desktop.
Start with the [Lua client](lua/README.md) and its [four runnable examples](lua/examples).
The client handles files, timing, cancellation and recovery. Upgrade Desktop
and the client together to use Game Link v3.

In Project Zomboid, the client uses mod storage and BouBou finds every mod.
For another app, create `~/.boubou/apps/<id>` and set `game` to the same ID.
Use up to 64 lowercase ASCII letters and digits in groups separated by `.`,
`_` or `-`. One game owns a live session, including during pause.
File preparation is separate. A mod waiting for a download cannot take
the session away from another game.

## Prepare before play

After the player enables a feature, send `"prepare_only":true` in `config`.
Include only `game`, the selected `stt`, `llm` and `tts`, their backends,
the selected `voice` and any `context_budget` and `max_output_tokens`. Echo the host challenge and
keep publishing the real pause state, even while unfocused. Send no input,
keys or records. See the [Lua example](lua/README.md#prepare-files-before-play).

| `state.status` | What the app should do |
| --- | --- |
| `setup` | Complete the handshake. |
| `awaiting_approval` | Keep the instruction to open BouBou and choose Download visible. |
| `waiting`, `busy`, `waiting_for_memory` | Wait on the same load for files, another caller or memory. |
| `downloading`, `verifying`, `paused` | Show byte progress from `downloaded` and `total`, verification or a pause in BouBou. |
| `files_ready` | The files are verified. No session has started. |
| `loading`, `ready` | Wait for `state.ready` before submitting work. |
| `missing_files`, `failed` | Offer a deliberate retry. Check any `code` and `field` first. |

Keep the same load through approval, waiting and transfer. Back leaves the
request pending. More can cancel it. File preparation can finish while paused.
Only after `files_ready`, when play is running and interaction is possible,
open a fresh normal session with current settings. It can start before
the first key press. A game that can already play can skip file-only setup.

BouBou keeps waiting on `busy` or `waiting_for_memory` during preflight.
If contention or memory pressure interrupts a reader check or startup after
verification, BouBou retries once on that load, then stops with plain
`failed` (no `code`). A failed memory check also stops with plain `failed`,
including during `prepare_only`. When `failed` includes `code` and `field`
(such as an over-budget selection or an older v3 host rejecting the
configuration), explain how to check the settings or update BouBou and stop.
For `unsupported_model` on `selection`, choose a compatible export.
On `missing_files` or plain `failed`, use Retry in BouBou or open a fresh load
to recheck.

## Configure a session

Select any nonempty combination of `stt`, `llm` and `tts`. Each works alone.
Optional fields are the matching `*_backend`, `voice`, `language` for
recognition, `instructions`, `stop_note`, `context_budget`, `max_output_tokens`,
`temperature`, `top_p`, `truncation`, `reply_language` and
`output_modalities`, with the same meanings as in [Realtime](../server/realtime/README.md).
Set `interrupt_response` to `false` to queue questions instead of interrupting.
A hold overlapping playback then returns `busy` on `playback`, even if the
last sample plays before key verification. Gaps within one item count as
playback. New audio waits for release during capture.

Wait for `state.ready`. `state.session` then confirms the requested models
and effective parameters without echoing prompts or tools. To change the
selection, open a new session. Download approval never grants microphone access.

`state.voice` reports input availability. During a hold, `state.mic` gives
its `request` and `status`. Check `state.playback` separately. A provisional
`state.caption` provides the current `request` and `text`.

### Pinned models

Each `stt`, `llm` or `tts` field in `config` accepts a built-in name, a short
alias or a canonical `bb1.` pin from `boubou pin` in the
[CLI guide](../cli/README.md). Game Link passes each pin directly to Runtime in
`prepare_only` and playable loads. No HTTP lookup is needed. For a pinned speech
model, set `voice` to one of its declared speaker labels or omit `voice` to use
the first declared speaker.

A [text-only GGUF](../runtime/models/README.md#gguf-text) can answer dialogue
without tools. Keep function offers and exchanges out of those requests.

Keep each record within 64 KiB and the full opening frame within 4 MiB.
The host checks the 128 KiB response limit before preparation. Once ready,
`state.session` echoes a pinned stage's 47-character `bd1.` ID. Check it
against the bundled record's `id`. Leave the full pin out of diagnostics.

For example, an app that packages the JSON record as `reader` can use
`reader.pin` as the `stt` value on both loads and check
`state.session.stt == reader.id` on the playable load. A paused
`prepare_only` load still ends at `files_ready`.

## Requests and results

- A `reply` takes the [Realtime response fields](../server/realtime/README.md#compose-a-reply).
  For `say`, send the complete line as a string.
  Offer `tools` each time. The default is none. A `record` requires an LLM.
- A `done` reports how a request ended, including refusals and presses without
  words. Check `status`, `code` and `field`. If synthesis fails, it can still
  carry verified calls.
- Recheck the target, permissions and current state before acting on a call.
  Stop cannot undo an action. No result is owed to BouBou. Include fresh facts or a
  [complete exchange](../server/realtime/README.md#speech-tools-and-history) in the next request if useful.
- Set `background: true` with `conversation: "none"` for a background text request. It cannot
  consume a press, change dialogue or play audio. Its deadline (30 seconds or
  `timeout_ms`) covers queueing through terminal validation. Foreground work
  can cancel it without retry.
- If a reply begins without a speaker, it stays text-only. Playback can resume
  on the next reply. Losing the device during playback cuts the unheard audio.

See [handling results in Lua](lua/README.md#handle-results) for callbacks.

## Microphone

The game must have focus and the player must allow microphone access. On macOS,
for a shared mailbox at `~/.boubou/apps/<id>`, the signed app bundle must have
the same ID and set `BouBouGameLink` to true in its `Info.plist`.
[Known games](link/mailboxes.json) use their registered executable identity.

Use scan codes for keys and add 128 for an extended key, or use mouse buttons
1–5. At 30 seconds of confirmed hold, BouBou ends capture and submits the
valid clip once. Release before pressing again. Losing focus, access, timing or
the device during capture discards the clip.

With a recognizer such as `zipformer2:en`, BouBou can start decoding during
the hold. The app still gets only the final result. A short hold or a busy
worker may require all the decoding after release.

The transcript stays out of the conversation and authorizes nothing. Ignore it
or pass its press once as `source` within five seconds. A newer question
retires an older source even with `after`. Recording a tool exchange alone
leaves it intact.

## File protocol

The app writes `to_boubou.txt` and reads `to_game.json`. Each file is one
line of ASCII JSON ending in a newline. Start it with `v`, `load`, `pub` and
`host` in that order, without spaces. This opens a session:

```json
{"v":3,"load":"L1","pub":1,"host":"","through":0,"cut":0,"state":{"paused":false},"records":[],"config":{"game":"org.example.game","llm":"Qwen3.5-4B-Q4_K_M"}}
```

1. **Bind.** Use a fresh `load` of up to 64 letters, digits, `-` or `_`. Copy
   `host` from the answer with the same `load`, omit `config` from then on and
   wait for `state.ready` or `files_ready`. On host change or `reset`, use
   a fresh load. Wait for an explicit retry after a cancelled or failed
   preparation or a lost setup outcome. Never replay unfinished work.
2. **Publish.** Rewrite the file in place with a higher `pub` at least once a
   second. After two seconds without a fresh frame the talk key and old
   approval, resume and retry actions expire. After five the session ends.
   On Windows, replacing the file can interrupt a hold.
3. **Exchange records.** Number them from 1 in `seq` and repeat each unchanged
   until the peer's `through` reaches it. Set your `through` to the last
   record received without a gap. This confirms receipt only. Results name
   your record in `request`. Send `reply`, `record`, `cancel`, `press` or
   `report`. Expect `input`, `capture_limit`, `transcript`, `recorded`, `done`
   and `playback`. A `capture_limit` names the original press in `request`.
   Keep waiting for its `transcript` or `done`.
4. **Stop.** Raise `cut` to the last published `seq`. Never lower it. This
   silences output and cancels earlier presses and replies. Recorded input stays.
5. **Arm the key.** With `stt`, set `state.key` and increase `state.input`
   from 0 at first and after every pause or key change. Echo `state.grant`
   and wait for `state.armed`. A `press` carries `key`, `grant` and the times of
   the last frame up (`up`) and first frame down (`at`) in Unix milliseconds.
   A transcript can arrive after a newer input. Return a press as `source`
   only while its sequence matches `state.source` and the grant still holds.
6. **Leave.** On exit, disable, death or a save change, publish once more
   with the same `load` and `host`, a higher `pub`, `"records":[]` and
   `"state":{"paused":true,"leave":true}`. This withdraws outstanding work
   immediately. Stop publishing. Omit `leave` in all other frames.

The app file can hold 4 MiB and the host file 128 KiB. A result too large
for the host file fails with `result_too_large` and no calls. See the
[Lua client](lua/BouBou.lua) and [file format](link/protocol.rs).
