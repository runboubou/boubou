# Game Link

On macOS and Windows, a mod exchanges two local files with BouBou Desktop.
Start with the [Lua client](lua/README.md) and its [four runnable examples](lua/examples).
The client handles files, timing, cancellation and recovery. Upgrade Desktop
and the client together to use Game Link v3.

In Project Zomboid, the client uses mod storage and BouBou finds every mod.
For another app, create `~/.boubou/apps/<id>` and set `game` to the same ID.
Use up to 64 lowercase ASCII letters and digits in groups separated by `.`,
`_` or `-`. One app is active at a time. Others report `busy`.

## Configure a session

Select any nonempty combination of `stt`, `llm` and `tts`. Each works alone.
Optional fields are the matching `*_backend`, `voice`, `language` for
recognition, `instructions`, `stop_note`, `context_budget`, `max_output_tokens`,
`temperature`, `top_p`, `truncation`, `reply_language` and
`output_modalities`, with the same meanings as in [Realtime](../server/README.md#realtime).
Set `interrupt_response` to `false` to queue questions instead of interrupting.
A hold overlapping playback then returns `busy` on `playback`, even if the
last sample plays before key verification. Gaps within one item count as
playback. New audio waits for release during capture.

Wait for `state.ready`. `state.session` then confirms the requested models
and effective parameters without echoing prompts or tools. Until then,
`state.status` reports `setup`, `loading`, `busy`, `waiting_for_memory`,
`missing_files`, `paused` or `failed`. A refused configuration has a `code`
and `field`. To change the selection, open a new session.

Missing files need approval in BouBou, which can also pause or cancel the
download. Keep publishing while `loading`. After a refusal the session stays at
`missing_files` until the player retries in BouBou or the app opens a new
session.

`state.voice` reports input availability. During a hold, `state.mic` gives
its `request` and `status`. Check `state.playback` separately. A provisional
`state.caption` provides the current `request` and `text`.

## Requests and results

- A `reply` takes the [Realtime response fields](../server/README.md#compose-a-reply).
  Offer `tools` each time. The default is none. A `record` requires an LLM.
- A `done` reports how a request ended, including refusals and presses without
  words. Check `status`, `code` and `field`. If synthesis fails, it can still
  carry verified calls.
- Recheck the target, permissions and current state before acting on a call.
  Stop cannot undo an action. No result is owed to BouBou. Include fresh facts or a
  [complete exchange](../server/README.md#speech-tools-and-history) in the next request if useful.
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
   wait for `state.ready`. If the host changes or `state.status` is `reset`,
   open again with a new `load`. The outcome of unfinished requests is unknown.
   Check the game state and never resend them.
2. **Publish.** Rewrite the file in place with a higher `pub` at least once a
   second. After two seconds without an update the talk key is revoked. After
   five the session ends. On Windows, replacing the file can interrupt a hold.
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

The app file can hold 4 MiB and the host file 128 KiB. A result too large
for the host file fails with `result_too_large` and no calls. See the
[Lua client](lua/BouBou.lua) and [file format](link/protocol.rs).
