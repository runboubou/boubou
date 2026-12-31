# Game Link

Use local transcription, dialogue and speech independently or together in a
macOS or Windows game. Start with the [Lua client](lua/README.md) and
[four playable examples](lua/examples). BouBou Desktop handles models,
scheduling and devices. The mod chooses the controls, context, presentation,
permissions and effects. Game Link ships with BouBou and shares its version.

Project Zomboid supplies each mod's storage folder. BouBou discovers it.
For another app, create `~/.boubou/apps/<id>/` and use the same ID for
`game`. Use up to 64 lowercase ASCII letters and digits in groups separated
by `.`, `_` or `-`. Use one writer per folder. One game owns the live session,
even while paused. Other apps can still prepare files.

## Prepare before play

If the player enables AI before the game is playable, open with
`prepare_only: true`. Send the game, models, backends, voice and token limits.
Keep ticking through pauses. Omit `state.input`, `state.key` and `state.grant`
and send no requests. On `files_ready`, wait until play resumes, leave and
open a normal link with current settings.
A playable game can go straight to the normal link. See the
[Lua setup flow](lua/README.md#prepare-files-before-play).

| `state.status` | What the app should do |
| --- | --- |
| `setup` | Complete the handshake. If nothing answers, ask the player to start BouBou. |
| `awaiting_approval` | Keep the instruction to open BouBou and choose Download visible. |
| `waiting`, `busy`, `waiting_for_memory`, `verifying`, `loading` | Keep the same load and wait. |
| `downloading`, `paused` | Show `downloaded` and `total` bytes or direct the player to resume in BouBou. |
| `files_ready` | File preparation finished without starting a session. |
| `ready` | Check `state.ready` and use the models and parameters in `state.session`. |
| `missing_files`, `failed` | Check `code` and `field` before offering a retry. |

Back leaves approval pending. More can cancel it. During preflight, BouBou
waits for memory or a busy reader. Pressure or contention at group admission
or final readiness after verification gets one automatic retry per load.

For missing files or plain `failed`, keep ticking so the player can choose
Retry in BouBou. A failed memory check or a temporary setup failure requires
a deliberate retry. A fresh load also works.
For a coded failure, check the configuration and Desktop version.
For `unsupported_model` on `selection`, choose a compatible export.

## Configure a session

Select any combination of `stt`, `llm` and `tts` with at least one model.
Optional controls include each `*_backend`, `voice`, recognition `language`,
`interrupt_response`, `instructions`, `stop_note`, `context_budget`,
`max_output_tokens`, `temperature`, `top_p`, `truncation`, `reply_language`
and `output_modalities`.
See [Realtime](../server/realtime/README.md) for shared settings. Open a new
session to change models. The ready state omits prompts and tools.

### Pinned models

Use a built-in name, alias or the `bb1.` pin from
[`boubou pin`](../cli/README.md). Both load types pass the pin directly to
Runtime. For a record named `reader`, send `stt = reader.pin` and check
`state.session.stt == reader.id` once ready. The ID is a 47-character
`bd1.` string. Keep pins out of diagnostics and each record within 64 KiB.
The host checks the ready response size before preparation.

A pinned speech model defaults to its first declared speaker. Set `voice`
to choose another. A [text-only GGUF](../runtime/models/README.md#gguf-text)
supports dialogue without tools or function exchanges.

## Requests and results

- Use `record` with an LLM to save an item. Use `reply` with
  [Realtime response fields](../server/realtime/README.md#compose-a-reply)
  to generate or supply a complete `say` string. Offer tools on each request.
- For interruptible background work, set `background: true`, `conversation: "none"`
  and text output. It cannot use a press, change history or play sound.
  The deadline (`timeout_ms`, default 30 seconds) includes queueing and validation.
- A `done` includes status and any error code and field. Speech failure can
  still carry verified calls. Check the original target and current permission
  before each effect. No result is owed. Send fresh facts or a
  [complete exchange](../server/realtime/README.md#speech-tools-and-history)
  if useful. See [Lua callbacks](lua/README.md#handle-results).
- Replace `state.caption` with final text. Without a speaker, a reply stays
  text-only. Device loss cuts unheard sound. The next reply can play again.

## Microphone

Download approval and microphone access are separate. A hold needs consent,
a verified foreground game and matching physical input. On macOS a shared
mailbox requires a signed app with the same bundle ID and `BouBouGameLink`
set to true in `Info.plist`. [Known games](link/mailboxes.json) use their
registered executable identity.

Check `state.voice`, `state.mic` (request and status) and `state.playback`
separately. A recognizer such as `zipformer2:en` can start during the hold.
The app gets only the final transcript. Short holds or busy workers can
defer recognition until release. A valid 30-second hold submits once.
Release to rearm. Losing focus, permission, timing or the device during
capture discards the clip.

A matched press interrupts output by default. With `interrupt_response: false`,
questions queue and a press overlapping playback fails with `busy` on
`playback`. Gaps within an item count, even if it drains before verification.
New sound waits until capture ends.

## File protocol

The `v` field identifies the file format. Both sides use format 3.

The app writes `to_boubou.txt` (4 MiB) and reads `to_game.json` (128 KiB).
Use one newline-terminated ASCII JSON line per file, including escapes and
framing in the limit. Keep the first four fields in this order without spaces.

```json
{"v":3,"load":"L1","pub":1,"host":"","through":0,"cut":0,"state":{"paused":false},"records":[],"config":{"game":"org.example.game","llm":"Qwen3.5-4B-Q4_K_M"}}
```

1. Use a fresh `load` of up to 64 letters, digits, `-` or `_`. Echo the
   matching answer's `host`, omit `config` and wait for readiness. On reset
   or host replacement use a fresh load. Never replay unfinished work.
   A lost setup requires a deliberate retry.
2. Rewrite in place with a higher `pub` at least once a second. Replacing
   the file on Windows can interrupt a hold. At two seconds without updates,
   input and approval, resume and retry actions expire. At five the link ends.
3. Give each record a consecutive `seq` from 1 and a `type` of `record`,
   `reply`, `press`, `cancel` or `report`. Put reply content and settings in
   `response`. Keep `source`, `background` and `timeout_ms` at the record
   level. A `cancel` names the target sequence in `request`.
   Repeat unchanged until acknowledged. Set `through` to the last consecutive
   sequence received. It confirms delivery only. Events name the original
   `request`. Expect `input`, `recorded`, `transcript`, `done` and `playback`.
   After `capture_limit`, keep waiting for `transcript` or `done`.
4. On Stop, raise `cut` to the last published sequence. Never lower it.
   Retire cancelled work locally. Stop silences output and preserves
   committed input and independent records. Apply revocation and expiry
   first. Cancelling a valid question blocks fallback to older words. A stale
   source leaves earlier input eligible. Use `after` to target a saved position.
5. During play with STT, set `state.key`, advance `state.input` from zero on first use
   and every pause or key change, echo `state.grant` and wait for `state.armed`.
   Each `press` carries `key`, `grant`, the last up time `up` and the first
   down time `at` in Unix milliseconds.
   A transcript grants no authority. Return its press once as `source` within
   five seconds while the grant and `state.source` still match. A new user
   question retires it. A tool exchange alone does not.
6. On exit, disable, death or save change publish the same `load` and `host`,
   higher `pub`, `"records":[]` and `"state":{"paused":true,"leave":true}`.
   Stop publishing. Omit `leave` on all other frames.

An oversized result fails with `result_too_large` and no calls. See the
[client](lua/BouBou.lua) and [wire format](link/protocol.rs).
